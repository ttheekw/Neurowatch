//! Event-retention bookkeeping. Legacy continuous footage is never eligible,
//! and event marks survive expiry of the event-history row that created them.
use rusqlite::{params, Connection};

#[derive(Default)]
pub struct EligibilityClock {
    intervals: std::collections::HashMap<String, (String, i64, i64)>,
}

impl EligibilityClock {
    /// Restart enrollment on config changes, detector loss, manual override,
    /// schedule changes, or backwards wall-clock changes. Keeping extra
    /// boundary footage is preferable to deleting uncertain coverage.
    pub fn observe(
        &mut self,
        camera: &str,
        fingerprint: &str,
        healthy_events: bool,
        now: i64,
    ) -> Option<i64> {
        if !healthy_events {
            self.intervals.remove(camera);
            return None;
        }
        let interval = self
            .intervals
            .entry(camera.to_owned())
            .or_insert_with(|| (fingerprint.to_owned(), now, now));
        if interval.0 != fingerprint || now < interval.2 {
            *interval = (fingerprint.to_owned(), now, now);
        }
        interval.2 = now;
        Some(interval.1)
    }

    pub fn retain_cameras(&mut self, cameras: &[nw_core::camera::CameraConfig]) {
        self.intervals
            .retain(|id, _| cameras.iter().any(|camera| &camera.id == id));
    }

    pub fn since(&self, camera: &str) -> Option<i64> {
        self.intervals.get(camera).map(|interval| interval.1)
    }
}

pub struct Candidate {
    pub id: i64,
    pub path: String,
}

/// The most files marked in one go: the index is free for everything else
/// between two of them.
const MARKS_AT_ONCE: usize = 200;
/// Left to whoever waits for the index between two of them, and after each
/// camera (the lock is not fair).
const BETWEEN_MARKS: std::time::Duration = std::time::Duration::from_millis(2);

/// [`refresh_flags`] without keeping the index from everything else. False
/// when it could not be done.
pub fn refresh(
    db: &std::sync::Arc<std::sync::Mutex<Connection>>,
    camera: &str,
    eligible_since: Option<i64>,
    pre_sec: u32,
    post_sec: u32,
    now_ms: i64,
) -> bool {
    let to_mark = db.lock().ok().and_then(|conn| {
        enroll(&conn, camera, eligible_since, now_ms).ok()?;
        meeting_events(&conn, camera, pre_sec, post_sec).ok()
    });
    let Some(to_mark) = to_mark else { return false };
    std::thread::sleep(BETWEEN_MARKS);
    for part in to_mark.chunks(MARKS_AT_ONCE) {
        let marked = db.lock().ok().and_then(|conn| mark(&conn, part).ok());
        if marked.is_none() {
            return false;
        }
        std::thread::sleep(BETWEEN_MARKS);
    }
    true
}

/// Mark only finished files captured inside the current healthy automatic
/// event-policy interval. `None` updates event marks without enrolling files.
#[cfg(test)]
pub fn refresh_flags(
    conn: &Connection,
    camera: &str,
    eligible_since: Option<i64>,
    pre_sec: u32,
    post_sec: u32,
    now_ms: i64,
) -> rusqlite::Result<()> {
    enroll(conn, camera, eligible_since, now_ms)?;
    mark(conn, &meeting_events(conn, camera, pre_sec, post_sec)?)
}

fn enroll(
    conn: &Connection,
    camera: &str,
    eligible_since: Option<i64>,
    now_ms: i64,
) -> rusqlite::Result<()> {
    if let Some(since) = eligible_since {
        conn.execute(
            "UPDATE segments SET event_retention_eligible=1
             WHERE camera_id=?1 AND local_deleted=0 AND start_ts>=?2
               AND end_ts IS NOT NULL AND end_ts<=?3 AND timing_exact>0 AND event_retention_eligible=0",
            params![camera, since, now_ms],
        )?;
    }
    Ok(())
}

