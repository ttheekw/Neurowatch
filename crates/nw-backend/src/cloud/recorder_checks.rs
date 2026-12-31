//! The recorder's own checks, as the web portal reads them.
//!
//! Anyone who sees the recorder's cameras in the portal reads each camera's
//! stream health, picture health and recording gaps. Its owners and admins
//! also read the latest recording proof and how many days of footage are
//! kept, run "Test My System", see what takes disk space and remove the older
//! part of it (never recordings), read why an event alerted or did not, and
//! snooze a camera's alerts. Everything else about these (their settings,
//! confirming a camera's view, sending the digest) stays in the app on the
//! recorder's computer, and so does the camera security check.
//!
//! A sealed answer has a size limit, so an answer about every camera comes in
//! parts: `offset` asks for the cameras from there on, and `next_offset` says
//! where the next part starts (absent in the last one). Cameras past the
//! portal's plan are left out.

use std::collections::HashSet;

use nw_core::json::ValueExt;
use serde_json::{json, Map, Value};

/// Read by anyone who sees the recorder's cameras.
pub const VIEWER_METHODS: [&str; 3] = [
    "stats.stream_health",
    "playback.get_coverage",
    "picture_health.status",
];

/// Owners and admins only.
pub const MANAGER_METHODS: [&str; 10] = [
    "recording.proof.last_report",
    "recording.proof.start",
    "recording.proof.status",
    "storage.retention_forecast",
    "disk_use.get",
    "disk_use.clear",
    "disk_use.cancel",
    "alerts.explain",
    "alerts.snooze",
    "alerts.unsnooze",
];

/// Longest period one coverage request covers (a month, and a day to spare).
const MAX_COVERAGE_MS: i64 = 32 * 86_400_000;
/// Most gaps per answer (the newest are kept).
const MAX_GAPS: usize = 400;
/// Most gaps per camera of a proof report.
const MAX_REPORT_GAPS: usize = 20;
/// Bytes of cameras per answer: sealing adds a third, and an answer may be at
/// most 256 KiB.
const PART_BYTES: usize = 150_000;
/// Largest picture (base64) in an answer.
const MAX_PICTURE: usize = 176_000;

/// Whether `method` is one of these.
pub fn handles(method: &str) -> bool {
    VIEWER_METHODS.contains(&method) || MANAGER_METHODS.contains(&method)
}

/// The portal's request as the recorder runs it: only each method's own
/// fields, within bounds.
pub fn request(method: &str, params: &Map<String, Value>) -> Result<Map<String, Value>, String> {
    let camera = || -> Result<Value, String> {
        params
            .get("camera_id")
            .filter(|id| id.as_str().is_some_and(|id| !id.is_empty()))
            .cloned()
            .ok_or_else(|| "Missing 'camera_id'".to_owned())
    };
    let whole = |key: &str| -> Result<i64, String> {
        params
            .get(key)
            .and_then(Value::as_i64)
            .ok_or_else(|| format!("Missing '{key}'"))
    };
    let mut out = Map::new();
    match method {
        "playback.get_coverage" => {
            let (start, end) = (whole("start_ms")?, whole("end_ms")?);
            if end <= start || end.saturating_sub(start) > MAX_COVERAGE_MS {
                return Err("Ask for at most a month at a time".to_owned());
            }
            out.insert("camera_id".into(), camera()?);
            out.insert("start_ms".into(), json!(start));
            out.insert("end_ms".into(), json!(end));
        }
        // One of a camera's two pictures at a time: both together are too
        // large for one answer.
        "picture_health.status" if params.get("camera_id").is_some_and(|id| !id.is_null()) => {
            out.insert("camera_id".into(), camera()?);
            out.insert("pictures".into(), json!(picture_asked(params).is_some()));
        }
        "recording.proof.start" => {
            for key in ["window", "verify_playback", "check_clocks"] {
                if let Some(value) = params.get(key) {
                    out.insert(key.into(), value.clone());
                }
            }
        }
        "disk_use.get" => {
            if let Some(refresh) = params.get("refresh").and_then(Value::as_bool) {
                out.insert("refresh".into(), json!(refresh));
            }
        }
        "disk_use.clear" => {
            for key in ["items", "older_than_months"] {
                if let Some(value) = params.get(key) {
                    out.insert(key.into(), value.clone());
                }
            }
        }
        "alerts.explain" => {
            out.insert("event_id".into(), json!(whole("event_id")?));
        }
        "alerts.snooze" => {
            out.insert("camera_id".into(), camera()?);
            if let Some(duration) = params.get("duration_sec") {
                out.insert("duration_sec".into(), duration.clone());
            }
        }
        "alerts.unsnooze" => {
            out.insert("camera_id".into(), camera()?);
        }
        _ => {}
    }
    Ok(out)
}

