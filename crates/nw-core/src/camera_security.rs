//! A camera's security check report (`camera.security.*`): data only.
//!
//! The recorder builds one report per camera from what it already knows (the
//! camera's settings, its certificate trust, the firmware version its ONVIF
//! service reported, the address it is configured at). A report never holds
//! a password, a username or a URL: only verdicts and plain-language text.

use serde::{Deserialize, Serialize};

/// How serious a finding is. Ordered from least to most serious, so a
/// camera's overall severity is the largest of its findings'.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Severity {
    /// The check does not apply to this camera (a USB camera, no TLS stream).
    NotApplicable,
    Ok,
    /// Worth knowing; nothing is wrong as far as the recorder can tell.
    Info,
    Warn,
    Critical,
}

/// Which check a finding comes from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CheckKind {
    /// The saved password is a well-known default, empty, or the username.
    DefaultPassword,
    /// Stream and control addresses without encryption (`rtsp://`, `http://`).
    Transport,
    /// The `rtsps://` certificate's trust: pinned, changed, or not checked.
    Certificate,
    /// The firmware version the camera reports, and when it changed.
    Firmware,
    /// The camera is configured at a public internet address.
    Exposure,
}

impl CheckKind {
    /// Every check, in the order a report lists them.
    pub const ALL: [CheckKind; 5] = [
        CheckKind::DefaultPassword,
        CheckKind::Transport,
        CheckKind::Certificate,
        CheckKind::Firmware,
        CheckKind::Exposure,
    ];
}

/// One check's outcome, with what to do about it in plain words.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SecurityFinding {
    pub check: CheckKind,
    pub severity: Severity,
    /// A short heading, e.g. "Default password".
    pub title: String,
    /// What was found, in a sentence or two.
    pub summary: String,
    /// What to do, one step per entry; empty when nothing needs doing.
    #[serde(default)]
    pub fix_steps: Vec<String>,
}

/// The firmware version a camera reported, and its last change.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct FirmwareInfo {
    pub current: Option<String>,
    /// The version before the last change, if one was seen.
    pub previous: Option<String>,
    /// When the change was first seen (Unix milliseconds).
    pub changed_at_ms: Option<i64>,
    /// When the current version was last reported (Unix milliseconds).
    pub seen_at_ms: Option<i64>,
}

/// A camera's security check.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CameraSecurityReport {
    pub camera_id: String,
    /// The most serious finding's severity.
    pub overall: Severity,
    /// One finding per check, in [`CheckKind::ALL`] order.
    pub findings: Vec<SecurityFinding>,
    pub firmware: FirmwareInfo,
    /// When the report was built (Unix milliseconds).
    pub checked_at_ms: i64,
    /// A re-check is running; a later report may say more.
    #[serde(default)]
    pub refreshing: bool,
}

impl CameraSecurityReport {
    /// The most serious severity among `findings` (`NotApplicable` for none).
    pub fn overall_of(findings: &[SecurityFinding]) -> Severity {
        findings
            .iter()
            .map(|finding| finding.severity)
            .max()
            .unwrap_or(Severity::NotApplicable)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn severities_are_ordered_and_written_in_snake_case() {
        assert!(Severity::NotApplicable < Severity::Ok);
        assert!(Severity::Ok < Severity::Info);
        assert!(Severity::Info < Severity::Warn);
        assert!(Severity::Warn < Severity::Critical);
        assert_eq!(
            serde_json::to_value(Severity::NotApplicable).unwrap(),
            serde_json::json!("not_applicable")
        );
        assert_eq!(
            serde_json::to_value(CheckKind::DefaultPassword).unwrap(),
            serde_json::json!("default_password")
        );
    }

    #[test]
    fn the_overall_severity_is_the_worst_finding() {
        let finding = |severity| SecurityFinding {
            check: CheckKind::Transport,
            severity,
            title: String::new(),
            summary: String::new(),
            fix_steps: Vec::new(),
        };
        assert_eq!(
            CameraSecurityReport::overall_of(&[]),
            Severity::NotApplicable
        );
        assert_eq!(
            CameraSecurityReport::overall_of(&[
                finding(Severity::Ok),
                finding(Severity::Warn),
                finding(Severity::Info),
            ]),
            Severity::Warn
        );
    }

    #[test]
    fn a_report_round_trips_and_tolerates_missing_optional_fields() {
        let report = CameraSecurityReport {
            camera_id: "cam".into(),
            overall: Severity::Info,
            findings: vec![SecurityFinding {
                check: CheckKind::Firmware,
                severity: Severity::Info,
                title: "Firmware".into(),
                summary: "Changed".into(),
                fix_steps: vec!["Check".into()],
            }],
            firmware: FirmwareInfo {
                current: Some("2.0".into()),
                previous: Some("1.0".into()),
                changed_at_ms: Some(5),
                seen_at_ms: Some(6),
            },
            checked_at_ms: 7,
            refreshing: false,
        };
        let text = serde_json::to_string(&report).unwrap();
        assert_eq!(
            serde_json::from_str::<CameraSecurityReport>(&text).unwrap(),
            report
        );
        let sparse: CameraSecurityReport = serde_json::from_value(serde_json::json!({
            "camera_id": "c", "overall": "ok", "findings": [], "firmware": {}, "checked_at_ms": 1
        }))
        .unwrap();
        assert!(!sparse.refreshing);
        assert_eq!(sparse.firmware, FirmwareInfo::default());
    }
}
