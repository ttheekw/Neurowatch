//! An evidence pack's `summary.json` (for programs) and `summary.txt` (the
//! same, for people): the incident, the time range in the recorder's time
//! zone and in UTC, each camera's clip (or why it has none) and clock, and
//! the events recorded in the range. Both are built here from plain data,
//! without touching the disk; the text is made from the JSON, so the two
//! always say the same.

use serde_json::{json, Value};

use super::clock::ClockCheck;
use crate::export::signing::utc_text;
use nw_core::event::EventRecord;

/// `format` of `summary.json`.
pub const FORMAT: &str = "neurowatch-evidence-pack-summary";
pub const VERSION: u64 = 1;

/// What the pack is about, as asked.
#[derive(Debug, Clone, Default)]
pub struct Incident {
    pub title: String,
    pub notes: String,
    /// `event`, `review_item`, `bookmark` or `custom`.
    pub source_kind: String,
    pub event_ids: Vec<i64>,
    pub start_ms: i64,
    pub end_ms: i64,
    pub site_name: String,
    pub exported_at_ms: i64,
    pub exported_by: String,
}

/// One camera of the pack, once its clip was made (or not).
#[derive(Debug, Clone)]
pub struct CameraLine {
    pub id: String,
    pub name: String,
    /// The clip's path in the pack; `None` when it has none.
    pub clip: Option<String>,
    pub analytics: Option<String>,
    pub first_ms: Option<i64>,
    pub last_ms: Option<i64>,
    pub duration_ms: Option<i64>,
    /// `h264` or `h265`.
    pub codec_recorded: Option<&'static str>,
    pub codec_exported: Option<&'static str>,
    /// `copied`, `transcoded`, `watermarked` or `timestamped`.
    pub video: Option<&'static str>,
    pub gaps: u32,
    pub skipped_files: u32,
    pub truncated: bool,
    /// Why there is no clip, or what to know about it.
    pub notes: Vec<String>,
    pub clock: ClockCheck,
}

/// `YYYY-MM-DD HH:MM:SS ±HH:MM` in the recorder's time zone.
pub fn local_text(ms: i64) -> String {
    let utc = time::OffsetDateTime::from_unix_timestamp_nanos(i128::from(ms) * 1_000_000)
        .unwrap_or(time::OffsetDateTime::UNIX_EPOCH);
    let at = crate::local_time::offset_at(utc).map_or(utc, |offset| utc.to_offset(offset));
    let (hours, minutes, _) = at.offset().as_hms();
    let sign = if hours < 0 || minutes < 0 { '-' } else { '+' };
    format!(
        "{:04}-{:02}-{:02} {:02}:{:02}:{:02} {sign}{:02}:{:02}",
        at.year(),
        u8::from(at.month()),
        at.day(),
        at.hour(),
        at.minute(),
        at.second(),
        hours.unsigned_abs(),
        minutes.unsigned_abs()
    )
}

/// `summary.json`'s content. `contact_sheet`: its path in the pack, or why
/// there is none.
pub fn json(
    incident: &Incident,
    cameras: &[CameraLine],
    events: &[EventRecord],
    events_truncated: bool,
    contact_sheet: Result<&str, &str>,
) -> Value {
    let zone = crate::local_time::effective_at(
        time::OffsetDateTime::from_unix_timestamp(incident.start_ms.div_euclid(1000))
            .unwrap_or(time::OffsetDateTime::UNIX_EPOCH),
    );
    let camera_name = |id: &str| {
        cameras
            .iter()
            .find(|camera| camera.id == id)
            .map(|camera| camera.name.clone())
    };
    let mut events: Vec<&EventRecord> = events.iter().collect();
    events.sort_by_key(|event| (event.start_ms, event.id));
    json!({
        "format": FORMAT,
        "version": VERSION,
        "incident": {"title": incident.title, "notes": incident.notes},
        "source": {"kind": incident.source_kind, "event_ids": incident.event_ids},
        "range": {
            "start": utc_text(incident.start_ms),
            "start_ms": incident.start_ms,
            "end": utc_text(incident.end_ms),
            "end_ms": incident.end_ms,
            "start_local": local_text(incident.start_ms),
            "end_local": local_text(incident.end_ms),
            "time_zone": {
                "name": zone.name,
                "utc_offset_minutes": zone.utc_offset_minutes,
                "abbreviation": zone.abbreviation,
            },
        },
        "recorder": {"site_name": incident.site_name},
        "app": {"name": "NeuroWatch", "version": env!("CARGO_PKG_VERSION")},
        "exported_at": utc_text(incident.exported_at_ms),
        "exported_at_local": local_text(incident.exported_at_ms),
        "exported_at_ms": incident.exported_at_ms,
        "exported_by": incident.exported_by,
        "cameras": cameras.iter().map(camera_json).collect::<Vec<_>>(),
        "events": events
            .iter()
            .map(|event| {
                let camera_id = event.camera_id.as_deref();
                json!({
                    "id": event.id,
                    "camera_id": camera_id,
                    "camera_name": camera_id.and_then(camera_name),
                    "kind": event.kind.as_str(),
                    "start": utc_text(event.start_ms),
                    "start_local": local_text(event.start_ms),
                    "end": event.end_ms.map(utc_text),
                    "end_local": event.end_ms.map(local_text),
                    "detail": event.detail,
                    "score": event.score.map(|score| (f64::from(score) * 1000.0).round() / 1000.0),
                })
            })
            .collect::<Vec<_>>(),
        "events_truncated": events_truncated,
        "contact_sheet": contact_sheet.ok(),
        "contact_sheet_note": contact_sheet.err(),
    })
}