/// Which picture of a camera is asked for (`picture`: `reference` or
/// `current`).
fn picture_asked(params: &Map<String, Value>) -> Option<&'static str> {
    match params.get("picture").and_then(Value::as_str) {
        Some("reference") => Some("reference_jpeg"),
        Some("current") => Some("current_jpeg"),
        _ => None,
    }
}

/// The recorder's `answer` as the portal gets it: what its page shows, no
/// camera in `hidden`, in parts.
pub fn answer(
    method: &str,
    params: &Map<String, Value>,
    answer: &Value,
    hidden: &HashSet<String>,
) -> Value {
    let offset = params
        .get("offset")
        .and_then(Value::as_u64)
        .and_then(|offset| usize::try_from(offset).ok())
        .unwrap_or(0);
    let shown = |row: &Value, key: &str| {
        row.at(key)
            .as_str()
            .is_some_and(|camera| !hidden.contains(camera))
    };
    let rows = |list: &Value, key: &str| -> Vec<Value> {
        list.as_array()
            .map(|rows| rows.iter().filter(|row| shown(row, key)).cloned().collect())
            .unwrap_or_default()
    };
    match method {
        "stats.stream_health" => part(
            json!({}),
            rows(answer.at("stream_health"), "camera_id"),
            offset,
        ),
        "picture_health.status" => {
            let picture = picture_asked(params);
            let cameras = answer
                .at("cameras")
                .as_object()
                .map(|cameras| {
                    cameras
                        .iter()
                        .filter(|(id, _)| !hidden.contains(*id))
                        .map(|(id, health)| {
                            let mut health = health.clone();
                            if let Some(fields) = health.as_object_mut() {
                                fields.retain(|key, value| {
                                    !key.ends_with("_jpeg")
                                        || (Some(key.as_str()) == picture
                                            && value
                                                .as_str()
                                                .is_some_and(|b| b.len() <= MAX_PICTURE))
                                });
                                fields.insert("camera_id".into(), json!(id));
                            }
                            health
                        })
                        .collect()
                })
                .unwrap_or_default();
            part(
                json!({"enabled": answer.at("settings").at("enabled")}),
                cameras,
                offset,
            )
        }
        "playback.get_coverage" => {
            let mut answer = answer.clone();
            if let Some(gaps) = answer.get_mut("gaps").and_then(Value::as_array_mut) {
                let extra = gaps.len().saturating_sub(MAX_GAPS);
                gaps.drain(..extra);
                answer.set("gaps_left_out", json!(extra));
            }
            answer
        }
        "recording.proof.last_report" => {
            let report = answer.at("report");
            if !report.is_object() {
                return json!({"report": null});
            }
            let mut head = report.clone();
            let cameras = rows(report.at("cameras"), "id")
                .into_iter()
                .map(report_camera)
                .collect();
            if let Some(fields) = head.as_object_mut() {
                fields.remove("cameras");
                if !hidden.is_empty() {
                    // They count and name the cameras left out.
                    fields.remove("summary");
                    fields.remove("stopped_cameras");
                }
            }
            part(json!({"report": head}), cameras, offset)
        }
        // How far it is; the report itself is read with `last_report`.
        "recording.proof.status" => {
            let mut job = answer.at("job").clone();
            if let Some(fields) = job.as_object_mut() {
                fields.remove("report");
                fields.remove("digest");
            }
            json!({"job": job})
        }
        "storage.retention_forecast" => {
            let mut head = answer.clone();
            let hidden_warnings: HashSet<&str> = answer
                .at("cameras")
                .as_array()
                .into_iter()
                .flatten()
                .filter(|row| !shown(row, "id"))
                .filter_map(|row| row.at("warning").as_str())
                .collect();
            if let Some(warnings) = head.get_mut("warnings").and_then(Value::as_array_mut) {
                warnings.retain(|text| {
                    text.as_str()
                        .is_some_and(|text| !hidden_warnings.contains(text))
                });
            }
            if let Some(fields) = head.as_object_mut() {
                fields.remove("cameras");
                fields.remove("camera_targets");
                if !hidden.is_empty() {
                    // They may name a camera left out.
                    fields.remove("causes");
                }
            }
            part(head, rows(answer.at("cameras"), "id"), offset)
        }
        // The words, not the rules' own numbers behind them.
        "alerts.explain" => json!({
            "event_id": answer.at("event_id"),
            "camera_id": answer.at("camera_id"),
            "retrospective": answer.at("retrospective"),
            "fired": answer.at("fired"),
            "summary": answer.at("summary"),
            "lines": answer.at("lines"),
        }),
        "alerts.snooze" | "alerts.unsnooze" => {
            let mut snoozes = answer.at("snoozes").clone();
            // By camera id, as `alerts.get` has them.
            if let Some(by_camera) = snoozes.as_object_mut() {
                by_camera.retain(|camera, _| !hidden.contains(camera));
            }
            json!({"snoozes": snoozes})
        }
        _ => answer.clone(),
    }
}

