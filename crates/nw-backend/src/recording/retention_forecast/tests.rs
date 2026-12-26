use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use super::model::*;
use super::*;

/// 2026-12-25 12:00 UTC.
fn now() -> i64 {
    let date = time::Date::from_calendar_date(2026, time::Month::December, 25).unwrap();
    let at = time::PrimitiveDateTime::new(date, time::Time::from_hms(12, 0, 0).unwrap());
    at.assume_utc().unix_timestamp() * 1000
}

fn utc(_: i64) -> i64 {
    0
}

fn grid() -> DayGrid {
    DayGrid::new(now(), DAY_BUCKETS, &utc)
}

/// A camera that has written `per_day` bytes a day since `since_days` ago
/// (today half a day so far).
fn camera(id: &str, per_day: u64, since_days: f64) -> CameraFacts {
    let grid = grid();
    let oldest = now() - (since_days * DAY_MS as f64) as i64;
    let mut days = vec![per_day / 2];
    for index in 1..grid.starts.len() {
        let start = grid.starts[index];
        let end = grid.starts[index - 1];
        let bytes = if start >= oldest {
            per_day
        } else if end > oldest {
            (per_day as f64 * (end - oldest) as f64 / DAY_MS as f64) as u64
        } else {
            0
        };
        days.push(bytes);
    }
    CameraFacts {
        id: id.into(),
        name: format!("Camera {id}"),
        oldest_ms: Some(oldest),
        local_bytes: (per_day as f64 * since_days) as u64,
        days,
        group: Some(0),
        ..CameraFacts::default()
    }
}

fn drive(total_gib: u64, available_gib: u64, recorded_gib: u64) -> DriveFacts {
    DriveFacts {
        paths: vec!["/rec".into()],
        total: total_gib * GIB,
        available: available_gib * GIB,
        recorded: recorded_gib * GIB,
        stuck: false,
    }
}

fn facts(cameras: Vec<CameraFacts>, drives: Vec<DriveFacts>) -> Facts {
    Facts {
        now_ms: now(),
        threshold_percent: 90,
        grid: grid(),
        groups: vec![(0..drives.len()).collect()],
        cameras,
        drives,
        archive: None,
    }
}

fn near(value: Option<f64>, expected: f64) -> bool {
    value.is_some_and(|value| (value - expected).abs() < 0.6)
}

#[test]
fn days_kept_run_from_the_oldest_recording_to_now() {
    let forecast = forecast(
        &facts(
            vec![camera("a", 10 * GIB, 21.5)],
            vec![drive(1000, 785, 215)],
        ),
        &utc,
    );
    assert!(near(forecast.overall.days_kept, 21.5));
    assert!(forecast.summary_contains("about 21 days kept"));
    let cam = &forecast.cameras[0];
    assert!(near(cam.days_kept, 21.5));
    assert_eq!(cam.oldest_text.as_deref(), Some("4 Dec 2026"));
}

trait SummaryText {
    fn summary_contains(&self, text: &str) -> bool;
}

impl SummaryText for Forecast {
    fn summary_contains(&self, text: &str) -> bool {
        summary(self).contains(text)
    }
}

#[test]
fn the_daily_rate_averages_complete_days_only() {
    let grid = grid();
    // Started 2.5 days ago: day 1 and day 2 are complete; day 3 partial and
    // today never count.
    let mut cam = camera("a", 10 * GIB, 2.5);
    cam.days[0] = 100 * GIB; // a busy morning so far
    cam.days[3] = 50 * GIB; // the partial first day
    let rate = camera_rate(&cam, &grid, now()).unwrap();
    assert_eq!(rate.days, 2);
    assert!(!rate.estimated);
    assert!((rate.bytes_per_day - (10 * GIB) as f64).abs() < 1.0);

    // A camera recording on events: a quiet day counts as zero.
    cam.days[1] = 0;
    let rate = camera_rate(&cam, &grid, now()).unwrap();
    assert!((rate.bytes_per_day - (5 * GIB) as f64).abs() < 1.0);

    // Only the last week counts.
    let long = camera("b", 8 * GIB, 13.0);
    assert_eq!(camera_rate(&long, &grid, now()).unwrap().days, RATE_DAYS);

    // Less than a complete day: estimated from what it wrote, once 6 hours old.
    let mut young = camera("c", 0, 0.4);
    young.days = vec![4 * GIB];
    let rate = camera_rate(&young, &grid, now()).unwrap();
    assert!(rate.estimated && rate.days == 0);
    assert!((rate.bytes_per_day - 10.0 * GIB as f64).abs() < GIB as f64 * 0.01);
    young.oldest_ms = Some(now() - 3_600_000);
    assert!(
        camera_rate(&young, &grid, now()).is_none(),
        "an hour is not enough"
    );
}

