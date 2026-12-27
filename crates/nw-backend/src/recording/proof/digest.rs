//! A report in a few plain sentences, for a phone notification:
//!
//! "All 8 cameras recorded fully yesterday. Oldest footage: 21 days. Drive OK."
//!
//! "1 of 8 cameras missed some recording yesterday. Back yard: recorded 23 h
//! 24 min of 24 h, with 2 interruptions. Oldest footage: 21 days. Drive OK."
//!
//! How bad it was is judged by how much was missed, in the words of the app's
//! and the portal's Test My System (`tests/fixtures/recording-proof-words.json`
//! holds all three to the same ones): change them together.
//!
//! Then, only when there is something to say: a drive low on space or with
//! storage problems, camera clocks that are off, failed alert deliveries,
//! latest recordings that did not open. Long lists are cut short ("+2 more").

use super::{
    AlertHealth, CameraProof, DriveState, PlaybackStatus, ProofReport, ScheduleKind, StorageProof,
    Verdict,
};

/// Names listed in one sentence; the rest are counted.
pub const MAX_NAMES_LISTED: usize = 3;
/// Cameras with problems listed; the rest are counted.
pub const MAX_CAMERAS_LISTED: usize = 5;
/// Under this much recorded (percent), a camera "recorded very little".
const LITTLE_PCT: f64 = 50.0;
/// Interruptions this much alike (of the most a camera missed) have one cause.
const SAME_SHARE: f64 = 0.8;
const SAME_TIMES: &str = "The cameras were interrupted at the same times, so the recorder itself \
                          was probably off or restarting, not the cameras.";

/// "HH:MM" on the recorder's clock (`crate::local_time`).
pub fn clock(ms: i64) -> String {
    let at = time::OffsetDateTime::from_unix_timestamp(ms.div_euclid(1000))
        .unwrap_or(time::OffsetDateTime::UNIX_EPOCH);
    let local = crate::local_time::local(at);
    format!("{:02}:{:02}", local.hour(), local.minute())
}

/// "14:02–14:09" on the recorder's clock.
pub fn gap_label(start_ms: i64, end_ms: i64) -> String {
    format!("{}–{}", clock(start_ms), clock(end_ms))
}

/// "Thu 24 Dec" on the recorder's clock.
pub fn day_label(ms: i64) -> String {
    let at = time::OffsetDateTime::from_unix_timestamp(ms.div_euclid(1000))
        .unwrap_or(time::OffsetDateTime::UNIX_EPOCH);
    let local = crate::local_time::local(at);
    let weekday = ["Mon", "Tue", "Wed", "Thu", "Fri", "Sat", "Sun"]
        .get(usize::from(local.weekday().number_days_from_monday()))
        .copied()
        .unwrap_or_default();
    format!("{weekday} {} {}", local.day(), month(local.month()))
}

/// "24 Dec 09:14" on the recorder's clock.
pub fn moment_label(ms: i64) -> String {
    let at = time::OffsetDateTime::from_unix_timestamp(ms.div_euclid(1000))
        .unwrap_or(time::OffsetDateTime::UNIX_EPOCH);
    let local = crate::local_time::local(at);
    format!(
        "{} {} {:02}:{:02}",
        local.day(),
        month(local.month()),
        local.hour(),
        local.minute()
    )
}

fn month(month: time::Month) -> &'static str {
    [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ]
    .get(usize::from(u8::from(month)).saturating_sub(1))
    .copied()
    .unwrap_or_default()
}

/// A clock offset: "+3m 12s", "-45s", "+1h 2m".
pub fn offset_text(secs: i64) -> String {
    let sign = if secs < 0 { "-" } else { "+" };
    let total = secs.unsigned_abs();
    let (hours, minutes, seconds) = (total / 3600, total % 3600 / 60, total % 60);
    let body = if hours > 0 {
        format!("{hours}h {minutes}m")
    } else if minutes > 0 {
        format!("{minutes}m {seconds}s")
    } else {
        format!("{seconds}s")
    };
    format!("{sign}{body}")
}