/// A camera of a proof report: not the path of the recording it opened, and
/// at most [`MAX_REPORT_GAPS`] gaps.
fn report_camera(mut camera: Value) -> Value {
    if let Some(playback) = camera.get_mut("playback").and_then(Value::as_object_mut) {
        playback.remove("path");
    }
    if let Some(gaps) = camera.get_mut("gaps").and_then(Value::as_array_mut) {
        let extra = gaps.len().saturating_sub(MAX_REPORT_GAPS);
        gaps.truncate(MAX_REPORT_GAPS);
        if extra > 0 {
            camera.set("gaps_left_out", json!(extra));
        }
    }
    camera
}

/// `head` with the `cameras` from `offset` on that fit in [`PART_BYTES`] (at
/// least one), and where the next part starts.
fn part(mut head: Value, cameras: Vec<Value>, offset: usize) -> Value {
    let total = cameras.len();
    let mut bytes = 0;
    let mut taken = Vec::new();
    for camera in cameras.into_iter().skip(offset) {
        bytes += camera.to_string().len();
        if bytes > PART_BYTES && !taken.is_empty() {
            break;
        }
        taken.push(camera);
    }
    let next = offset.saturating_add(taken.len());
    head.set("cameras", Value::Array(taken));
    if next < total {
        head.set("next_offset", json!(next));
    }
    head
}

#[cfg(test)]
mod tests {
    use super::*;

    fn map(value: Value) -> Map<String, Value> {
        value.as_object().cloned().unwrap()
    }

    fn hide(ids: &[&str]) -> HashSet<String> {
        ids.iter().map(|id| (*id).to_owned()).collect()
    }

    #[test]
    fn requests_carry_only_their_own_fields_within_bounds() {
        let ask = |method: &str, params: Value| request(method, &map(params));
        let day: i64 = 86_400_000;
        assert_eq!(
            ask(
                "playback.get_coverage",
                json!({"camera_id": "a", "start_ms": 0, "end_ms": day, "path": "/etc"})
            )
            .unwrap(),
            map(json!({"camera_id": "a", "start_ms": 0, "end_ms": day}))
        );
        for bad in [
            json!({"camera_id": "a", "start_ms": 0, "end_ms": 40 * day}),
            json!({"camera_id": "a", "start_ms": day, "end_ms": 0}),
            json!({"camera_id": "", "start_ms": 0, "end_ms": day}),
            json!({"start_ms": 0, "end_ms": day}),
        ] {
            assert!(ask("playback.get_coverage", bad.clone()).is_err(), "{bad}");
        }
        // The portal runs the check; it never sends the digest.
        assert_eq!(
            ask(
                "recording.proof.start",
                json!({"window": "yesterday", "check_clocks": false, "send_digest": true})
            )
            .unwrap(),
            map(json!({"window": "yesterday", "check_clocks": false}))
        );
        assert_eq!(
            ask("stats.stream_health", json!({"offset": 3})).unwrap(),
            Map::new()
        );
        assert_eq!(
            ask("picture_health.status", json!({"camera_id": "a"})).unwrap()["pictures"],
            false
        );
        assert!(ask("alerts.explain", json!({"event_id": "1"})).is_err());
        assert!(ask("alerts.snooze", json!({"duration_sec": 60})).is_err());
    }