#[test]
fn a_drive_not_yet_full_says_when_it_fills_and_what_it_will_hold() {
    // 1000 GB drive, 90% threshold: 900 GB for recordings; 200 GB used by
    // 20 days at 10 GB a day.
    let forecast = forecast(
        &facts(
            vec![camera("a", 10 * GIB, 20.0)],
            vec![drive(1000, 800, 200)],
        ),
        &utc,
    );
    let overall = &forecast.overall;
    assert_eq!(overall.state, State::Filling);
    assert!(
        near(overall.fills_in_days, 70.0),
        "{:?}",
        overall.fills_in_days
    );
    assert!(
        near(overall.projected_days, 90.0),
        "{:?}",
        overall.projected_days
    );
    let targets = Targets {
        days: Some(120),
        ..Targets::default()
    };
    let warnings = warnings(&forecast, &targets);
    assert_eq!(
        warnings,
        vec![(
            Scope::Overall,
            "You asked for 120 days; you currently keep 20. Drive fills in about 70 days at \
             this rate, and then about 90 days fit."
                .to_owned()
        )]
    );
    assert_eq!(
        summary(&forecast),
        "Oldest footage: 5 Dec 2026 · about 20 days kept · at this rate about 90 days"
    );
}

#[test]
fn a_full_drive_projects_its_steady_days() {
    // At the threshold: cleanup already deletes.
    let mut full = drive(1000, 100, 900);
    let forecast_full = forecast(
        &facts(vec![camera("a", 10 * GIB, 85.0)], vec![full.clone()]),
        &utc,
    );
    assert_eq!(forecast_full.overall.state, State::Steady);
    assert_eq!(forecast_full.overall.fills_in_days, None);
    assert!(near(forecast_full.overall.projected_days, 90.0));
    let short = warnings(
        &forecast_full,
        &Targets {
            days: Some(120),
            ..Targets::default()
        },
    );
    assert_eq!(
        short[0].1,
        "You asked for 120 days; you currently keep 85. Older footage is already being \
         deleted to make room; at this rate about 90 days fit."
    );
    // Stuck counts as full, wherever the numbers are.
    full.available = 500 * GIB;
    full.stuck = true;
    let stuck = forecast(&facts(vec![camera("a", 10 * GIB, 40.0)], vec![full]), &utc);
    assert_eq!(stuck.overall.state, State::Steady);
}

#[test]
fn several_drives_of_a_group_add_up_and_other_files_take_room() {
    let mut second = drive(1000, 1000, 0);
    second.paths = vec!["/rec2".into()];
    let two = forecast(
        &facts(
            vec![camera("a", 20 * GIB, 10.0)],
            vec![drive(1000, 800, 200), second],
        ),
        &utc,
    );
    assert_eq!(two.overall.drive_count, 2);
    assert!(near(two.overall.projected_days, 90.0)); // 1800 GB / 20 GB
    assert!(near(two.overall.fills_in_days, 80.0)); // (700 + 900) / 20
                                                    // 300 GB of other files on a 1000 GB drive: 600 GB left for recordings.
    let others = forecast(
        &facts(
            vec![camera("a", 10 * GIB, 10.0)],
            vec![drive(1000, 600, 100)],
        ),
        &utc,
    );
    assert_eq!(others.overall.other_bytes, 300 * GIB);
    assert!(near(others.overall.projected_days, 60.0));
}