fn camera_json(camera: &CameraLine) -> Value {
    json!({
        "id": camera.id,
        "name": camera.name,
        "clip": camera.clip,
        "analytics": camera.analytics,
        "first": camera.first_ms.map(utc_text),
        "first_local": camera.first_ms.map(local_text),
        "last": camera.last_ms.map(utc_text),
        "last_local": camera.last_ms.map(local_text),
        "duration_ms": camera.duration_ms,
        "codec_recorded": camera.codec_recorded,
        "codec_exported": camera.codec_exported,
        "video": camera.video,
        "gaps": camera.gaps,
        "skipped_files": camera.skipped_files,
        "truncated": camera.truncated,
        "note": (!camera.notes.is_empty()).then(|| camera.notes.join(" ")),
        "clock": camera.clock,
    })
}

/// `1 h 02 min 05 s`, `3 min 20 s`, `12 s`.
fn duration_text(ms: i64) -> String {
    let seconds = ms.max(0) / 1000;
    let (hours, minutes, seconds) = (seconds / 3600, seconds / 60 % 60, seconds % 60);
    if hours > 0 {
        format!("{hours} h {minutes:02} min {seconds:02} s")
    } else if minutes > 0 {
        format!("{minutes} min {seconds:02} s")
    } else {
        format!("{seconds} s")
    }
}

fn codec_name(code: &str) -> &str {
    match code {
        "h264" => "H.264",
        "h265" => "H.265",
        other => other,
    }
}