/// "4.2 GB" (gibibytes, as the drive warnings say it).
pub fn bytes_text(bytes: u64) -> String {
    const GIB: f64 = 1024.0 * 1024.0 * 1024.0;
    format!("{:.1} GB", bytes as f64 / GIB)
}

fn plural(count: usize, one: &str, many: &str) -> String {
    format!("{count} {}", if count == 1 { one } else { many })
}

/// Cameras held to a schedule: those meant to record continuously.
fn held(report: &ProofReport) -> Vec<&CameraProof> {
    report
        .cameras
        .iter()
        .filter(|camera| {
            matches!(
                camera.verdict,
                Verdict::Full | Verdict::Gaps | Verdict::NoFootage
            )
        })
        .collect()
}

/// "45 s", "12 min", "2 h 5 min", "3 days": to the minute.
fn duration_text(secs: i64) -> String {
    let secs = secs.max(1);
    if secs < 60 {
        return format!("{secs} s");
    }
    let minutes = (secs + 30) / 60;
    let (hours, rest) = (minutes / 60, minutes % 60);
    match (hours, rest) {
        (0, _) => format!("{minutes} min"),
        (48.., _) => format!("{} days", (hours + 12) / 24),
        (_, 0) => format!("{hours} h"),
        _ => format!("{hours} h {rest} min"),
    }
}

/// Recorded nothing, or less than half of what it should have.
fn little(camera: &CameraProof) -> bool {
    match camera.verdict {
        Verdict::NoFootage => true,
        Verdict::Gaps => camera.coverage_pct < LITTLE_PCT,
        _ => false,
    }
}

fn camera_line(camera: &CameraProof) -> String {
    if camera.verdict == Verdict::NoFootage {
        return format!("{}: recorded nothing.", camera.name);
    }
    format!(
        "{}: recorded {} of {}, with {}.",
        camera.name,
        duration_text(camera.recorded_secs),
        duration_text(camera.scheduled_secs),
        plural(camera.gaps.len(), "interruption", "interruptions")
    )
}

/// What two lists of times, each in order, share. One pass: a camera may have
/// dropped out every minute of the day, and there may be 256 of them.
fn overlap(ours: &[(i64, i64)], theirs: &[(i64, i64)]) -> Vec<(i64, i64)> {
    let mut shared = Vec::new();
    let (mut left, mut right) = (ours.iter().peekable(), theirs.iter().peekable());
    while let (Some(&&a), Some(&&b)) = (left.peek(), right.peek()) {
        let (start, end) = (a.0.max(b.0), a.1.min(b.1));
        if end > start {
            shared.push((start, end));
        }
        if a.1 < b.1 {
            left.next();
        } else {
            right.next();
        }
    }
    shared
}

/// Whether two or more cameras, and all that recorded, missed the same times.
fn same_times(held: &[&CameraProof]) -> bool {
    if held.iter().any(|camera| camera.verdict == Verdict::Full) {
        return false;
    }
    let missed: Vec<Vec<(i64, i64)>> = held
        .iter()
        .filter(|camera| camera.verdict == Verdict::Gaps && !camera.gaps.is_empty())
        .map(|camera| {
            let mut gaps: Vec<_> = camera
                .gaps
                .iter()
                .map(|gap| (gap.start_ts, gap.end_ts))
                .collect();
            gaps.sort_unstable();
            gaps
        })
        .collect();
    let [first, others @ ..] = missed.as_slice() else {
        return false;
    };
    if others.is_empty() {
        return false;
    }
    let total =
        |times: &[(i64, i64)]| -> i64 { times.iter().map(|(start, end)| end - start).sum() };
    let most = missed.iter().map(|times| total(times)).max().unwrap_or(0);
    let common = others
        .iter()
        .fold(first.clone(), |common, times| overlap(&common, times));
    most > 0 && total(&common) as f64 >= SAME_SHARE * most as f64
}