#[test]
fn a_quota_bounds_its_camera_and_leaves_the_rest_to_the_others() {
    let mut capped = camera("a", 10 * GIB, 3.0);
    capped.quota_bytes = Some(50 * GIB);
    let free = camera("b", 10 * GIB, 3.0);
    let forecast = forecast(&facts(vec![capped, free], vec![drive(1000, 940, 60)]), &utc);
    let a = &forecast.cameras[0];
    let b = &forecast.cameras[1];
    assert!(a.quota_limited);
    assert!(near(a.projected_days, 5.0), "{:?}", a.projected_days);
    assert!(near(b.projected_days, 85.0), "{:?}", b.projected_days);
    assert!(near(forecast.overall.projected_days, 85.0));
    // Its own warning names its limit.
    let targets = Targets {
        cameras: BTreeMap::from([("a".to_owned(), 14)]),
        ..Targets::default()
    };
    let warnings = warnings(&forecast, &targets);
    assert_eq!(warnings.len(), 1);
    assert_eq!(warnings[0].0, Scope::Camera("a".into()));
    assert_eq!(
        warnings[0].1,
        "Camera a: you asked for 14 days; it currently keeps 3. Its 50 GB limit is reached in \
         about 2 days at this rate, and then about 5 days fit."
    );
}

#[test]
fn steady_days_share_capacity_among_cameras_and_respect_quotas() {
    assert_eq!(steady_days(100.0, &[]), None);
    assert_eq!(steady_days(100.0, &[(0.0, None)]), None);
    assert_eq!(steady_days(100.0, &[(10.0, None)]), Some(10.0));
    assert_eq!(steady_days(100.0, &[(5.0, None), (5.0, None)]), Some(10.0));
    // A quota of 10 (2 days at 5 a day): the other gets 90 / 5.
    assert_eq!(
        steady_days(100.0, &[(5.0, Some(10.0)), (5.0, None)]),
        Some(18.0)
    );
    // A quota bigger than its share changes nothing.
    assert_eq!(
        steady_days(100.0, &[(5.0, Some(500.0)), (5.0, None)]),
        Some(10.0)
    );
    // Every camera stops at its quota first: the drive never fills.
    assert_eq!(
        steady_days(100.0, &[(5.0, Some(10.0))]),
        Some(f64::INFINITY)
    );
}

#[test]
fn warning_texts_follow_the_situation() {
    let drive = Holder::Drives(1);
    // Filling: kept so far is above the target, the projection is not.
    assert_eq!(
        shortfall(
            30,
            None,
            Some(35.0),
            Some(22.4),
            State::Filling,
            Some(4.2),
            drive
        )
        .unwrap(),
        "You asked for 30 days; you keep 35 so far, but drive fills in about 4 days at this \
         rate, and then only about 22 days fit."
    );
    // Steady: kept now is enough, the projection is short.
    assert_eq!(
        shortfall(30, None, Some(31.0), Some(25.0), State::Steady, None, drive).unwrap(),
        "You asked for 30 days; you keep 31 now, but at this rate only about 25 days fit."
    );
    // Several drives, a camera.
    assert_eq!(
        shortfall(
            30,
            Some("Gate"),
            Some(18.0),
            Some(22.0),
            State::Filling,
            Some(0.5),
            Holder::Drives(2)
        )
        .unwrap(),
        "Gate: you asked for 30 days; it currently keeps 18. The recording drives fill in \
         less than a day at this rate, and then about 22 days fit."
    );
}

#[test]
fn no_warning_without_a_target_or_when_it_is_met() {
    let forecast = forecast(
        &facts(
            vec![camera("a", 10 * GIB, 20.0)],
            vec![drive(1000, 800, 200)],
        ),
        &utc,
    );
    assert!(warnings(&forecast, &Targets::default()).is_empty());
    // 30 days asked, 20 kept so far, 90 will fit: on track, no warning.
    let met = Targets {
        days: Some(30),
        cameras: BTreeMap::from([("a".to_owned(), 60)]),
    };
    assert!(warnings(&forecast, &met).is_empty());
    assert_eq!(
        shortfall(
            30,
            None,
            Some(5.0),
            Some(45.0),
            State::Filling,
            Some(3.0),
            Holder::Drives(1)
        ),
        None
    );
    assert_eq!(
        shortfall(
            30,
            None,
            Some(5.0),
            Some(5.0),
            State::NoData,
            None,
            Holder::Drives(1)
        ),
        None
    );
}