/// The times events cover, padded, to ask whether footage meets any of them.
/// Comparing every file with every event took 6.6 s per camera with two
/// million files indexed, every pass, with the index locked.
struct Covered {
    /// What they cover together: apart and in order.
    spans: Vec<(i64, i64)>,
    /// Each event as it is, for a row that ends before it starts (a clock set
    /// back), and the events that do, for every row: compared one by one.
    events: Vec<(i64, i64)>,
    backwards: Vec<(i64, i64)>,
}

impl Covered {
    fn new(mut events: Vec<(i64, i64)>) -> Self {
        events.sort_unstable();
        let mut spans: Vec<(i64, i64)> = Vec::new();
        for &(from, to) in events.iter().filter(|(from, to)| from <= to) {
            match spans.last_mut() {
                Some(last) if from <= last.1 => last.1 = last.1.max(to),
                _ => spans.push((from, to)),
            }
        }
        let backwards = events
            .iter()
            .filter(|(from, to)| from > to)
            .copied()
            .collect();
        Self {
            spans,
            events,
            backwards,
        }
    }

    fn meets(&self, start: i64, end: i64) -> bool {
        let meets = |&(from, to): &(i64, i64)| from <= end && to >= start;
        if start > end {
            return self.events.iter().any(meets);
        }
        let before = self.spans.partition_point(|span| span.0 <= end);
        let last = before.checked_sub(1).and_then(|at| self.spans.get(at));
        last.is_some_and(meets) || self.backwards.iter().any(meets)
    }
}