/// `summary.txt`: `summary` (as [`json`] made it) for people.
pub fn text(summary: &Value) -> String {
    let get = |pointer: &str| {
        summary
            .pointer(pointer)
            .and_then(Value::as_str)
            .unwrap_or("")
    };
    let mut out = String::from("NeuroWatch evidence pack\n========================\n\n");
    let mut line = |label: &str, value: &str| {
        out.push_str(&format!("{label:<14}{value}\n"));
    };
    let title = get("/incident/title");
    line("Title:", if title.is_empty() { "(none)" } else { title });
    let notes = get("/incident/notes");
    if !notes.is_empty() {
        let indented = notes
            .lines()
            .collect::<Vec<_>>()
            .join(&format!("\n{:14}", ""));
        line("Notes:", &indented);
    }
    let site = get("/recorder/site_name");
    line(
        "Recorder:",
        if site.is_empty() { "(unnamed)" } else { site },
    );
    let zone_name = get("/range/time_zone/name");
    let zone = match (zone_name, get("/range/time_zone/abbreviation")) {
        ("", abbreviation) => abbreviation.to_owned(),
        (name, abbreviation) => format!("{name}, {abbreviation}"),
    };
    line(
        "Time range:",
        &format!(
            "{} to {} ({zone})",
            get("/range/start_local"),
            get("/range/end_local")
        ),
    );
    line(
        "",
        &format!("{} to {} (UTC)", get("/range/start"), get("/range/end")),
    );
    let ids: Vec<String> = summary
        .pointer("/source/event_ids")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_i64)
        .map(|id| id.to_string())
        .collect();
    let source = match get("/source/kind") {
        "event" => "an event",
        "review_item" => "a review item",
        "bookmark" => "a bookmark",
        _ => "a chosen time range",
    };
    if ids.is_empty() {
        line("Made from:", source);
    } else {
        line(
            "Made from:",
            &format!("{source} (event {})", ids.join(", ")),
        );
    }
    line(
        "Exported:",
        &format!(
            "{} by {} ({} {}; {} UTC)",
            get("/exported_at_local"),
            get("/exported_by"),
            get("/app/name"),
            get("/app/version"),
            get("/exported_at"),
        ),
    );

    out.push_str("\nCameras\n-------\n");
    for camera in summary
        .pointer("/cameras")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        let field = |key: &str| camera.get(key).and_then(Value::as_str).unwrap_or("");
        out.push_str(&format!("{} ({})\n", field("name"), field("id")));
        let mut row = |label: &str, value: &str| {
            out.push_str(&format!("  {label:<12}{value}\n"));
        };
        match camera.get("clip").and_then(Value::as_str) {
            Some(clip) => {
                row("Clip:", clip);
                if let Some(analytics) = camera.get("analytics").and_then(Value::as_str) {
                    row("Drawings:", analytics);
                }
                let mut recorded = format!(
                    "{} to {} ({})",
                    field("first_local"),
                    field("last_local"),
                    duration_text(
                        camera
                            .get("duration_ms")
                            .and_then(Value::as_i64)
                            .unwrap_or(0)
                    )
                );
                let gaps = camera.get("gaps").and_then(Value::as_u64).unwrap_or(0);
                if gaps > 0 {
                    recorded.push_str(&format!("; {gaps} recording gap(s) left out"));
                }
                row("Recorded:", &recorded);
                let recorded_codec = codec_name(field("codec_recorded"));
                let exported_codec = codec_name(field("codec_exported"));
                let video = match field("video") {
                    "transcoded" => {
                        format!("{recorded_codec} recording converted to {exported_codec}")
                    }
                    "watermarked" => format!(
                        "{exported_codec}, with the recorder's watermark drawn in \
                         (recorded as {recorded_codec})"
                    ),
                    "timestamped" => format!(
                        "{exported_codec}, with the recorded time drawn in \
                         (recorded as {recorded_codec})"
                    ),
                    _ => format!("{exported_codec}, copied as recorded"),
                };
                row("Video:", &video);
            }
            None => row("Clip:", "none"),
        }
        let clock = camera
            .get("clock")
            .and_then(|clock| serde_json::from_value::<ClockValue>(clock.clone()).ok())
            .map(|clock| clock.text())
            .unwrap_or_else(|| "not checked".into());
        row("Clock:", &clock);
        if let Some(note) = camera.get("note").and_then(Value::as_str) {
            row("Note:", note);
        }
    }

    let events = summary
        .pointer("/events")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    out.push_str(&format!("\nEvents in the time range ({})\n", events.len()));
    out.push_str(&format!("{}\n", "-".repeat(28)));
    if events.is_empty() {
        out.push_str("None recorded.\n");
    }
    for event in &events {
        let field = |key: &str| event.get(key).and_then(Value::as_str).unwrap_or("");
        let camera = match field("camera_name") {
            "" => "(recorder)".to_owned(),
            name => name.to_owned(),
        };
        let mut row = format!("{}  {camera}  {}", field("start_local"), field("kind"));
        if !field("detail").is_empty() {
            row.push_str(&format!(": {}", field("detail")));
        }
        if let Some(score) = event.get("score").and_then(Value::as_f64) {
            row.push_str(&format!(" (score {score:.2})"));
        }
        out.push_str(&row);
        out.push('\n');
    }
    if summary
        .pointer("/events_truncated")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        out.push_str("(More events were recorded than a pack lists; only the first are shown.)\n");
    }

    out.push('\n');
    match (get("/contact_sheet"), get("/contact_sheet_note")) {
        ("", "") => out.push_str("Contact sheet: none\n"),
        ("", note) => out.push_str(&format!("Contact sheet: none ({note})\n")),
        (sheet, _) => out.push_str(&format!("Contact sheet: {sheet}\n")),
    }
    out.push_str(
        "\nEvery file in this pack is listed with its SHA-256 checksum in \
         evidence-pack.manifest.json; evidence-pack.manifest.sig, when present, is the \
         recorder's Ed25519 signature of that manifest. Check the pack with NeuroWatch's \
         Verify Export, `nw-backend --verify-export <pack>` or scripts/verify_export.py.\n",
    );
    out
}

/// A camera's `clock` as read back from the JSON, for its text.
#[derive(serde::Deserialize)]
struct ClockValue {
    state: String,
    offset_ms: Option<i64>,
    accuracy_ms: Option<i64>,
    reason: Option<String>,
}

impl ClockValue {
    fn text(self) -> String {
        let state: &'static str = match self.state.as_str() {
            "checked" => "checked",
            "unavailable" => "unavailable",
            _ => "not_checked",
        };
        ClockCheck {
            state,
            offset_ms: self.offset_ms,
            accuracy_ms: self.accuracy_ms,
            checked_at: None,
            reason: self.reason,
        }
        .text()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nw_core::event::{EventKind, EventSource};

