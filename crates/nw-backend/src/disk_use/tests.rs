use super::clear;
use super::measure::{is_rotated_log, measure, Source};
use super::*;
use rusqlite::params;
use std::path::Path;
use std::time::{Duration, SystemTime};

const DAY: i64 = 24 * 60 * 60 * 1000;

/// A recorder's folders and databases of its own, removed at the end.
struct Recorder {
    dir: PathBuf,
    source: Source,
    now: i64,
}

impl Drop for Recorder {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn write(path: &Path, bytes: usize, written_ms: i64) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, vec![0; bytes]).unwrap();
    let file = std::fs::File::options().write(true).open(path).unwrap();
    file.set_modified(SystemTime::UNIX_EPOCH + Duration::from_millis(written_ms as u64))
        .unwrap();
}

impl Recorder {
    fn new() -> Self {
        let dir = std::env::temp_dir().join(format!("nw-disk-use-{}", uuid::Uuid::new_v4()));
        let places = Places {
            data: dir.join("data"),
            state: dir.join("state"),
            config: Some(dir.join("config/neurowatch")),
        };
        for folder in [&places.data, &places.state, places.config.as_ref().unwrap()] {
            std::fs::create_dir_all(folder).unwrap();
        }
        let db = rusqlite::Connection::open(places.data.join("neurowatch.db")).unwrap();
        db.execute_batch("PRAGMA journal_mode=WAL;").unwrap();
        crate::db::schema::apply_migrations(&db).unwrap();
        let db = Arc::new(Mutex::new(db));
        let history = crate::plugin_host::history::History::new(Arc::clone(&db)).unwrap();
        Self {
            source: Source {
                places,
                db,
                history: Some(Arc::new(history)),
                recorded: Some(5_000_000_000),
                recording_roots: vec![dir.join("data/recordings")],
            },
            dir,
            now: crate::events::now_ms(),
        }
    }

    fn data(&self, name: &str) -> PathBuf {
        self.source.places.data.join(name)
    }

    /// An event `days` ago with a picture of 1000 bytes.
    fn event(&self, id: i64, days: i64, open: bool, kept: bool) -> PathBuf {
        let ts = self.now - days * DAY;
        let name = crate::events::picture_name(id, ts);
        let path = self.data("events").join(&name);
        write(&path, 1000, ts);
        self.source
            .db
            .lock()
            .unwrap()
            .execute(
                "INSERT INTO events (id, ts, end_ts, last_ts, camera_id, event_type, source, thumbnail, kept) \
                 VALUES (?1, ?2, ?3, ?2, 'cam', 'motion', 'plugin', ?4, ?5)",
                params![id, ts, (!open).then_some(ts + 1000), name, kept],
            )
            .unwrap();
        path
    }