/// Fourteen complete days: `earlier` a day for the first eleven, `recent`
/// for the last three.
fn grown(id: &str, earlier: u64, recent: u64) -> CameraFacts {
    let mut cam = camera(id, earlier, 20.0);
    for day in 1..=RECENT_DAYS {
        cam.days[day] = recent;
    }
    cam
}

#[test]
fn a_grown_bitrate_is_a_cause_only_when_the_numbers_show_it() {
    let disk = || vec![drive(4000, 3000, 1000)];
    let up = forecast(&facts(vec![grown("a", 40 * GIB, 55 * GIB)], disk()), &utc);
    assert!(
        up.causes.contains(
            &"Recordings grew from about 40 GB/day to 55 GB/day over the last few days.".to_owned()
        ),
        "{:?}",
        up.causes
    );
    // Two cameras, one grew: it is named.
    let two = forecast(
        &facts(
            vec![
                grown("a", 40 * GIB, 60 * GIB),
                grown("b", 10 * GIB, 10 * GIB),
            ],
            disk(),
        ),
        &utc,
    );
    assert!(two
        .causes
        .iter()
        .any(|text| text.ends_with("Most of the increase is from Camera a.")));
    // 10% more, or no change: not a cause.
    for recent in [44 * GIB, 40 * GIB] {
        let flat = forecast(&facts(vec![grown("a", 40 * GIB, recent)], disk()), &utc);
        assert!(!flat
            .causes
            .iter()
            .any(|text| text.starts_with("Recordings grew")));
    }
    // A camera that keeps only footage with events is not compared.
    let mut trimmed = grown("a", 40 * GIB, 55 * GIB);
    trimmed.event_trimmed = true;
    let trimmed = forecast(&facts(vec![trimmed], disk()), &utc);
    assert!(!trimmed
        .causes
        .iter()
        .any(|text| text.starts_with("Recordings grew")));
}

#[test]
fn a_new_camera_is_a_cause_only_while_the_others_go_further_back() {
    let disk = || vec![drive(1000, 700, 300)];
    let new = forecast(
        &facts(
            vec![camera("a", 10 * GIB, 20.0), camera("b", 10 * GIB, 3.0)],
            disk(),
        ),
        &utc,
    );
    assert!(
        new.causes.contains(
            &"Camera b started recording on 22 Dec 2026 and adds about 10 GB/day.".to_owned()
        ),
        "{:?}",
        new.causes
    );
    // Everything starts 3 days back (cleanup keeps 3 days): nobody is new.
    let all_recent = forecast(
        &facts(
            vec![camera("a", 10 * GIB, 3.0), camera("b", 10 * GIB, 3.0)],
            disk(),
        ),
        &utc,
    );
    assert!(!all_recent
        .causes
        .iter()
        .any(|text| text.contains("started recording")));
}

#[test]
fn other_files_and_kept_bookmarks_are_causes_only_when_significant() {
    let base = || camera("a", 10 * GIB, 20.0);
    // 200 GB of other files of 900 GB usable.
    let others = forecast(&facts(vec![base()], vec![drive(1000, 600, 200)]), &utc);
    assert!(others.causes.contains(
        &"Other files use about 200 GB on the recording drive; recordings cannot use that space."
            .to_owned()
    ));
    // 5 GB of other files: not a cause.
    let few = forecast(&facts(vec![base()], vec![drive(1000, 795, 200)]), &utc);
    assert!(!few
        .causes
        .iter()
        .any(|text| text.starts_with("Other files")));

    let mut kept = base();
    kept.kept_bytes = 50 * GIB;
    let kept = forecast(&facts(vec![kept], vec![drive(1000, 800, 200)]), &utc);
    assert!(kept.causes.contains(
        &"Kept bookmarks hold about 50 GB of recordings that cleanup never deletes.".to_owned()
    ));
    let mut little = base();
    little.kept_bytes = GIB / 2;
    let little = forecast(&facts(vec![little], vec![drive(1000, 800, 200)]), &utc);
    assert!(little.causes.is_empty(), "{:?}", little.causes);
}