/// What needs a look when the recordings are fine.
fn other_problem(report: &ProofReport) -> &'static str {
    if report.storage.state == DriveState::Low {
        "the recording drive is almost full"
    } else if report.storage.error_events_24h.unwrap_or(0) > 0 {
        "the recording drive had a problem"
    } else if report.alerts.state == AlertHealth::Failing {
        "alerts are not getting through"
    } else {
        "something else needs a look"
    }
}

/// Set to record, but its recordings (or these settings) start later.
fn too_new(camera: &CameraProof) -> bool {
    camera.verdict == Verdict::NotScheduled
        && matches!(
            camera.schedule,
            ScheduleKind::Continuous | ScheduleKind::Scheduled
        )
        && camera.note.is_some()
}

/// How it went, first thing: judged by what was missed.
fn headline(report: &ProofReport, held: &[&CameraProof]) -> String {
    let period = report.window.phrase();
    let cameras = |count: usize, what: &str| match (count, held.len()) {
        (1, 1) => format!("Your camera {what} {period}."),
        (count, all) if count == all => format!("All {all} cameras {what} {period}."),
        (count, all) => format!("{count} of {all} cameras {what} {period}."),
    };
    let littles = held.iter().filter(|camera| little(camera)).count();
    let missed = held
        .iter()
        .filter(|camera| camera.verdict != Verdict::Full)
        .count();
    if report.storage.state == DriveState::Missing {
        let mut text = "A recording drive cannot be reached.".to_owned();
        if missed > 0 {
            text.push(' ');
            text.push_str(&cameras(missed, "missed recording"));
        }
        text
    } else if littles > 0 {
        let nothing = held
            .iter()
            .filter(|camera| little(camera))
            .all(|camera| camera.verdict == Verdict::NoFootage);
        cameras(
            littles,
            if nothing {
                "recorded nothing"
            } else {
                "recorded very little"
            },
        )
    } else if missed > 0 {
        cameras(missed, "missed some recording")
    } else if report.cameras.is_empty() {
        "No cameras are set up.".into()
    } else if level(report) != "ok" {
        let other = other_problem(report);
        if held.is_empty() {
            let (first, rest) = other.split_at(1);
            format!("{}{rest}.", first.to_uppercase())
        } else {
            format!("Every camera recorded fully, but {other}.")
        }
    } else if !held.is_empty() {
        cameras(held.len(), "recorded fully")
    } else if report.cameras.iter().any(too_new) {
        "Too early to say: recording has only just started.".into()
    } else {
        format!("No camera was set to record all the time {period}.")
    }
}

/// The drive sentence, if there is anything to say.
pub fn drive_line(storage: &StorageProof) -> Option<String> {
    let errors = storage.error_events_24h.unwrap_or(0);
    let errors_text = (errors > 0).then(|| plural(errors as usize, "error", "errors"));
    let free = storage.free_bytes.map(bytes_text);
    let warning = |free: Option<String>, errors_text: Option<String>| match (free, errors_text) {
        (Some(free), Some(errors)) => format!("Drive warning: {free} free ({errors})."),
        (Some(free), None) => format!("Drive warning: {free} free."),
        (None, Some(errors)) => format!("Drive warning: {errors}."),
        (None, None) => "Drive warning: low on space.".into(),
    };
    match storage.state {
        DriveState::Missing => {
            let what = storage
                .drives
                .iter()
                .find(|drive| drive.state == DriveState::Missing)
                .map(|drive| drive.reason.clone().unwrap_or_else(|| drive.path.clone()))
                .unwrap_or_else(|| "a recording drive".into());
            Some(match errors_text {
                Some(errors) => format!("Drive missing: {what} ({errors})."),
                None => format!("Drive missing: {what}."),
            })
        }
        DriveState::Low => Some(warning(free, errors_text)),
        DriveState::Ok if errors > 0 => Some(warning(free, errors_text)),
        DriveState::Ok => Some("Drive OK.".into()),
        DriveState::Unknown => {
            errors_text.map(|errors| format!("Storage: {errors} in the last 24 hours."))
        }
    }
}