    fn event(id: i64, camera: Option<&str>, start_ms: i64) -> EventRecord {
        EventRecord {
            id,
            camera_id: camera.map(str::to_owned),
            kind: EventKind::Motion,
            source: EventSource::Builtin,
            start_ms,
            end_ms: Some(start_ms + 5_000),
            topic: None,
            score: Some(0.4213),
            zones: Vec::new(),
            bbox: None,
            thumbnail: None,
            detail: None,
            acknowledged: false,
            kept: false,
            detection: false,
            legacy: false,
        }
    }

    fn camera(id: &str, name: &str, clip: Option<&str>) -> CameraLine {
        CameraLine {
            id: id.into(),
            name: name.into(),
            clip: clip.map(str::to_owned),
            analytics: None,
            first_ms: clip.map(|_| 1_767_225_600_000),
            last_ms: clip.map(|_| 1_767_225_725_000),
            duration_ms: clip.map(|_| 125_000),
            codec_recorded: clip.map(|_| "h265"),
            codec_exported: clip.map(|_| "h264"),
            video: clip.map(|_| "transcoded"),
            gaps: 1,
            skipped_files: 0,
            truncated: false,
            notes: if clip.is_none() {
                vec!["No recordings in this time range.".into()]
            } else {
                Vec::new()
            },
            clock: ClockCheck::checked(1_767_225_602_000, 1_767_225_600_000, 0),
        }
    }

    #[test]
    fn the_summary_gives_local_and_utc_times_cameras_clocks_and_events_in_order() {
        let _zone = crate::local_time::testing::change_blocking();
        crate::local_time::set_zone(Some("Europe/Berlin")).unwrap();
        let incident = Incident {
            title: "Break-in".into(),
            notes: "Back door\nforced".into(),
            source_kind: "event".into(),
            event_ids: vec![7],
            start_ms: 1_767_225_600_000, // 2026-01-01 00:00:00 UTC
            end_ms: 1_767_225_900_000,
            site_name: "Shop".into(),
            exported_at_ms: 1_767_229_200_000,
            exported_by: "alice".into(),
        };
        let cameras = [
            camera("cam-1", "Front door", Some("clips/Front_door.mp4")),
            camera("cam-2", "Yard", None),
        ];
        let events = [
            event(9, Some("cam-1"), 1_767_225_700_000),
            event(7, None, 1_767_225_650_000),
        ];
        let summary = json(&incident, &cameras, &events, false, Err("no stills"));
        assert_eq!(summary["format"], FORMAT);
        assert_eq!(summary["range"]["start"], "2026-01-01T00:00:00.000Z");
        assert_eq!(
            summary["range"]["start_local"],
            "2026-01-01 01:00:00 +01:00"
        );
        assert_eq!(summary["range"]["time_zone"]["name"], "Europe/Berlin");
        assert_eq!(summary["range"]["time_zone"]["utc_offset_minutes"], 60);
        assert_eq!(summary["cameras"][0]["video"], "transcoded");
        assert_eq!(summary["cameras"][0]["clock"]["offset_ms"], 2_000);
        assert_eq!(summary["cameras"][1]["clip"], Value::Null);
        assert_eq!(
            summary["cameras"][1]["note"],
            "No recordings in this time range."
        );
        assert_eq!(summary["events"][0]["id"], 7, "oldest first");
        assert_eq!(summary["events"][1]["camera_name"], "Front door");
        assert_eq!(summary["events"][1]["score"], 0.421);
        assert_eq!(summary["contact_sheet"], Value::Null);
        assert_eq!(summary["contact_sheet_note"], "no stills");

        let text = text(&summary);
        for expected in [
            "Title:        Break-in",
            "Notes:        Back door\n              forced",
            "Time range:   2026-01-01 01:00:00 +01:00 to 2026-01-01 01:05:00 +01:00 (Europe/Berlin, CET)",
            "2026-01-01T00:00:00.000Z to 2026-01-01T00:05:00.000Z (UTC)",
            "Made from:    an event (event 7)",
            "Front door (cam-1)\n  Clip:       clips/Front_door.mp4",
            "(2 min 05 s); 1 recording gap(s) left out",
            "H.265 recording converted to H.264",
            "camera clock 2.0 s ahead of the recorder's",
            "Yard (cam-2)\n  Clip:       none",
            "Note:       No recordings in this time range.",
            "Events in the time range (2)",
            "(recorder)  motion (score 0.42)",
            "Contact sheet: none (no stills)",
        ] {
            assert!(text.contains(expected), "{expected:?} not in:\n{text}");
        }
    }

    #[test]
    fn durations_read_naturally() {
        assert_eq!(duration_text(12_400), "12 s");
        assert_eq!(duration_text(200_000), "3 min 20 s");
        assert_eq!(duration_text(3_725_000), "1 h 02 min 05 s");
    }
}