    fn drawings(&self, camera: &str, days: i64, count: usize) {
        let history = self.source.history.as_ref().unwrap();
        for index in 0..count {
            let drawing = crate::plugin_host::history::DrawingRecord {
                id: 0,
                camera_id: camera.into(),
                plugin: "motion".into(),
                layer: "l".into(),
                frame: None,
                time_us: (self.now - days * DAY) * 1000 + index as i64,
                ttl_ms: 100,
                on_wall: true,
                items: Vec::new(),
            };
            // A full queue: the writer needs a moment.
            while !history.offer(drawing.clone()) {
                std::thread::sleep(Duration::from_millis(1));
            }
        }
        while !history.flush() {
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    fn event_ids(&self) -> Vec<i64> {
        self.source
            .db
            .lock()
            .unwrap()
            .prepare("SELECT id FROM events ORDER BY id")
            .unwrap()
            .query_map([], |row| row.get(0))
            .unwrap()
            .map(Result::unwrap)
            .collect()
    }

    /// Clear as the page does, waiting for the end.
    fn clear(&self, items: &[Item], months: u32) -> Job {
        let disk = Arc::new(DiskUse::default());
        disk.start(self.source.clone(), items, months).unwrap();
        for _ in 0..600 {
            let job = disk.job().unwrap();
            if !job.running {
                assert_eq!(job.error, None);
                return job;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        panic!("the removal did not end");
    }
}

#[test]
fn everything_leaves_kept_open_and_the_last_days_events_with_their_pictures() {
    let recorder = Recorder::new();
    let old = recorder.event(1, 400, false, false);
    let kept = recorder.event(2, 400, false, true);
    let open = recorder.event(3, 400, true, false);
    let recent = recorder.event(4, 0, false, false);
    let yesterday = recorder.event(5, 2, false, false);
    let job = recorder.clear(&[Item::Events], 0);
    assert_eq!(recorder.event_ids(), [2, 3, 4]);
    assert!(!old.exists() && !yesterday.exists());
    assert!(kept.exists() && open.exists() && recent.exists());
    assert_eq!((job.done, job.freed, job.failed), (4, 2000, 0));
}

#[test]
fn an_age_removes_only_what_is_older() {
    let recorder = Recorder::new();
    for (id, days) in [(1, 500), (2, 200), (3, 40), (4, 10)] {
        recorder.event(id, days, false, false);
    }
    recorder.clear(&[Item::Events], 14);
    assert_eq!(recorder.event_ids(), [1, 2, 3, 4][1..]);
    recorder.clear(&[Item::Events], 1);
    assert_eq!(recorder.event_ids(), [4]);
}

#[test]
fn pictures_alone_leave_their_events() {
    let recorder = Recorder::new();
    let old = recorder.event(1, 100, false, false);
    let kept = recorder.event(2, 100, false, true);
    let job = recorder.clear(&[Item::Pictures], 1);
    assert_eq!(recorder.event_ids(), [1, 2]);
    assert!(!old.exists() && kept.exists());
    assert_eq!(job.done, 1);
}

/// More than one step, and events that begin at the same moment.
#[test]
fn many_events_go_in_steps_and_none_is_missed() {
    let recorder = Recorder::new();
    {
        let mut conn = recorder.source.db.lock().unwrap();
        let ts = recorder.now - 90 * DAY;
        let change = conn.transaction().unwrap();
        for id in 1..=1000i64 {
            change
                .execute(
                    "INSERT INTO events (id, ts, end_ts, event_type, source, kept) \
                     VALUES (?1, ?2, ?2, 'motion', 'plugin', ?3)",
                    params![id, ts + id / 700, id % 100 == 0],
                )
                .unwrap();
        }
        change.commit().unwrap();
    }
    let job = recorder.clear(&[Item::Events], 1);
    let left: Vec<i64> = (1..=10).map(|n| n * 100).collect();
    assert_eq!(recorder.event_ids(), left);
    assert_eq!(job.done, 990);
}

#[test]
fn a_picture_path_outside_the_pictures_folder_is_never_deleted() {
    let recorder = Recorder::new();
    recorder.event(1, 100, false, false);
    let outside = recorder.data("mine.jpg");
    write(&outside, 10, 0);
    recorder
        .source
        .db
        .lock()
        .unwrap()
        .execute("UPDATE events SET thumbnail = '../mine.jpg'", [])
        .unwrap();
    recorder.clear(&[Item::Events], 1);
    assert!(recorder.event_ids().is_empty());
    assert!(outside.exists());
}

#[test]
fn only_neurowatchs_own_exports_and_rotated_logs_go() {
    let recorder = Recorder::new();
    let old = recorder.now - 100 * DAY;
    let exports = recorder.data("exports");
    let logs = recorder.source.places.state.join("logs");
    let gone = [
        exports.join("Door.mp4"),
        exports.join("Door.manifest.json"),
        exports.join("Door.manifest.sig"),
        exports.join("Door.analytics.jsonl"),
        exports.join("Evidence_2026-01-01.zip"),
        exports.join("Evidence_2026-01-02/clips/Door.mp4"),
        logs.join("service.log.1"),
        recorder.data("neurowatch.log.2"),
    ];
    let stay = [
        exports.join("holiday.pdf"),
        exports.join("photos.zip"),
        exports.join("mine/clip.mp4"),
        logs.join("service.log"),
        logs.join("notes.1"),
        recorder.data("neurowatch.log"),
        recorder.data("recordings/cam/2026-01-01/1.mkv"),
        recorder
            .source
            .places
            .state
            .join("plugins/detect/model.onnx"),
    ];
    for path in gone.iter().chain(&stay) {
        write(path, 100, old);
    }
    // A pack's folders are as old as its clips.
    #[cfg(unix)]
    for folder in ["Evidence_2026-01-02/clips", "Evidence_2026-01-02"] {
        std::fs::File::open(exports.join(folder))
            .unwrap()
            .set_modified(SystemTime::UNIX_EPOCH + Duration::from_millis(old as u64))
            .unwrap();
    }
    let fresh = exports.join("Yard.mp4");
    write(&fresh, 100, recorder.now);
    let job = recorder.clear(&Item::CLEARABLE, 0);
    for path in &gone {
        // Its folders' age cannot be set in a test there.
        if cfg!(windows) && path.ends_with("clips/Door.mp4") {
            continue;
        }
        assert!(!path.exists(), "{} stayed", path.display());
    }
    for path in stay.iter().chain([&fresh]) {
        assert!(path.exists(), "{} went", path.display());
    }
    assert_eq!(job.failed, 0);
}

#[test]
fn drawings_go_by_age_and_their_file_shrinks() {
    let recorder = Recorder::new();
    let history = recorder.source.history.clone().unwrap();
    recorder.drawings("a", 100, 1500);
    recorder.drawings("b", 100, 20);
    recorder.drawings("b", 0, 5);
    let (older, _) = history
        .older_than(&[cutoff_ms(recorder.now, 0), cutoff_ms(recorder.now, 1), 0])
        .unwrap();
    assert_eq!(
        older.iter().map(|(_, n)| *n).collect::<Vec<_>>(),
        [1520, 1520, 0]
    );
    let job = recorder.clear(&[Item::Drawings], 1);
    assert_eq!(job.done, 1520);
    let left = history.list("b", 0, i64::MAX, None, 100).unwrap();
    assert_eq!(left.len(), 5);
    assert!(history
        .list("a", 0, i64::MAX, None, 100)
        .unwrap()
        .is_empty());
}

#[test]
fn a_mostly_empty_drawings_file_is_given_back() {
    let recorder = Recorder::new();
    let file = recorder.data("overlays.db");
    {
        let conn = rusqlite::Connection::open(&file).unwrap();
        conn.execute_batch(
            "CREATE TABLE filler (x BLOB); INSERT INTO filler VALUES (zeroblob(8000000)); \
             DROP TABLE filler;",
        )
        .unwrap();
    }
    let before = std::fs::metadata(&file).unwrap().len();
    let offered = measure(&recorder.source)
        .usage(Item::Drawings)
        .unwrap()
        .older[1];
    assert!(
        offered.bytes > 8_000_000 && offered.count == 0,
        "{offered:?}"
    );
    let job = recorder.clear(&[Item::Drawings], 1);
    let after = std::fs::metadata(&file).unwrap().len();
    assert!(before > 8_000_000 && after < 200_000, "{before} -> {after}");
    assert_eq!(job.freed, before - after);
    recorder.drawings("a", 0, 1);
}

#[test]
fn it_is_measured_largest_first_and_recordings_are_not_walked() {
    let recorder = Recorder::new();
    recorder.event(1, 100, false, false);
    recorder.event(2, 100, false, true);
    recorder.event(3, 0, false, false);
    write(
        &recorder.data("exports/Door.mp4"),
        3_000_000,
        recorder.now - 40 * DAY,
    );
    write(
        &recorder.data("recordings/cam/1.mkv"),
        9_000_000,
        recorder.now,
    );
    write(
        &recorder.source.places.state.join("plugins/detect/m.onnx"),
        2_000_000,
        0,
    );
    write(
        &recorder.source.places.state.join("logs/service.log"),
        500,
        recorder.now,
    );
    write(
        &recorder.source.places.state.join("logs/service.log.1"),
        700,
        recorder.now - 40 * DAY,
    );
    let measured = measure(&recorder.source);
    let total = |item| measured.usage(item).unwrap().total.unwrap();
    assert_eq!(measured.items[0].0, Item::Recordings);
    assert_eq!(total(Item::Recordings).bytes, 5_000_000_000);
    let sizes: Vec<u64> = measured
        .items
        .iter()
        .map(|(_, usage)| usage.total.unwrap().bytes)
        .collect();
    assert!(sizes.is_sorted_by(|a, b| a >= b), "{sizes:?}");
    assert_eq!(
        total(Item::Exports),
        Amount {
            bytes: 3_000_000,
            count: 1
        }
    );
    assert_eq!(total(Item::Plugins).bytes, 2_000_000);
    assert_eq!(
        total(Item::Pictures),
        Amount {
            bytes: 3000,
            count: 3
        }
    );
    assert_eq!(total(Item::Logs).bytes, 1200);
    assert_eq!(total(Item::Events).count, 3);
    assert!(
        total(Item::Other).bytes < 9_000_000,
        "recordings were walked"
    );
    // What an age would free, and "everything".
    let logs = &measured.usage(Item::Logs).unwrap().older;
    assert_eq!(
        logs[..2],
        [Amount {
            bytes: 700,
            count: 1
        }; 2]
    );
    assert_eq!(logs.len(), 2);
    // The kept event is not offered.
    let events = &measured.usage(Item::Events).unwrap().older;
    assert_eq!(events[0].count, 1);
    assert!(measured.usage(Item::Audit).unwrap().older.is_empty());
}

#[test]
fn one_removal_at_a_time_and_it_can_be_stopped() {
    let recorder = Recorder::new();
    {
        let conn = recorder.source.db.lock().unwrap();
        conn.execute_batch(
            "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 20000) \
             INSERT INTO events (ts, end_ts, event_type, source, kept) \
             SELECT i, i, 'motion', 'plugin', 0 FROM n;",
        )
        .unwrap();
    }
    let disk = Arc::new(DiskUse::default());
    disk.start(recorder.source.clone(), &[Item::Events], 1)
        .unwrap();
    assert!(disk
        .start(recorder.source.clone(), &[Item::Logs], 1)
        .is_err());
    disk.cancel();
    for _ in 0..200 {
        if !disk.job().unwrap().running {
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    let job = disk.job().unwrap();
    assert!(
        !job.running && job.cancelled && job.done < 20_000,
        "{job:?}"
    );
    // The next one starts afresh.
    disk.start(recorder.source.clone(), &[Item::Logs], 1)
        .unwrap();
}

/// The recorder writes its index while a large removal runs: no write waits
/// long for it.
#[test]
fn the_recording_index_stays_free_during_a_large_removal() {
    let recorder = Recorder::new();
    recorder
        .source
        .db
        .lock()
        .unwrap()
        .execute_batch(
            "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 60000) \
             INSERT INTO events (ts, end_ts, event_type, source, kept, detail) \
             SELECT i, i, 'motion', 'plugin', 0, 'a detail of some length' FROM n;",
        )
        .unwrap();
    let disk = Arc::new(DiskUse::default());
    disk.start(recorder.source.clone(), &[Item::Events], 1)
        .unwrap();
    let mut longest = Duration::ZERO;
    let mut writes = 0;
    while disk.job().unwrap().running && writes < 400 {
        let asked = std::time::Instant::now();
        recorder
            .source
            .db
            .lock()
            .unwrap()
            .execute(
                "INSERT INTO events (ts, event_type, source) VALUES (?1, 'motion', 'plugin')",
                [recorder.now],
            )
            .unwrap();
        longest = longest.max(asked.elapsed());
        writes += 1;
        std::thread::sleep(Duration::from_millis(3));
    }
    disk.cancel();
    assert!(writes > 50, "only {writes} writes beside it");
    assert!(
        longest < Duration::from_millis(500),
        "a write waited {longest:?}"
    );
}

#[test]
fn a_thread_that_dies_does_not_block_the_next_removal() {
    let disk = Arc::new(DiskUse::default());
    *held(&disk.job) = Some(Job {
        running: true,
        cancelled: false,
        items: vec![Item::Logs],
        months: 1,
        done: 0,
        expected: 0,
        freed: 0,
        failed: 0,
        error: None,
        finished_ms: None,
    });
    drop(Clearing(Arc::clone(&disk)));
    let job = disk.job().unwrap();
    assert!(!job.running && job.error.is_some());
}

#[test]
fn a_measurement_serves_until_it_is_old() {
    let disk = DiskUse::default();
    assert!(disk.wants_measuring(0, false));
    *held(&disk.latest) = Some(Arc::new(Measured {
        at_ms: 1_000_000,
        items: Vec::new(),
    }));
    assert!(!disk.wants_measuring(1_000_000 + STALE_MS - 1, false));
    assert!(disk.wants_measuring(1_000_000 + STALE_MS, false));
    assert!(!disk.wants_measuring(1_000_000 + 5_000, true));
    assert!(disk.wants_measuring(1_000_000 + 11_000, true));
}

#[test]
fn an_age_is_whole_calendar_months() {
    let at = |text: &str| {
        time::OffsetDateTime::parse(text, &time::format_description::well_known::Rfc3339)
            .unwrap()
            .unix_timestamp()
            * 1000
    };
    let noon = at("2026-03-31T12:00:00Z");
    assert_eq!(cutoff_ms(noon, 0), noon - KEEP_LAST_MS);
    let days = |months| (noon - cutoff_ms(noon, months)) / DAY;
    // Within a day for the machine's own time zone and its clock changes.
    assert!((30..=32).contains(&days(1)), "{}", days(1));
    assert!((364..=366).contains(&days(12)));
    let mut last = cutoff_ms(noon, 0);
    for months in 1..=MAX_MONTHS {
        let cutoff = cutoff_ms(noon, months);
        assert!(cutoff < last, "{months}");
        last = cutoff;
    }
}

#[test]
fn a_log_in_use_is_no_rotated_one() {
    for name in ["service.log.1", "neurowatch.log.12"] {
        assert!(is_rotated_log(name), "{name}");
    }
    for name in [
        "service.log",
        "a.log.",
        "a.log.old",
        "1",
        "log.1",
        "x.txt.1",
    ] {
        assert!(!is_rotated_log(name), "{name}");
    }
}

#[test]
fn recordings_and_the_audit_log_are_nothing_to_clear() {
    for key in [
        "recordings",
        "index",
        "audit",
        "plugins",
        "other",
        "",
        "Events",
    ] {
        assert_eq!(Item::parse_clearable(key), None, "{key}");
    }
    assert_eq!(
        with_dependents(&[Item::Logs, Item::Events]),
        [Item::Events, Item::Pictures, Item::Logs]
    );
    // Even asked for directly, nothing happens.
    let recorder = Recorder::new();
    let recording = recorder.data("recordings/cam/1.mkv");
    write(&recording, 10, 0);
    let disk = DiskUse::default();
    clear::run(&disk, &recorder.source, &[Item::Recordings, Item::Other], 0);
    assert!(recording.exists());
}

#[test]
fn a_file_still_open_counts_with_what_it_holds_now() {
    let recorder = Recorder::new();
    let logs = recorder.source.places.state.join("logs");
    std::fs::create_dir_all(&logs).unwrap();
    let mut log = std::fs::File::create(logs.join("service.log")).unwrap();
    std::io::Write::write_all(&mut log, &[b'x'; 50_000]).unwrap();
    let measured = measure(&recorder.source);
    let total = |item| measured.usage(item).unwrap().total.unwrap().bytes;
    assert_eq!(total(Item::Logs), 50_000);
    // The recorder's database is always open.
    let in_database = total(Item::Index) + total(Item::Events) + total(Item::Audit);
    let database = std::fs::metadata(recorder.data("neurowatch.db"))
        .unwrap()
        .len();
    assert!(in_database >= database, "{in_database} of {database}");
    drop(log);
}

#[test]
fn a_picture_another_program_has_open_is_tried_again() {
    let recorder = Recorder::new();
    let busy = recorder.event(1, 40, false, false);
    let stuck = recorder.event(2, 40, false, false);
    // A program that shares neither reading nor deleting. Elsewhere an open
    // file can be deleted: a folder in its place cannot.
    let hold = |path: &Path| -> Option<std::fs::File> {
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt;
            let mut alone = std::fs::File::options();
            Some(alone.read(true).share_mode(0).open(path).unwrap())
        }
        #[cfg(not(windows))]
        {
            std::fs::remove_file(path).unwrap();
            std::fs::create_dir(path).unwrap();
            None
        }
    };
    let holding = hold(&busy);
    let stuck_holding = hold(&stuck);
    let job = std::thread::scope(|scope| {
        scope.spawn(|| {
            while !recorder.event_ids().is_empty() {
                std::thread::sleep(Duration::from_millis(5));
            }
            drop(holding);
            #[cfg(not(windows))]
            {
                std::fs::remove_dir(&busy).unwrap();
                std::fs::write(&busy, vec![0; 1000]).unwrap();
            }
        });
        recorder.clear(&[Item::Events], 1)
    });
    assert_eq!((job.done, job.freed, job.failed), (4, 1000, 1));
    assert!(!busy.exists() && stuck.exists());
    drop(stuck_holding);
}