#[test]
fn causes_are_shown_only_when_retention_is_short_or_shrinking() {
    let mut kept = camera("a", 10 * GIB, 20.0);
    kept.kept_bytes = 50 * GIB;
    let forecast = forecast(&facts(vec![kept], vec![drive(1000, 800, 200)]), &utc);
    let shown = |targets: &Targets| snapshot_json(Some(&forecast), targets)["causes"].clone();
    assert_eq!(shown(&Targets::default()), json!([]));
    let short = Targets {
        days: Some(365),
        ..Targets::default()
    };
    assert_eq!(shown(&short).as_array().unwrap().len(), 1);
}

#[test]
fn the_oldest_date_is_in_the_recorders_time_zone() {
    // 2026-12-02 20:00 UTC is already 3 Dec in Tokyo.
    let ms = now() - 22 * DAY_MS - 16 * 3_600_000;
    assert_eq!(date_text(ms, &utc), "2 Dec 2026");
    assert_eq!(date_text(ms, &|_| 9 * 3600), "3 Dec 2026");
    {
        let _zone = crate::local_time::testing::change_blocking();
        crate::local_time::set_zone(Some("Asia/Tokyo")).unwrap();
        assert_eq!(date_text(ms, &recorder_offset_secs), "3 Dec 2026");
        crate::local_time::set_zone(Some("America/New_York")).unwrap();
        assert_eq!(date_text(ms, &recorder_offset_secs), "2 Dec 2026");
    }
    // Local days start at local midnight: Tokyo's 25 Dec began at 15:00 UTC
    // on the 24th.
    let tokyo = DayGrid::new(now(), 2, &|_| 9 * 3600);
    assert_eq!(tokyo.starts[0], now() - 21 * 3_600_000);
    assert_eq!(tokyo.starts[1], tokyo.starts[0] - DAY_MS);
}

#[test]
fn no_recordings_or_too_little_history_is_not_enough_data() {
    let empty = forecast(&facts(Vec::new(), vec![drive(1000, 900, 0)]), &utc);
    assert_eq!(empty.overall.state, State::NoData);
    assert_eq!(empty.overall.projected_days, None);
    assert_eq!(summary(&empty), "No recordings yet.");
    let targets = Targets {
        days: Some(30),
        ..Targets::default()
    };
    assert!(warnings(&empty, &targets).is_empty());

    let mut young = camera("a", 0, 0.05);
    young.days = vec![GIB];
    let young = forecast(&facts(vec![young], vec![drive(1000, 900, 1)]), &utc);
    assert_eq!(young.overall.state, State::NoData);
    assert!(summary(&young).ends_with("not enough data yet for a forecast"));
    assert!(warnings(&young, &targets).is_empty());

    // A recording dated next week: the clock is wrong, nothing is made up.
    let mut future = camera("a", 10 * GIB, 5.0);
    future.oldest_ms = Some(now() + 7 * DAY_MS);
    let future = forecast(&facts(vec![future], vec![drive(1000, 900, 50)]), &utc);
    assert_eq!(future.overall.days_kept, None);
    assert_eq!(future.overall.state, State::NoData);
    assert!(future.notes[0].contains("clock"));

    // No drive could be measured: no projection, still the days kept.
    let unmeasured = forecast(
        &Facts {
            groups: Vec::new(),
            ..facts(vec![camera("a", 10 * GIB, 5.0)], Vec::new())
        },
        &utc,
    );
    assert!(near(unmeasured.overall.days_kept, 5.0));
    assert_eq!(unmeasured.overall.projected_days, None);
}

#[test]
fn an_archive_on_its_own_drive_adds_its_days_after_after_days() {
    let mut with_archive = facts(
        vec![camera("a", 10 * GIB, 10.0)],
        vec![drive(1000, 900, 100)],
    );
    with_archive.archive = Some(ArchiveFacts {
        after_days: 7,
        capacity: 300 * GIB,
        bytes: 0,
        shared_drive: false,
    });
    let forecast_archive = forecast(&with_archive, &utc);
    // 7 days on the recording drive, then 300 GB / 10 GB a day.
    assert!(near(forecast_archive.overall.projected_days, 37.0));
    assert!(near(forecast_archive.overall.fills_in_days, 30.0));
    // On a recording drive: no extra room.
    with_archive.archive = Some(ArchiveFacts {
        shared_drive: true,
        ..with_archive.archive.clone().unwrap()
    });
    assert!(near(
        forecast(&with_archive, &utc).overall.projected_days,
        90.0
    ));
}