/// The footage of `camera` not marked yet that meets an event, from `pre_sec`
/// before it starts to `post_sec` after it ends (an open event has not ended).
fn meeting_events(
    conn: &Connection,
    camera: &str,
    pre_sec: u32,
    post_sec: u32,
) -> rusqlite::Result<Vec<i64>> {
    let (pre_ms, post_ms) = (i64::from(pre_sec) * 1000, i64::from(post_sec) * 1000);
    let events = conn
        .prepare_cached(
            "SELECT ts,end_ts FROM events WHERE camera_id=?1
             AND event_type IN ('motion','intrusion','line_crossing','person','vehicle','animal','object','tamper','digital_input','camera_event','bookmark')",
        )?
        .query_map([camera], |r| {
            Ok((
                r.get::<_, i64>(0)?.saturating_sub(pre_ms),
                r.get::<_, Option<i64>>(1)?
                    .map_or(i64::MAX, |end| end.saturating_add(post_ms)),
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    if events.is_empty() {
        return Ok(Vec::new());
    }
    let covered = Covered::new(events);
    let found = conn
        .prepare_cached(
            "SELECT id,start_ts,end_ts FROM segments
             WHERE camera_id=?1 AND +has_event=0 AND end_ts IS NOT NULL",
        )?
        .query_map([camera], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
        .filter_map(|row: rusqlite::Result<(i64, i64, i64)>| match row {
            Ok((id, start, end)) => covered.meets(start, end).then_some(Ok(id)),
            Err(error) => Some(Err(error)),
        })
        .collect();
    found
}

fn mark(conn: &Connection, ids: &[i64]) -> rusqlite::Result<()> {
    if !ids.is_empty() {
        conn.prepare_cached(
            "UPDATE segments SET has_event=1 WHERE id IN (SELECT value FROM json_each(?1))",
        )?
        .execute([serde_json::Value::from(ids).to_string()])?;
    }
    Ok(())
}

/// Bounded oldest-first pass. Callers must recheck filesystem safety and the
/// row's eligibility before deleting; this query alone is not permission.
pub fn trim_candidates(
    conn: &Connection,
    camera: &str,
    cutoff_ms: i64,
) -> rusqlite::Result<Vec<Candidate>> {
    let mut stmt = conn.prepare(&format!(
        "SELECT id,path FROM segments WHERE camera_id=?1 AND local_deleted=0
         AND event_retention_eligible=1 AND has_event=0
         AND end_ts IS NOT NULL AND end_ts<?2 AND timing_exact>0 AND {}
         ORDER BY start_ts,id LIMIT 128",
        super::NOT_KEPT
    ))?;
    let rows = stmt
        .query_map(params![camera, cutoff_ms], |r| {
            Ok(Candidate {
                id: r.get(0)?,
                path: r.get(1)?,
            })
        })?
        .collect();
    rows
}

/// Delete at most one batch of settled, unmarked, enrolled recordings, only
/// inside this camera's configured tree. Never follows a final symlink, never
/// deletes a directory, and never touches a recently modified file.
pub fn prune_unmarked(
    db: &std::sync::Arc<std::sync::Mutex<Connection>>,
    camera: &str,
    storage_root: &std::path::Path,
    cutoff_ms: i64,
    active_after: std::time::SystemTime,
) -> anyhow::Result<usize> {
    let Ok(root) = storage_root.canonicalize() else {
        return Ok(0);
    };
    let Ok(camera_root) = root.join(camera).canonicalize() else {
        return Ok(0);
    };
    if camera_root == root || !camera_root.starts_with(&root) {
        return Ok(0);
    }
    let candidates = {
        let conn = db
            .lock()
            .map_err(|_| anyhow::anyhow!("Recording database unavailable"))?;
        trim_candidates(&conn, camera, cutoff_ms)?
    };
    let mut deleted = 0;
    // One file at a time: deleting many on a slow disk kept the index from
    // everything else.
    for candidate in candidates {
        let path = std::path::Path::new(&candidate.path);
        let Ok(meta) = path.symlink_metadata() else {
            continue;
        };
        if !meta.is_file()
            || meta.is_symlink()
            || meta
                .modified()
                .map_or(true, |modified| modified > active_after)
        {
            continue;
        }
        let Ok(canonical) = path.canonicalize() else {
            continue;
        };
        if !canonical.starts_with(&camera_root) {
            continue;
        }
        // A mark or a kept bookmark made since the list was read keeps its
        // footage: asked again, and deleted, under one lock.
        let conn = db
            .lock()
            .map_err(|_| anyhow::anyhow!("Recording database unavailable"))?;
        if !still_unmarked(&conn, candidate.id)? {
            continue;
        }
        // Unlink the validated canonical target rather than resolving the
        // indexed path again. No recursive removal or broad filesystem scan.
        match std::fs::remove_file(&canonical) {
            Ok(()) => {
                conn.execute("DELETE FROM segments WHERE id=?1", [candidate.id])?;
                deleted += 1;
            }
            Err(error) => {
                tracing::warn!(camera_id=camera, %error, "Cannot trim unmarked recording")
            }
        }
    }
    Ok(deleted)
}

/// Segment `id` may still be trimmed: nothing marked or kept it meanwhile.
fn still_unmarked(conn: &Connection, id: i64) -> rusqlite::Result<bool> {
    conn.prepare_cached(&format!(
        "SELECT EXISTS(SELECT 1 FROM segments WHERE id=?1 AND local_deleted=0
         AND event_retention_eligible=1 AND has_event=0 AND {})",
        super::NOT_KEPT
    ))?
    .query_row([id], |r| r.get(0))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Marking by the covered times gives what comparing every file with
    /// every event gave, odd rows included.
    #[test]
    fn footage_is_marked_exactly_as_by_comparing_every_file_with_every_event() {
        const EVERY_PAIR: &str = "SELECT id FROM segments WHERE camera_id=?1 AND (has_event=1
             OR EXISTS (SELECT 1 FROM events e WHERE e.camera_id=?1
               AND e.event_type IN ('motion','intrusion','line_crossing','person','vehicle','animal','object','tamper','digital_input','camera_event','bookmark')
               AND e.ts-?2<=segments.end_ts
               AND (e.end_ts IS NULL OR e.end_ts+?3>=segments.start_ts))) ORDER BY id";
        let mut seed = 7u64;
        let mut random = |below: i64| {
            seed = seed
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            ((seed >> 33) as i64) % below
        };
        let ids = |conn: &Connection, sql: &str, given: &[&dyn rusqlite::ToSql]| -> Vec<i64> {
            conn.prepare(sql)
                .unwrap()
                .query_map(given, |r| r.get(0))
                .unwrap()
                .collect::<Result<_, _>>()
                .unwrap()
        };
        let mut marked_some = 0;
        for _ in 0..200 {
            let conn = Connection::open_in_memory().unwrap();
            crate::db::schema::apply_migrations(&conn).unwrap();
            for n in 0..40 {
                let start = random(400) * 1000;
                let end = match random(10) {
                    0 => None,
                    1 => Some(start - random(60) * 1000),
                    _ => Some(start + random(30) * 1000),
                };
                conn.execute(
                    "INSERT INTO segments(camera_id,start_ts,end_ts,path,has_event) VALUES(?1,?2,?3,?4,?5)",
                    params![if random(5) == 0 { "other" } else { "cam" }, start, end, n.to_string(), i64::from(random(8) == 0)],
                ).unwrap();
            }
            for _ in 0..random(12) {
                let start = random(400) * 1000;
                let end = match random(12) {
                    0 => None,
                    1 => Some(start - random(60) * 1000),
                    _ => Some(start + random(25) * 1000),
                };
                conn.execute(
                    "INSERT INTO events(ts,end_ts,camera_id,event_type) VALUES(?1,?2,?3,?4)",
                    params![
                        start,
                        end,
                        if random(5) == 0 { "other" } else { "cam" },
                        if random(6) == 0 {
                            "camera_offline"
                        } else {
                            "motion"
                        }
                    ],
                )
                .unwrap();
            }
            let (pre, post) = (random(8), random(8));
            let expected = ids(&conn, EVERY_PAIR, &[&"cam", &(pre * 1000), &(post * 1000)]);
            let db = std::sync::Arc::new(std::sync::Mutex::new(conn));
            assert!(refresh(&db, "cam", None, pre as u32, post as u32, 0));
            let conn = db.lock().unwrap();
            let marked = ids(
                &conn,
                "SELECT id FROM segments WHERE camera_id='cam' AND has_event=1 ORDER BY id",
                &[],
            );
            assert_eq!(marked, expected);
            marked_some += marked.len();
        }
        assert!(marked_some > 500, "the data covers marked footage");
    }
    #[test]
    #[ignore = "real x264 splitmux recording and filesystem cleanup"]
    fn recorded_segments_keep_event_padding_and_legacy_footage_while_trimming_unmarked() {
        use gstreamer::prelude::*;
        use std::{
            sync::{Arc, Mutex},
            time::{Duration, SystemTime},
        };
        gstreamer::init().unwrap();
        let root = std::env::temp_dir().join(format!("nw-retention-{}", uuid::Uuid::new_v4()));
        let dir = root.join("cam");
        std::fs::create_dir_all(&dir).unwrap();
        let epoch: i64 = 1_789_659_000_000;
        let location = dir.join(format!("cam_{epoch}_1_%05d.mkv"));
        let pipeline = gstreamer::parse::launch(&format!(
            "videotestsrc num-buffers=160 ! video/x-raw,width=64,height=36,framerate=10/1 \
             ! videoconvert ! x264enc speed-preset=ultrafast tune=zerolatency key-int-max=10 \
             ! h264parse ! splitmuxsink location=\"{}\" max-size-time=3000000000 muxer-factory=matroskamux", location.display()))
            .unwrap().downcast::<gstreamer::Pipeline>().unwrap();
        pipeline.set_state(gstreamer::State::Playing).unwrap();
        let done = pipeline.bus().unwrap().timed_pop_filtered(
            gstreamer::ClockTime::from_seconds(20),
            &[gstreamer::MessageType::Eos, gstreamer::MessageType::Error],
        );
        let _ = pipeline.set_state(gstreamer::State::Null);
        assert!(done.is_some_and(|m| m.type_() == gstreamer::MessageType::Eos));
        for file in std::fs::read_dir(&dir).unwrap().flatten() {
            std::fs::File::options()
                .write(true)
                .open(file.path())
                .unwrap()
                .set_modified(SystemTime::now() - Duration::from_secs(600))
                .unwrap();
        }
        let db = Arc::new(Mutex::new(crate::db::connection::open_in_memory().unwrap()));
        crate::recording::segment_tracker::scan_and_record(&db, &"cam".into(), &dir, 3_000);
        let rows: Vec<(String, i64, i64)> = {
            let conn = db.lock().unwrap();
            let mut stmt = conn
                .prepare("SELECT path,start_ts,end_ts FROM segments ORDER BY start_ts")
                .unwrap();
            stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
                .unwrap()
                .collect::<Result<_, _>>()
                .unwrap()
        };
        assert!(rows.len() >= 5);
        let since = rows[1].1;
        let event = rows[2].1 + 500;
        {
            let conn = db.lock().unwrap();
            conn.execute("INSERT INTO events (id,ts,end_ts,last_ts,camera_id,event_type,source) VALUES (1,?1,?1,?1,'cam','motion','builtin')", [event]).unwrap();
            refresh_flags(&conn, "cam", Some(since), 1, 1, epoch + 600_000).unwrap();
            // Event padding overlaps the preceding segment; both stay marked.
            for index in [1, 2] {
                assert_eq!(
                    conn.query_row(
                        "SELECT has_event FROM segments WHERE path=?1",
                        [&rows[index].0],
                        |r| r.get::<_, i64>(0)
                    )
                    .unwrap(),
                    1
                );
            }
            // Removing history never clears already-sticky file protection.
            conn.execute("DELETE FROM events", []).unwrap();
            refresh_flags(&conn, "cam", None, 0, 0, epoch + 600_000).unwrap();
        }
        assert_eq!(
            prune_unmarked(
                &db,
                "cam",
                &root,
                epoch + 600_000,
                SystemTime::now() - Duration::from_secs(60)
            )
            .unwrap(),
            rows.len() - 3
        );
        for (index, (path, _, _)) in rows.iter().enumerate() {
            assert_eq!(
                std::path::Path::new(path).exists(),
                index <= 2,
                "legacy continuous and padded event files survive; unmarked eligible files go"
            );
        }
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn unhealthy_detection_and_manual_overrides_never_enroll_footage() {
        let mut clock = EligibilityClock::default();
        assert_eq!(clock.observe("cam", "policy", true, 1000), Some(1000));
        assert_eq!(clock.observe("cam", "policy", true, 2000), Some(1000));
        assert_eq!(clock.observe("cam", "policy", false, 3000), None);
        assert_eq!(clock.observe("cam", "policy", true, 4000), Some(4000));
        assert_eq!(clock.observe("cam", "edited", true, 5000), Some(5000));
        assert_eq!(clock.observe("cam", "edited", true, 2000), Some(2000));
    }

    #[test]
    fn cleanup_keeps_active_unsettled_and_outside_root_files() {
        use std::sync::{Arc, Mutex};
        use std::time::{Duration, SystemTime};
        let root = std::env::temp_dir().join(format!(
            "nw-event-retention-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(root.join("cam")).unwrap();
        let db = Arc::new(Mutex::new(crate::db::connection::open_in_memory().unwrap()));
        for name in ["trim", "active", "unsettled", "event"] {
            let file = root.join("cam").join(format!("{name}.mkv"));
            std::fs::write(&file, b"test").unwrap();
            db.lock().unwrap().execute("INSERT INTO segments(camera_id,start_ts,end_ts,path,size_bytes,event_retention_eligible,has_event,timing_exact) VALUES('cam',1000,2000,?1,4,1,?2,?3)", params![file.to_string_lossy(), i64::from(name=="event"), i64::from(name!="unsettled")]).unwrap();
        }
        let outside = root.join("outside.mkv");
        std::fs::write(&outside, b"outside").unwrap();
        db.lock().unwrap().execute("INSERT INTO segments(camera_id,start_ts,end_ts,path,event_retention_eligible,timing_exact) VALUES('cam',1000,2000,?1,1,1)",[outside.to_string_lossy()]).unwrap();
        // Deterministic modification times, without touching any real recordings.
        let old = SystemTime::now() - Duration::from_secs(120);
        std::fs::File::options()
            .write(true)
            .open(root.join("cam/trim.mkv"))
            .unwrap()
            .set_modified(old)
            .unwrap();
        assert_eq!(
            prune_unmarked(
                &db,
                "cam",
                &root,
                3000,
                SystemTime::now() - Duration::from_secs(60)
            )
            .unwrap(),
            1
        );
        assert!(!root.join("cam/trim.mkv").exists());
        for path in [
            "cam/active.mkv",
            "cam/unsettled.mkv",
            "cam/event.mkv",
            "outside.mkv",
        ] {
            assert!(root.join(path).exists(), "{path}");
        }
        std::fs::remove_dir_all(root).unwrap();
    }
    #[test]
    fn only_new_event_policy_intervals_can_be_trimmed_and_event_marks_are_sticky() {
        let conn = crate::db::connection::open_in_memory().unwrap();
        conn.execute_batch("INSERT INTO segments(camera_id,start_ts,end_ts,path,size_bytes,timing_exact) VALUES
            ('cam',1000,2000,'old-continuous.mkv',10,1), ('cam',5000,6000,'event.mkv',10,1),
            ('cam',10000,11000,'no-event.mkv',10,1), ('other',10000,11000,'other.mkv',10,1);
            INSERT INTO events(id,ts,end_ts,last_ts,camera_id,event_type,source) VALUES(1,5200,5500,5500,'cam','motion','builtin');").unwrap();
        refresh_flags(&conn, "cam", Some(4000), 0, 0, 20000).unwrap();
        assert_eq!(
            trim_candidates(&conn, "cam", 15000)
                .unwrap()
                .iter()
                .map(|r| r.path.as_str())
                .collect::<Vec<_>>(),
            vec!["no-event.mkv"]
        );
        conn.execute("DELETE FROM events", []).unwrap();
        refresh_flags(&conn, "cam", None, 0, 0, 20000).unwrap();
        assert_eq!(
            conn.query_row(
                "SELECT has_event FROM segments WHERE path='event.mkv'",
                [],
                |r| r.get::<_, i64>(0)
            )
            .unwrap(),
            1
        );
        assert_eq!(
            conn.query_row(
                "SELECT event_retention_eligible FROM segments WHERE path='old-continuous.mkv'",
                [],
                |r| r.get::<_, i64>(0)
            )
            .unwrap(),
            0
        );
    }

    #[test]
    fn the_clock_forgets_removed_cameras_and_reports_when_enrollment_began() {
        let mut clock = EligibilityClock::default();
        assert_eq!(clock.since("a"), None);
        clock.observe("a", "p", true, 100);
        clock.observe("b", "p", true, 200);
        assert_eq!(clock.since("a"), Some(100));
        let mut kept = nw_core::camera::CameraConfig::new("B", "rtsp://x/y");
        kept.id = "b".into();
        clock.retain_cameras(&[kept]);
        assert_eq!(clock.since("a"), None);
        assert_eq!(clock.since("b"), Some(200));
    }

    #[test]
    fn pruning_refuses_unsafe_roots_and_skips_unusable_rows() {
        use std::sync::{Arc, Mutex};
        use std::time::{Duration, SystemTime};
        let root = std::env::temp_dir().join(format!("nw-prune-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(root.join("cam")).unwrap();
        let db = Arc::new(Mutex::new(crate::db::connection::open_in_memory().unwrap()));
        let recent = SystemTime::now() + Duration::from_secs(60);
        // No storage root, no camera folder, or the "camera" is the root itself.
        assert_eq!(
            prune_unmarked(&db, "cam", &root.join("missing"), 9, recent).unwrap(),
            0
        );
        assert_eq!(prune_unmarked(&db, "other", &root, 9, recent).unwrap(), 0);
        assert_eq!(prune_unmarked(&db, ".", &root, 9, recent).unwrap(), 0);
        // A folder outside the root, reached through a symlink named like the camera.
        #[cfg(unix)]
        {
            let outside = std::env::temp_dir().join(format!("nw-outside-{}", uuid::Uuid::new_v4()));
            std::fs::create_dir_all(&outside).unwrap();
            std::os::unix::fs::symlink(&outside, root.join("linked")).unwrap();
            assert_eq!(prune_unmarked(&db, "linked", &root, 9, recent).unwrap(), 0);
            let _ = std::fs::remove_dir_all(outside);
        }

        // Rows whose files are gone, are folders, are symlinks or are not
        // under the camera folder are skipped; the one real file goes.
        let cam = root.join("cam");
        let file = cam.join("real.mkv");
        std::fs::write(&file, b"x").unwrap();
        let folder = cam.join("folder.mkv");
        std::fs::create_dir(&folder).unwrap();
        #[cfg_attr(not(unix), allow(unused_mut))]
        let mut paths = vec![
            cam.join("gone.mkv").to_string_lossy().into_owned(),
            folder.to_string_lossy().into_owned(),
            file.to_string_lossy().into_owned(),
        ];
        #[cfg(unix)]
        {
            let target = root.join("target.mkv");
            std::fs::write(&target, b"x").unwrap();
            let link = cam.join("link.mkv");
            std::os::unix::fs::symlink(&target, &link).unwrap();
            paths.push(link.to_string_lossy().into_owned());
        }
        for (index, path) in paths.iter().enumerate() {
            db.lock()
                .unwrap()
                .execute(
                    "INSERT INTO segments(camera_id,start_ts,end_ts,path,size_bytes,event_retention_eligible,has_event,timing_exact) VALUES('cam',?1,?2,?3,1,1,0,1)",
                    params![1000 + index as i64, 2000 + index as i64, path],
                )
                .unwrap();
        }
        let settled = SystemTime::now() + Duration::from_secs(60);
        assert_eq!(
            prune_unmarked(&db, "cam", &root, 9_000, settled).unwrap(),
            1
        );
        assert!(!file.exists());
        assert!(folder.is_dir());
        let remaining: i64 = db
            .lock()
            .unwrap()
            .query_row("SELECT COUNT(*) FROM segments", [], |r| r.get(0))
            .unwrap();
        assert_eq!(remaining, paths.len() as i64 - 1);
        // Nothing older than the cutoff is left to trim.
        assert_eq!(prune_unmarked(&db, "cam", &root, 500, settled).unwrap(), 0);
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn a_poisoned_database_lock_is_an_error_not_a_panic() {
        use std::sync::{Arc, Mutex};
        let root = std::env::temp_dir().join(format!("nw-poison-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(root.join("cam")).unwrap();
        let db = Arc::new(Mutex::new(crate::db::connection::open_in_memory().unwrap()));
        let poisoner = Arc::clone(&db);
        let _ = std::thread::spawn(move || {
            let _guard = poisoner.lock().unwrap();
            panic!("poison the lock");
        })
        .join();
        let error = prune_unmarked(&db, "cam", &root, 1, std::time::SystemTime::now()).unwrap_err();
        assert!(error.to_string().contains("database unavailable"));
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn event_padding_marks_neighbouring_segments_and_enrolls_only_finished_exact_ones() {
        let conn = crate::db::connection::open_in_memory().unwrap();
        conn.execute_batch(
            "INSERT INTO segments(camera_id,start_ts,end_ts,path,size_bytes,timing_exact) VALUES
             ('cam',0,3000,'a.mkv',1,1), ('cam',3000,6000,'b.mkv',1,1),
             ('cam',6000,9000,'c.mkv',1,1), ('cam',9000,12000,'d.mkv',1,0),
             ('cam',12000,NULL,'open.mkv',1,1);
             INSERT INTO events(id,ts,end_ts,last_ts,camera_id,event_type,source)
               VALUES(1,6500,6500,6500,'cam','motion','builtin'),
                     (2,100,100,100,'cam','recording_failed','system');",
        )
        .unwrap();
        // One second of padding either side of the motion at 6500 reaches b and c only
        // (the failed-recording event is not an event worth keeping footage for).
        refresh_flags(&conn, "cam", Some(3000), 1, 1, 20_000).unwrap();
        let flags = |path: &str| -> (i64, i64) {
            conn.query_row(
                "SELECT has_event,event_retention_eligible FROM segments WHERE path=?1",
                [path],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap()
        };
        assert_eq!(
            flags("a.mkv"),
            (0, 0),
            "before the interval began, no event"
        );
        assert_eq!(flags("d.mkv").0, 0, "the post-roll ends before it");
        assert_eq!(flags("b.mkv"), (1, 1), "the pre-roll reaches back into it");
        assert_eq!(flags("c.mkv"), (1, 1));
        assert_eq!(flags("d.mkv").1, 0, "unmeasured timing is never enrolled");
        assert_eq!(
            flags("open.mkv").1,
            0,
            "unfinished files are never enrolled"
        );
    }
}
