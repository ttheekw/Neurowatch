//! An evidence pack's note on each camera's clock: how far it was from the
//! recorder's when the pack was made, so whoever reads the pack can judge
//! the times a camera put on its own pictures.
//!
//! Best effort and read only: one unauthenticated ONVIF
//! `GetSystemDateAndTime` per camera that has ONVIF set up, all at once,
//! within [`BUDGET`]. Nothing is changed on a camera, no password is sent,
//! and a camera that does not answer in time is noted as such: the check
//! never holds up or fails the pack.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde::Serialize;

/// How long all the checks of one pack may take together.
pub const BUDGET: Duration = Duration::from_secs(3);

/// One camera's clock, as the pack's summary reports it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ClockCheck {
    /// `checked`, `unavailable` (asked, no usable answer) or `not_checked`.
    pub state: &'static str,
    /// The camera's clock minus the recorder's (positive: the camera is
    /// ahead).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub offset_ms: Option<i64>,
    /// How far off the offset may be: cameras give whole seconds, and the
    /// answer took time to come back.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub accuracy_ms: Option<i64>,
    /// When it was checked (UTC, recorder clock).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub checked_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

impl ClockCheck {
    pub fn not_checked(reason: &str) -> Self {
        Self {
            state: "not_checked",
            offset_ms: None,
            accuracy_ms: None,
            checked_at: None,
            reason: Some(reason.to_owned()),
        }
    }

    pub fn unavailable(reason: &str) -> Self {
        Self {
            state: "unavailable",
            ..Self::not_checked(reason)
        }
    }

    /// The camera said it was `device_ms` in an answer that took
    /// `round_trip_ms`, to a question sent at `sent_ms` (recorder clock).
    pub fn checked(device_ms: i64, sent_ms: i64, round_trip_ms: i64) -> Self {
        let round_trip_ms = round_trip_ms.max(0);
        Self {
            state: "checked",
            offset_ms: Some(device_ms - (sent_ms + round_trip_ms / 2)),
            accuracy_ms: Some(1_000 + round_trip_ms / 2),
            checked_at: Some(crate::export::signing::utc_text(sent_ms)),
            reason: None,
        }
    }

    /// The offset for people: "camera 2.4 s ahead (± 1.1 s)".
    pub fn text(&self) -> String {
        match (self.state, self.offset_ms, self.accuracy_ms) {
            ("checked", Some(offset), Some(accuracy)) => {
                let seconds = |ms: i64| format!("{:.1} s", ms.unsigned_abs() as f64 / 1000.0);
                let side = if offset >= 0 { "ahead of" } else { "behind" };
                format!(
                    "camera clock {} {side} the recorder's (± {})",
                    seconds(offset),
                    seconds(accuracy)
                )
            }
            (state, _, _) => {
                let label = if state == "unavailable" {
                    "unavailable"
                } else {
                    "not checked"
                };
                match &self.reason {
                    Some(reason) => format!("{label}: {reason}"),
                    None => label.to_owned(),
                }
            }
        }
    }
}

/// The checks of one pack, by camera id, filled in as they finish.
pub type ClockResults = Arc<Mutex<HashMap<String, ClockCheck>>>;

/// The camera `device_url` without any user name or password written into
/// it: the time is asked without signing in.
fn without_credentials(device_url: &str) -> Option<String> {
    let mut url = url::Url::parse(device_url).ok()?;
    if !matches!(url.scheme(), "http" | "https") {
        return None;
    }
    let _ = url.set_username("");
    let _ = url.set_password(None);
    Some(url.into())
}

/// Ask each camera (`(id, ONVIF device URL)`) for its clock at once; each
/// answer goes into `results` as it comes. Returns when every camera
/// answered or [`BUDGET`] is over, whichever is first.
pub async fn check_all(cameras: Vec<(String, String)>, results: ClockResults) {
    let checks = cameras.into_iter().map(|(id, device_url)| {
        let results = Arc::clone(&results);
        async move {
            let check = check_one(&device_url).await;
            if let Ok(mut results) = results.lock() {
                results.insert(id, check);
            }
        }
    });
    let all = futures_util::future::join_all(checks);
    let _ = tokio::time::timeout(BUDGET + Duration::from_millis(250), all).await;
}