#[test]
fn the_alert_gate_raises_once_and_waits_a_day_restarts_included() {
    let dir = std::env::temp_dir().join(format!("nw-gate-{}", uuid::Uuid::new_v4().simple()));
    std::fs::create_dir_all(&dir).unwrap();
    let file = Some(dir.join(FILE_NAME));
    let mut gate = AlertGate::load(file.clone());
    let warn = || combined(&[(Scope::Overall, "short".to_owned())]);
    let t0 = now();
    assert_eq!(
        gate.change(warn(), t0),
        Some(GateChange::Start((None, "short".into())))
    );
    gate.started(7, t0);
    assert_eq!(gate.change(warn(), t0 + 300_000), None, "still open");
    // The recorder restarts: not raised again.
    let mut restarted = AlertGate::load(file);
    assert_eq!(restarted.change(warn(), t0 + 600_000), None);
    assert_eq!(gate.change(None, t0 + 600_000), Some(GateChange::End(7)));
    assert_eq!(gate.change(None, t0 + 700_000), None);
    // Short again an hour later: not raised again within a day.
    assert_eq!(gate.change(warn(), t0 + 3_600_000), None);
    assert!(gate.change(warn(), t0 + DAY_MS + 1).is_some());
    assert!(restarted.change(warn(), t0 + DAY_MS + 1).is_some());
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn many_missed_targets_make_one_event_that_names_no_camera() {
    let camera = |n: usize| {
        (
            Scope::Camera(format!("cam-{n}")),
            format!("Gate {n}: short"),
        )
    };
    assert_eq!(combined(&[]), None);
    assert_eq!(
        combined(&[camera(1)]),
        Some((Some("cam-1".into()), "Gate 1: short".into()))
    );
    let all: Vec<(Scope, String)> = (0..256).map(camera).collect();
    let (about, text) = combined(&all).unwrap();
    assert_eq!(about, None);
    assert!(
        text.starts_with("256 cameras") && !text.contains("Gate"),
        "{text}"
    );
    let mut overall = vec![(Scope::Overall, "Too few days.".to_owned())];
    overall.extend(all);
    let (about, text) = combined(&overall).unwrap();
    assert_eq!(about, None);
    assert_eq!(
        text,
        "Too few days. 256 cameras are also below their own target."
    );
}

/// A drive that does not answer is waited for once and asked once; the
/// storage guard, which would stop recording to it, is never involved.
#[test]
fn a_silent_drive_holds_up_neither_the_forecast_nor_recording() {
    let asking = Arc::new(Mutex::new(HashSet::new()));
    let root = Path::new("/silent");
    let (release, wait) = std::sync::mpsc::channel::<()>();
    let limit = Duration::from_millis(50);
    let first = bounded_space(&asking, root, limit, move |_| {
        let _ = wait.recv();
        None
    });
    assert!(first.is_none());
    let again = bounded_space(&asking, root, limit, |_| panic!("asked twice"));
    assert!(again.is_none());
    // Another drive is measured meanwhile.
    let other = bounded_space(&asking, Path::new("/ok"), Duration::from_secs(5), |_| {
        Some(((10, 5), None))
    });
    assert_eq!(other, Some(((10, 5), None)));
    release.send(()).unwrap();
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while !asking.lock().unwrap().is_empty() && std::time::Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(
        asking.lock().unwrap().is_empty(),
        "asked again once it answers"
    );
}

#[test]
fn warning_events_go_through_the_event_hub_as_recording_warnings() {
    let db = Arc::new(Mutex::new(crate::db::connection::open_in_memory().unwrap()));
    let hub = crate::events::EventHub::new(Arc::clone(&db));
    let mut gate = AlertGate::default();
    let warn = vec![(Scope::Camera("cam-1".into()), "Gate: short".to_owned())];
    deliver(&mut gate, &hub, &warn, now());
    hub.flush();
    let (kind, camera, detail, end): (String, Option<String>, Option<String>, Option<i64>) = db
        .lock()
        .unwrap()
        .query_row(
            "SELECT event_type, camera_id, detail, end_ts FROM events",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .unwrap();
    assert_eq!(kind, "recording_warning");
    assert_eq!(camera.as_deref(), Some("cam-1"));
    assert_eq!(detail.as_deref(), Some("Gate: short"));
    assert_eq!(end, None, "open while short");
    deliver(&mut gate, &hub, &[], now() + 60_000);
    hub.flush();
    let ended: Option<i64> = db
        .lock()
        .unwrap()
        .query_row("SELECT end_ts FROM events", [], |row| row.get(0))
        .unwrap();
    assert!(ended.is_some(), "ends once the target is met");
}

fn insert(
    conn: &rusqlite::Connection,
    camera: &str,
    start: i64,
    path: &str,
    size: u64,
    tier: &str,
) {
    conn.execute(
        "INSERT INTO segments(camera_id,start_ts,end_ts,path,size_bytes,tier) VALUES(?1,?2,?3,?4,?5,?6)",
        rusqlite::params![camera, start, start + 60_000, path, size as i64, tier],
    )
    .unwrap();
}

#[test]
fn measuring_reads_the_index_without_changing_it() {
    let db = Arc::new(Mutex::new(crate::db::connection::open_in_memory().unwrap()));
    let t = now();
    {
        let conn = db.lock().unwrap();
        // Camera a: 12 GB a day for 3 days on /rec; 5 GB archived.
        for day in 0..3 {
            for hour in 0..12 {
                let start = t - (day + 1) * DAY_MS + hour * 3_600_000;
                insert(
                    &conn,
                    "a",
                    start,
                    &format!("/rec/a/{day}-{hour}.mkv"),
                    GIB,
                    "local",
                );
            }
        }
        insert(
            &conn,
            "a",
            t - 10 * DAY_MS,
            "/nas/a/old.mkv",
            5 * GIB,
            "archive",
        );
        // Camera b, on its own drive.
        insert(&conn, "b", t - DAY_MS, "/own/b/1.mkv", 2 * GIB, "local");
        // Kept for a bookmark long after the rest of its day was deleted.
        insert(&conn, "b", t - 90 * DAY_MS, "/own/b/0.mkv", GIB, "local");
        conn.execute(
            "INSERT INTO events(ts,end_ts,camera_id,event_type,kept) VALUES(?1,?1,'b','bookmark',1)",
            [t - 90 * DAY_MS + 5_000],
        )
        .unwrap();
        // A kept bookmark over two of a's segments.
        conn.execute(
            "INSERT INTO events(ts,end_ts,camera_id,event_type,kept) VALUES(?1,?2,'a','bookmark',1)",
            rusqlite::params![t - DAY_MS, t - DAY_MS + 3_600_000],
        )
        .unwrap();
    }
    let before: i64 = db
        .lock()
        .unwrap()
        .query_row("SELECT COUNT(*) FROM segments", [], |row| row.get(0))
        .unwrap();
    let inputs = Inputs {
        now_ms: t,
        threshold_percent: 90,
        cameras: vec![
            CameraInput {
                id: "a".into(),
                name: "Gate".into(),
                quota_bytes: None,
                roots: vec![PathBuf::from("/rec")],
                event_trimmed: false,
            },
            CameraInput {
                id: "b".into(),
                name: "Yard".into(),
                quota_bytes: Some(100 * GIB),
                roots: vec![PathBuf::from("/own")],
                event_trimmed: false,
            },
        ],
        locations: ["/rec", "/own", "/spare", "/nas"]
            .into_iter()
            .zip([
                Kind::Recording,
                Kind::Recording,
                Kind::Failover,
                Kind::Archive,
            ])
            .map(|(root, kind)| Location {
                root: root.into(),
                kind,
                cached: None,
            })
            .collect(),
        stuck: Default::default(),
        archive: Some((PathBuf::from("/nas"), 7, Some(200 * GIB))),
        db: Arc::clone(&db),
        asking: Arc::default(),
    };
    // /rec and /spare share a drive; /own and /nas have their own.
    let space = |root: &Path| -> Option<((u64, u64), Option<String>)> {
        let (id, total, available) = match root.to_str()? {
            "/rec" | "/spare" => ("d1", 1000, 900),
            "/own" => ("d2", 500, 490),
            "/nas" => ("d3", 2000, 1990),
            _ => return None,
        };
        Some(((total * GIB, available * GIB), Some(id.to_owned())))
    };
    let facts = measure_with(&inputs, &space, &utc);
    assert_eq!(facts.drives.len(), 3);
    assert_eq!(facts.drives[0].paths, vec!["/rec", "/spare"]);
    assert_eq!(facts.drives[0].recorded, 36 * GIB);
    assert_eq!(
        facts.groups,
        vec![vec![0], vec![1]],
        "the failover drive is no group of its own"
    );
    let a = &facts.cameras[0];
    assert_eq!(a.local_bytes, 36 * GIB);
    assert_eq!(a.archive_bytes, 5 * GIB);
    assert_eq!(a.oldest_ms, Some(t - 10 * DAY_MS));
    assert_eq!(a.days[1], 12 * GIB);
    assert_eq!(a.days[0], 0);
    assert_eq!(
        a.kept_bytes,
        2 * GIB,
        "the bookmark covers two hourly segments"
    );
    assert_eq!(a.group, Some(0));
    assert_eq!(facts.cameras[1].group, Some(1));
    assert_eq!(
        facts.cameras[1].oldest_ms,
        Some(t - DAY_MS),
        "footage kept for a bookmark is not how far back it goes"
    );
    assert_eq!(facts.cameras[1].kept_bytes, GIB);
    let archive = facts.archive.clone().unwrap();
    assert_eq!(
        archive.capacity,
        200 * GIB,
        "its size limit, under its drive's room"
    );
    assert!(!archive.shared_drive);
    let forecast = forecast(&facts, &utc);
    assert_eq!(
        forecast.cameras[0].oldest_text.as_deref(),
        Some("15 Dec 2026")
    );
    let after: i64 = db
        .lock()
        .unwrap()
        .query_row("SELECT COUNT(*) FROM segments", [], |row| row.get(0))
        .unwrap();
    assert_eq!(before, after);
}

#[tokio::test]
async fn a_refresh_already_running_is_not_started_twice() {
    let cache = Arc::new(ForecastCache::default());
    cache.busy.store(true, Ordering::SeqCst);
    let inputs = Inputs {
        now_ms: now(),
        threshold_percent: 90,
        cameras: Vec::new(),
        locations: Vec::new(),
        stuck: Default::default(),
        archive: None,
        db: Arc::new(Mutex::new(crate::db::connection::open_in_memory().unwrap())),
        asking: Arc::default(),
    };
    assert!(compute(inputs, &cache).await.is_none());
    cache.busy.store(false, Ordering::SeqCst);
    let inputs = Inputs {
        now_ms: now(),
        threshold_percent: 90,
        cameras: Vec::new(),
        locations: Vec::new(),
        stuck: Default::default(),
        archive: None,
        db: Arc::new(Mutex::new(crate::db::connection::open_in_memory().unwrap())),
        asking: Arc::default(),
    };
    let done = compute(inputs, &cache).await.unwrap();
    assert_eq!(done.overall.state, State::NoData);
    assert!(!cache.busy.load(Ordering::SeqCst), "cleared when done");
}

#[test]
fn the_snapshot_says_not_available_before_the_first_measurement() {
    let value = snapshot_json(None, &Targets::default());
    assert_eq!(value["available"], false);
    assert_eq!(value["computed_at"], Value::Null);
    let forecast = forecast(
        &facts(
            vec![camera("a", 10 * GIB, 20.0)],
            vec![drive(1000, 800, 200)],
        ),
        &utc,
    );
    let value = snapshot_json(Some(&forecast), &Targets::default());
    assert_eq!(value["available"], true);
    assert_eq!(value["overall"]["state"], "filling");
    assert_eq!(value["overall"]["projected_days"], 90.0);
    assert_eq!(value["cameras"][0]["name"], "Camera a");
    assert_eq!(value["cameras"][0]["share_percent"], 100.0);
    assert_eq!(value["cameras"][0]["warning"], Value::Null);
    assert_eq!(value["warnings"], json!([]));
}