fn clock_line(report: &ProofReport) -> Option<String> {
    let drifting: Vec<String> = report
        .cameras
        .iter()
        .filter_map(|camera| {
            let clock = camera.clock.as_ref().filter(|clock| clock.drifting)?;
            Some(format!(
                "{} ({})",
                camera.name,
                offset_text(clock.offset_secs?)
            ))
        })
        .collect();
    if drifting.is_empty() {
        return None;
    }
    let mut listed: Vec<String> = drifting.iter().take(MAX_NAMES_LISTED).cloned().collect();
    if drifting.len() > MAX_NAMES_LISTED {
        listed.push(format!("+{} more", drifting.len() - MAX_NAMES_LISTED));
    }
    Some(format!("Clock drift: {}.", listed.join(", ")))
}

fn alert_line(report: &ProofReport) -> Option<String> {
    let failed = report.alerts.recent_failed;
    if failed == 0 && report.alerts.state != AlertHealth::Failing {
        return None;
    }
    Some(format!(
        "Alert delivery: {}.",
        plural(failed.max(1), "recent failure", "recent failures")
    ))
}

/// A latest recording that was found and did not open.
fn playback_failed(camera: &CameraProof) -> bool {
    camera.playback.as_ref().is_some_and(|check| {
        matches!(
            check.status,
            PlaybackStatus::Unreadable
                | PlaybackStatus::Missing
                | PlaybackStatus::Empty
                | PlaybackStatus::TimedOut
        )
    })
}

fn playback_line(report: &ProofReport) -> Option<String> {
    let failed: Vec<&str> = report
        .cameras
        .iter()
        .filter(|camera| playback_failed(camera))
        .map(|camera| camera.name.as_str())
        .collect();
    if failed.is_empty() {
        return None;
    }
    let mut listed: Vec<String> = failed
        .iter()
        .take(MAX_NAMES_LISTED)
        .map(|name| (*name).to_owned())
        .collect();
    if failed.len() > MAX_NAMES_LISTED {
        listed.push(format!("+{} more", failed.len() - MAX_NAMES_LISTED));
    }
    Some(format!(
        "Latest recording did not open: {}.",
        listed.join(", ")
    ))
}

/// The cameras the camera limit stopped: never left out of "all cameras".
fn stopped_line(report: &ProofReport) -> Option<String> {
    let stopped = &report.stopped_cameras;
    if stopped.is_empty() {
        return None;
    }
    let mut listed: Vec<String> = stopped.iter().take(MAX_NAMES_LISTED).cloned().collect();
    if stopped.len() > MAX_NAMES_LISTED {
        listed.push(format!("+{} more", stopped.len() - MAX_NAMES_LISTED));
    }
    Some(format!(
        "Not recording, over the camera limit: {}.",
        listed.join(", ")
    ))
}

/// The digest: what the report says, in a few sentences.
pub fn summary(report: &ProofReport) -> String {
    let held = held(report);
    let mut parts = vec![headline(report, &held)];
    if report.storage.state != DriveState::Missing && same_times(&held) {
        parts.push(SAME_TIMES.into());
    }
    // The ones that recorded least first: the list is cut short.
    let (worst, rest): (Vec<&CameraProof>, Vec<&CameraProof>) = held
        .iter()
        .filter(|camera| camera.verdict != Verdict::Full)
        .partition(|camera| little(camera));
    let problems = worst.len() + rest.len();
    parts.extend(
        worst
            .into_iter()
            .chain(rest)
            .take(MAX_CAMERAS_LISTED)
            .map(camera_line),
    );
    let unlisted = problems.saturating_sub(MAX_CAMERAS_LISTED);
    if unlisted > 0 {
        let noun = if unlisted == 1 { "camera" } else { "cameras" };
        parts.push(format!("+{unlisted} more {noun} with problems."));
    }
    parts.extend(stopped_line(report));
    if let Some(days) = report.oldest_footage_days {
        parts.push(match days {
            0 => "Oldest footage: less than a day.".into(),
            1 => "Oldest footage: 1 day.".into(),
            days => format!("Oldest footage: {days} days."),
        });
    }
    parts.extend(drive_line(&report.storage));
    parts.extend(clock_line(report));
    parts.extend(alert_line(report));
    parts.extend(playback_line(report));
    parts.join(" ")
}