    /// 256 cameras with every measurement come in parts that each fit a
    /// sealed answer, and nothing is lost between them.
    #[test]
    fn many_cameras_come_in_parts_that_fit_an_answer() {
        let rows: Vec<Value> = (0..256)
            .map(|n| json!({"camera_id": format!("cam-{n}"), "findings": ["x".repeat(2_000)]}))
            .collect();
        let all = json!({ "stream_health": rows });
        let hidden = hide(&["cam-7"]);
        let mut seen = Vec::new();
        let mut offset = 0;
        loop {
            let part = answer(
                "stats.stream_health",
                &map(json!({ "offset": offset })),
                &all,
                &hidden,
            );
            assert!(part.to_string().len() < 190_000);
            for row in part["cameras"].as_array().unwrap() {
                seen.push(row["camera_id"].as_str().unwrap().to_owned());
            }
            match part["next_offset"].as_u64() {
                Some(next) => offset = next,
                None => break,
            }
        }
        assert_eq!(seen.len(), 255);
        assert!(!seen.contains(&"cam-7".to_owned()));
        // Past the end: nothing, and no further part.
        let past = answer(
            "stats.stream_health",
            &map(json!({"offset": 900})),
            &all,
            &hidden,
        );
        assert_eq!(past, json!({"cameras": []}));
    }

    #[test]
    fn a_report_names_no_file_and_no_camera_past_the_plan() {
        let gaps = vec![json!({"start_ts": 0, "end_ts": 1}); 50];
        let report = json!({"report": {
            "level": "warning", "summary": "Yard: 1 gap", "stopped_cameras": ["Yard"],
            "cameras": [
                {"id": "a", "name": "Gate", "gaps": gaps, "playback": {"status": "verified", "path": "/rec/a.mkv"}},
                {"id": "b", "name": "Yard"},
            ]}, "last_digest": {"deliveries": [{"error": "x"}]}});
        let all = answer(
            "recording.proof.last_report",
            &Map::new(),
            &report,
            &hide(&[]),
        );
        assert_eq!(all["report"]["summary"], "Yard: 1 gap");
        assert_eq!(all["cameras"][0]["gaps"].as_array().unwrap().len(), 20);
        assert_eq!(all["cameras"][0]["gaps_left_out"], 30);
        assert_eq!(all["cameras"][0]["playback"], json!({"status": "verified"}));
        assert!(all.get("last_digest").is_none());
        let some = answer(
            "recording.proof.last_report",
            &Map::new(),
            &report,
            &hide(&["b"]),
        );
        assert!(!some.to_string().contains("Yard"), "{some}");
        assert_eq!(
            answer(
                "recording.proof.last_report",
                &Map::new(),
                &json!({"report": null}),
                &hide(&[])
            ),
            json!({"report": null})
        );
    }

    #[test]
    fn forecast_warnings_about_a_camera_past_the_plan_are_left_out() {
        let forecast = json!({
            "available": true, "summary": "about 20 days kept",
            "cameras": [
                {"id": "a", "warning": null}, {"id": "b", "warning": "Yard: you asked for 9 days"}
            ],
            "camera_targets": {"b": 9}, "causes": ["Yard is new"],
            "warnings": ["You asked for 30 days", "Yard: you asked for 9 days"],
        });
        let shown = answer(
            "storage.retention_forecast",
            &Map::new(),
            &forecast,
            &hide(&["b"]),
        );
        assert_eq!(shown["warnings"], json!(["You asked for 30 days"]));
        assert_eq!(shown["cameras"].as_array().unwrap().len(), 1);
        assert!(!shown.to_string().contains("Yard"), "{shown}");
    }

    #[test]
    fn one_picture_is_sent_at_a_time_and_only_when_asked() {
        let status = json!({"settings": {"enabled": true, "disabled_cameras": ["z"]},
            "cameras": {"a": {"status": "ok", "reference_jpeg": "AAAA", "current_jpeg": "BBBB"}}});
        let ask =
            |params: Value| answer("picture_health.status", &map(params), &status, &hide(&[]));
        assert_eq!(
            ask(json!({})),
            json!({"enabled": true, "cameras": [{"camera_id": "a", "status": "ok"}]})
        );
        let one = ask(json!({"camera_id": "a", "picture": "current"}));
        assert_eq!(one["cameras"][0]["current_jpeg"], "BBBB");
        assert!(one["cameras"][0].get("reference_jpeg").is_none());
    }
}