async fn check_one(device_url: &str) -> ClockCheck {
    let Some(url) = without_credentials(device_url) else {
        return ClockCheck::unavailable("the camera's ONVIF address cannot be used");
    };
    let client = match crate::discovery::onvif::SoapClient::new() {
        Ok(client) => client,
        Err(error) => return ClockCheck::unavailable(&error.to_string()),
    };
    let sent_ms = crate::events::now_ms();
    match client.device_time(&url, BUDGET).await {
        Ok((device_now, round_trip)) => {
            let device_ms = (device_now.unix_timestamp_nanos() / 1_000_000) as i64;
            ClockCheck::checked(device_ms, sent_ms, round_trip.as_millis() as i64)
        }
        Err(error) => ClockCheck::unavailable(&error.to_string()),
    }
}

/// What the pack says about camera `id`'s clock: its check, or why there is
/// none (`has_onvif`: the camera has ONVIF set up).
pub fn result_for(results: &ClockResults, id: &str, has_onvif: bool) -> ClockCheck {
    if !has_onvif {
        return ClockCheck::not_checked("the camera has no ONVIF connection set up");
    }
    results
        .lock()
        .ok()
        .and_then(|results| results.get(id).cloned())
        .unwrap_or_else(|| ClockCheck::not_checked("the check did not finish in time"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_offset_allows_for_half_the_round_trip_and_whole_seconds() {
        // Asked at 10.000 s, answered after 400 ms saying 12.000 s: the
        // camera read its clock at about 10.200 s.
        let check = ClockCheck::checked(12_000, 10_000, 400);
        assert_eq!(check.state, "checked");
        assert_eq!(check.offset_ms, Some(1_800));
        assert_eq!(check.accuracy_ms, Some(1_200));
        assert_eq!(
            check.checked_at.as_deref(),
            Some("1970-01-01T00:00:10.000Z")
        );
        assert_eq!(
            check.text(),
            "camera clock 1.8 s ahead of the recorder's (± 1.2 s)"
        );
        let behind = ClockCheck::checked(5_000, 10_000, 0);
        assert_eq!(behind.offset_ms, Some(-5_000));
        assert!(behind.text().contains("5.0 s behind"), "{}", behind.text());
    }

    #[test]
    fn a_camera_without_onvif_or_an_answer_is_noted_not_failed() {
        let results: ClockResults = Arc::default();
        let none = result_for(&results, "cam", false);
        assert_eq!(none.state, "not_checked");
        assert!(none.reason.unwrap().contains("no ONVIF"));
        let late = result_for(&results, "cam", true);
        assert_eq!(late.state, "not_checked");
        assert!(late.text().contains("did not finish in time"));
        results
            .lock()
            .unwrap()
            .insert("cam".into(), ClockCheck::unavailable("timed out"));
        assert_eq!(
            result_for(&results, "cam", true).text(),
            "unavailable: timed out"
        );
        let json = serde_json::to_value(ClockCheck::unavailable("x")).unwrap();
        assert_eq!(
            json,
            serde_json::json!({"state": "unavailable", "reason": "x"})
        );
    }

    #[test]
    fn the_time_is_asked_without_the_password_in_the_address() {
        assert_eq!(
            without_credentials("http://admin:secret@192.0.2.7/onvif/device_service").as_deref(),
            Some("http://192.0.2.7/onvif/device_service")
        );
        assert_eq!(without_credentials("ftp://192.0.2.7/x"), None);
        assert_eq!(without_credentials("not a url"), None);
    }

    #[tokio::test]
    async fn an_unreachable_camera_is_given_up_on_within_the_budget() {
        let results: ClockResults = Arc::default();
        let started = std::time::Instant::now();
        // A port nothing listens on, on this computer: refused at once.
        check_all(
            vec![(
                "cam".into(),
                "http://127.0.0.1:9/onvif/device_service".into(),
            )],
            Arc::clone(&results),
        )
        .await;
        assert!(started.elapsed() < BUDGET + Duration::from_secs(1));
        assert_eq!(result_for(&results, "cam", true).state, "unavailable");
    }
}