/// How the report reads at a glance: "error" (a camera recorded nothing, a
/// drive is missing), "warning" (gaps, a drive low or with problems, clocks
/// off, failed alerts, a latest recording that did not open) or "ok".
pub fn level(report: &ProofReport) -> &'static str {
    let no_footage = report
        .cameras
        .iter()
        .any(|camera| camera.verdict == Verdict::NoFootage);
    if no_footage || report.storage.state == DriveState::Missing {
        return "error";
    }
    let warning = report
        .cameras
        .iter()
        .any(|camera| camera.verdict == Verdict::Gaps || playback_failed(camera))
        || !report.stopped_cameras.is_empty()
        || report.storage.state == DriveState::Low
        || report.storage.error_events_24h.unwrap_or(0) > 0
        || clock_line(report).is_some()
        || alert_line(report).is_some();
    if warning {
        "warning"
    } else {
        "ok"
    }
}

/// The digest notification's title.
pub fn title(site: &str, test: bool) -> String {
    if test {
        format!("Recording proof (test) · {site}")
    } else {
        format!("Recording proof · {site}")
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::recording::proof::{
        AlertDeliveryProof, ClockCheck, DriveProof, Gap, PlaybackCheck, ScheduleKind, Window,
    };

    pub(crate) fn camera(name: &str, verdict: Verdict) -> CameraProof {
        CameraProof {
            id: name.to_lowercase().replace(' ', "-"),
            name: name.into(),
            schedule: match verdict {
                Verdict::EventOnly => ScheduleKind::EventOnly,
                Verdict::NotScheduled => ScheduleKind::Off,
                _ => ScheduleKind::Continuous,
            },
            verdict,
            scheduled_secs: 86_400,
            recorded_secs: 86_400,
            coverage_pct: 100.0,
            gaps: Vec::new(),
            segment_count: 1440,
            note: None,
            clock: None,
            playback: None,
        }
    }

    pub(crate) fn gap(label: &str) -> Gap {
        Gap {
            start_ts: 0,
            end_ts: 60_000,
            duration_secs: 60,
            label: label.into(),
        }
    }

    pub(crate) fn report(cameras: Vec<CameraProof>) -> ProofReport {
        ProofReport {
            generated_at_ms: 0,
            window: Window::Yesterday,
            window_start_ms: 0,
            window_end_ms: 86_400_000,
            window_label: "Thu 24 Dec".into(),
            timezone: None,
            cameras,
            stopped_cameras: Vec::new(),
            oldest_footage_ts: Some(0),
            oldest_footage_days: Some(21),
            storage: StorageProof {
                state: DriveState::Ok,
                drives: vec![DriveProof {
                    path: "/rec".into(),
                    state: DriveState::Ok,
                    total_bytes: Some(4_000_000_000_000),
                    free_bytes: Some(1_000_000_000_000),
                    reason: None,
                }],
                free_bytes: Some(1_000_000_000_000),
                total_bytes: Some(4_000_000_000_000),
                error_events_24h: Some(0),
            },
            alerts: AlertDeliveryProof {
                state: AlertHealth::Healthy,
                channels: 1,
                recent_ok: 3,
                recent_failed: 0,
                last_error: None,
            },
            clocks_checked: false,
            playback_checked: false,
            summary: String::new(),
            level: "ok",
        }
    }

    fn healthy(count: usize) -> Vec<CameraProof> {
        (1..=count)
            .map(|i| camera(&format!("Camera {i}"), Verdict::Full))
            .collect()
    }

    #[test]
    fn all_cameras_healthy() {
        let report = report(healthy(8));
        assert_eq!(
            summary(&report),
            "All 8 cameras recorded fully yesterday. Oldest footage: 21 days. Drive OK."
        );
        assert_eq!(level(&report), "ok");
        let mut one = super::tests::report(healthy(1));
        one.window = Window::Last24h;
        one.oldest_footage_days = Some(1);
        assert_eq!(
            summary(&one),
            "Your camera recorded fully in the last 24 hours. Oldest footage: 1 day. Drive OK."
        );
        // Cameras not held to a schedule are left out of the count.
        let mut cameras = healthy(2);
        cameras.push(camera("Porch", Verdict::EventOnly));
        cameras.push(camera("Spare", Verdict::NotScheduled));
        assert!(summary(&report_of(cameras)).starts_with("All 2 cameras recorded fully"));
    }

    fn report_of(cameras: Vec<CameraProof>) -> ProofReport {
        report(cameras)
    }

    #[test]
    fn cameras_with_gaps_are_named_with_how_much_they_recorded() {
        let mut cameras = healthy(7);
        let mut back = camera("Back yard", Verdict::Gaps);
        back.gaps = vec![gap("14:02–14:09"), gap("03:11–03:40")];
        back.recorded_secs = 84_240;
        back.coverage_pct = 97.5;
        cameras.push(back);
        let report = report(cameras);
        assert_eq!(
            summary(&report),
            "1 of 8 cameras missed some recording yesterday. Back yard: recorded 23 h 24 min \
             of 24 h, with 2 interruptions. Oldest footage: 21 days. Drive OK."
        );
        assert_eq!(level(&report), "warning");
    }

    #[test]
    fn many_gaps_and_many_cameras_are_cut_short() {
        let mut gate = camera("Gate", Verdict::Gaps);
        gate.gaps = (0..5).map(|i| gap(&format!("0{i}:00–0{i}:10"))).collect();
        let mut cameras = vec![gate, camera("Garage", Verdict::NoFootage)];
        let text = summary(&report(cameras.clone()));
        assert!(
            text.starts_with(
                "1 of 2 cameras recorded nothing yesterday. Garage: recorded nothing. \
                 Gate: recorded 24 h of 24 h, with 5 interruptions."
            ),
            "{text}"
        );
        assert_eq!(level(&report(cameras.clone())), "error");
        for i in 0..6 {
            let mut more = camera(&format!("Extra {i}"), Verdict::Gaps);
            more.gaps = vec![gap("10:00–10:05")];
            cameras.push(more);
        }
        let text = summary(&report(cameras));
        assert!(
            text.contains("Extra 2: recorded 24 h of 24 h, with 1 interruption."),
            "{text}"
        );
        assert!(!text.contains("Extra 3:"), "{text}");
        assert!(text.contains("+3 more cameras with problems."), "{text}");
    }

    #[test]
    fn drive_problems_are_said() {
        let mut low = report(healthy(2));
        low.storage.state = DriveState::Low;
        low.storage.free_bytes = Some(4_509_715_660);
        low.storage.error_events_24h = Some(2);
        assert!(
            summary(&low).ends_with("Drive warning: 4.2 GB free (2 errors)."),
            "{}",
            summary(&low)
        );
        assert_eq!(level(&low), "warning");
        let mut errors_only = report(healthy(2));
        errors_only.storage.error_events_24h = Some(1);
        assert!(summary(&errors_only).contains("Drive warning: 931.3 GB free (1 error)."));
        let mut missing = report(healthy(2));
        missing.storage.state = DriveState::Missing;
        missing.storage.drives[0].state = DriveState::Missing;
        missing.storage.drives[0].reason = Some("/mnt/nas is not mounted".into());
        assert!(summary(&missing).ends_with("Drive missing: /mnt/nas is not mounted."));
        assert_eq!(level(&missing), "error");
        let mut unknown = report(healthy(2));
        unknown.storage.state = DriveState::Unknown;
        unknown.storage.error_events_24h = None;
        assert!(summary(&unknown).ends_with("Oldest footage: 21 days."));
    }

    #[test]
    fn clock_drift_failed_alerts_and_unreadable_recordings_are_said() {
        let mut cameras = healthy(2);
        cameras[0].name = "Front door".into();
        cameras[0].clock = Some(ClockCheck {
            offset_secs: Some(192),
            note: None,
            drifting: true,
        });
        cameras[1].clock = Some(ClockCheck {
            offset_secs: Some(-4),
            note: None,
            drifting: false,
        });
        let mut drifting = report(cameras);
        drifting.clocks_checked = true;
        assert!(summary(&drifting).ends_with("Drive OK. Clock drift: Front door (+3m 12s)."));
        assert_eq!(level(&drifting), "warning");

        let mut failing = report(healthy(3));
        failing.alerts.state = AlertHealth::Failing;
        failing.alerts.recent_failed = 1;
        assert!(summary(&failing).ends_with("Alert delivery: 1 recent failure."));
        assert_eq!(level(&failing), "warning");

        let mut cameras = healthy(2);
        cameras[1].playback = Some(PlaybackCheck {
            status: PlaybackStatus::Unreadable,
            path: Some("/rec/a.mkv".into()),
            start_ts: None,
            end_ts: None,
            size_bytes: Some(10),
        });
        cameras[0].playback = Some(PlaybackCheck {
            status: PlaybackStatus::Verified,
            path: None,
            start_ts: None,
            end_ts: None,
            size_bytes: None,
        });
        let unreadable = report(cameras);
        assert!(summary(&unreadable).ends_with("Latest recording did not open: Camera 2."));
        assert_eq!(level(&unreadable), "warning");
    }

    #[test]
    fn no_cameras_or_none_scheduled() {
        let mut none = report(Vec::new());
        none.oldest_footage_days = None;
        assert_eq!(summary(&none), "No cameras are set up. Drive OK.");
        let events = report(vec![
            camera("Porch", Verdict::EventOnly),
            camera("Spare", Verdict::NotScheduled),
        ]);
        assert!(summary(&events).starts_with("No camera was set to record all the time yesterday."));
        assert_eq!(level(&events), "ok");
        let off = report(vec![camera("Spare", Verdict::NotScheduled)]);
        assert!(
            summary(&off).starts_with("No camera was set to record all the time yesterday. Oldest")
        );
    }

    /// The app's, the portal's and this message's words are the same ones.
    #[test]
    fn the_words_are_those_of_test_my_system() {
        let cases: serde_json::Value = serde_json::from_str(include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../tests/fixtures/recording-proof-words.json"
        )))
        .unwrap();
        let cases = cases.as_array().unwrap();
        assert!(cases.len() > 10);
        for case in cases {
            let raw = &case["report"];
            let int = |value: &serde_json::Value| value.as_i64();
            let mut report = report(Vec::new());
            for camera_raw in raw["cameras"].as_array().unwrap() {
                let verdict = match camera_raw["verdict"].as_str().unwrap() {
                    "full" => Verdict::Full,
                    "gaps" => Verdict::Gaps,
                    "no_footage" => Verdict::NoFootage,
                    "event_only" => Verdict::EventOnly,
                    _ => Verdict::NotScheduled,
                };
                let mut one = camera(camera_raw["name"].as_str().unwrap(), verdict);
                if camera_raw["schedule"] == "continuous" {
                    one.schedule = ScheduleKind::Continuous;
                }
                one.scheduled_secs = int(&camera_raw["scheduled_secs"]).unwrap();
                one.recorded_secs = int(&camera_raw["recorded_secs"]).unwrap();
                one.coverage_pct = camera_raw["coverage_pct"].as_f64().unwrap();
                one.note = camera_raw["note"].as_str().map(str::to_owned);
                one.gaps = camera_raw["gaps"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|raw| Gap {
                        start_ts: int(&raw["start_ts"]).unwrap(),
                        end_ts: int(&raw["end_ts"]).unwrap(),
                        duration_secs: 0,
                        label: String::new(),
                    })
                    .collect();
                one.clock = int(&camera_raw["clock"]["offset_secs"]).map(|secs| ClockCheck {
                    offset_secs: Some(secs),
                    note: None,
                    drifting: camera_raw["clock"]["drifting"] == true,
                });
                report.cameras.push(one);
            }
            if raw["window"] == "last_24h" {
                report.window = Window::Last24h;
            }
            report.storage.state = match raw["storage"]["state"].as_str().unwrap() {
                "ok" => DriveState::Ok,
                "low" => DriveState::Low,
                "missing" => DriveState::Missing,
                _ => DriveState::Unknown,
            };
            report.storage.error_events_24h = raw["storage"]["error_events_24h"].as_u64();
            if raw["alerts"]["state"] == "failing" {
                report.alerts.state = AlertHealth::Failing;
                report.alerts.recent_failed = 1;
            }
            report.stopped_cameras = raw["stopped_cameras"]
                .as_array()
                .into_iter()
                .flatten()
                .map(|name| name.as_str().unwrap().to_owned())
                .collect();
            let (text, name) = (summary(&report), &case["case"]);
            let said = &case["overview"];
            let headline = format!("{}.", said["headline"].as_str().unwrap());
            assert!(text.starts_with(&headline), "{name}: {text}");
            assert_eq!(level(&report), raw["level"], "{name}");
            let lines = said["lines"].as_array().unwrap();
            assert_eq!(
                text.contains(SAME_TIMES),
                lines.iter().any(|line| line == SAME_TIMES),
                "{name}: {text}"
            );
            for line in case["cameras"].as_array().unwrap() {
                let words = line[3].as_str().unwrap();
                if let Some(how_much) = words.strip_prefix("Recorded ") {
                    assert!(
                        text.contains(&format!("recorded {how_much}")),
                        "{name}: {text}"
                    );
                }
            }
        }
    }

    /// Two cameras that drop out all day are compared in one pass, not every
    /// interruption against every other.
    #[test]
    fn shared_times_are_found_in_one_pass() {
        let ours: Vec<_> = (0..40_000).map(|n| (n * 10, n * 10 + 5)).collect();
        let theirs: Vec<_> = (0..40_000).map(|n| (n * 10 + 2, n * 10 + 7)).collect();
        let started = std::time::Instant::now();
        let shared = overlap(&ours, &theirs);
        assert!(started.elapsed() < std::time::Duration::from_secs(2));
        assert_eq!(shared.len(), 40_000);
        assert_eq!(shared[1], (12, 15));
        assert!(overlap(&ours, &[]).is_empty());
    }

    #[test]
    fn texts_are_short_and_in_the_recorders_time_zone() {
        assert_eq!(offset_text(192), "+3m 12s");
        assert_eq!(offset_text(-45), "-45s");
        assert_eq!(offset_text(3720), "+1h 2m");
        assert_eq!(offset_text(0), "+0s");
        assert_eq!(bytes_text(4_509_715_660), "4.2 GB");
        assert_eq!(title("Home", false), "Recording proof · Home");
        assert_eq!(title("Home", true), "Recording proof (test) · Home");
        let _zone = crate::local_time::testing::change_blocking();
        crate::local_time::set_zone(Some("Asia/Tokyo")).unwrap();
        // 2026-12-24 05:02 UTC is 14:02 in Tokyo.
        let at = 1_798_088_520_000;
        assert_eq!(gap_label(at, at + 7 * 60_000), "14:02–14:09");
        assert_eq!(day_label(at), "Thu 24 Dec");
        assert_eq!(moment_label(at), "24 Dec 14:02");
    }
}
