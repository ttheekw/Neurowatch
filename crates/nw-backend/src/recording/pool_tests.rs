//! Several recording drives inside `AppState` (`recording::pool`): where
//! recordings start, a drive going missing (only its cameras restart, onto
//! the other drives), coming back, removing a drive, the settings checks,
//! and nothing changed with one drive.
use super::*;
use crate::config::AppConfig;
use crate::pipeline::hwaccel::HwAccelKind;
use crate::recording::pool::Drive;
use crate::storage_guard::{Readiness, MARKER_FILE};

struct Fixture {
    dir: PathBuf,
    a: PathBuf,
    b: PathBuf,
}

impl Fixture {
    fn new(name: &str) -> Self {
        let dir =
            std::env::temp_dir().join(format!("nw-pool-{name}-{}", uuid::Uuid::new_v4().simple()));
        let (a, b) = (dir.join("a"), dir.join("b"));
        std::fs::create_dir_all(&a).unwrap();
        std::fs::create_dir_all(&b).unwrap();
        Self { dir, a, b }
    }

    /// The second drive marked, as adding it in the app does.
    fn state(&self, cameras: &[CameraConfig], two_drives: bool) -> AppState {
        let mut st = self.state_by_hand(cameras, two_drives);
        if two_drives {
            let id = crate::storage_guard::claim(&self.b).unwrap();
            let key = self.b.to_string_lossy().into_owned();
            st.config.recording.storage_ids.insert(key, id);
        }
        st
    }

    /// The second drive only written into the config file.
    fn state_by_hand(&self, cameras: &[CameraConfig], two_drives: bool) -> AppState {
        let mut cfg = AppConfig::default();
        cfg.recording.storage_path = self.a.to_string_lossy().into_owned();
        if two_drives {
            cfg.recording.extra_storage_paths = vec![self.b.to_string_lossy().into_owned()];
        }
        cfg.cameras.extend(cameras.iter().cloned());
        AppState::new(cfg, self.dir.join("config.json"), HwAccelKind::Software)
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn camera(id: &str) -> CameraConfig {
    let mut cam = CameraConfig::new("Camera", "rtsp://example.invalid/stream");
    cam.id = id.to_owned();
    cam.recording.local.enabled = true;
    cam
}

fn recording_dir(st: &AppState, cam: &CameraConfig) -> PathBuf {
    st.recording
        .recording_storage_path(&cam.id)
        .cloned()
        .expect("recording")
}

/// The drive is unplugged: an empty folder without its marker.
fn unplug(st: &AppState, root: &Path) {
    std::fs::remove_dir_all(root).unwrap();
    std::fs::create_dir_all(root).unwrap();
    st.storage.set(
        root,
        Readiness::Missing(format!("{} is not there", root.display())),
    );
}

fn plan(st: &AppState, places: &[(&CameraConfig, &Path)]) {
    st.placement.set_plan(
        places
            .iter()
            .map(|(cam, root)| (cam.id.clone(), root.to_path_buf()))
            .collect(),
    );
}

#[test]
fn with_one_drive_every_camera_records_to_the_recording_folder() {
    let fx = Fixture::new("one");
    let cam = camera("cam-one");
    let mut st = fx.state(std::slice::from_ref(&cam), false);
    assert_eq!(st.pool_roots(), vec![fx.a.clone()]);
    assert!(st.pool_check().is_none(), "no pool check with one drive");
    let dir = st.prepare_pool_dir(&cam).unwrap();
    assert!(dir.starts_with(fx.a.join(&cam.id)));
    assert_eq!(st.placement.assigned(&cam.id), None);
}

#[test]
fn a_camera_with_its_own_folder_stays_out_of_the_pool() {
    let fx = Fixture::new("own");
    let mut cam = camera("cam-own");
    let own = fx.dir.join("own");
    cam.recording.local.storage_path = Some(own.to_string_lossy().into_owned());
    let mut st = fx.state(std::slice::from_ref(&cam), true);
    assert!(!st.records_to_pool(&cam));
    let dir = st.start_manual_recording(&cam).unwrap();
    assert!(dir.starts_with(&own), "{}", dir.display());
}

#[tokio::test]
async fn recordings_start_on_their_drive_and_a_missing_drive_moves_only_its_cameras() {
    let _ = gstreamer::init();
    let fx = Fixture::new("missing");
    let (one, two) = (camera("cam-1"), camera("cam-2"));
    let mut st = fx.state(&[one.clone(), two.clone()], true);
    assert_eq!(st.pool_roots(), vec![fx.a.clone(), fx.b.clone()]);
    plan(&st, &[(&one, &fx.a), (&two, &fx.b)]);
    st.restart_ingest(&one);
    st.restart_ingest(&two);
    assert!(recording_dir(&st, &one).starts_with(fx.a.join(&one.id)));
    assert!(recording_dir(&st, &two).starts_with(fx.b.join(&two.id)));
    assert!(fx.a.join(MARKER_FILE).is_file() && fx.b.join(MARKER_FILE).is_file());
    assert_eq!(st.writing_root(&two), Some(fx.b.clone()));

    // Drive b goes: only cam-2 restarts, onto drive a.
    let mut one_stopped = st.ingest[&one.id].stop_tx.subscribe();
    unplug(&st, &fx.b);
    crate::storage_guard::restart_cameras_at_for_tests(&mut st, std::slice::from_ref(&fx.b));
    assert!(!*one_stopped.borrow_and_update(), "cam-1 keeps recording");
    let moved = recording_dir(&st, &two);
    assert!(moved.starts_with(fx.a.join(&two.id)), "{}", moved.display());
    assert!(st.storage_blocked(&two.id).is_none());
    assert_eq!(
        std::fs::read_dir(&fx.b).unwrap().count(),
        0,
        "nothing on the empty mount point"
    );

    // The 1 s policy pass leaves both alone (no restart loop).
    let mut two_stopped = st.ingest[&two.id].stop_tx.subscribe();
    for _ in 0..3 {
        st.reconcile_recording_policies();
    }
    assert!(!*two_stopped.borrow_and_update());
    st.stop_supervisor(&one.id);
    st.stop_supervisor(&two.id);
}

#[tokio::test]
async fn with_the_recording_folder_missing_cameras_record_on_another_drive() {
    let _ = gstreamer::init();
    let fx = Fixture::new("primary");
    let cam = camera("cam-p");
    let mut st = fx.state(std::slice::from_ref(&cam), true);
    st.check_storage_now(&fx.b).unwrap();
    unplug(&st, &fx.a);
    assert!(
        st.automatic_location_ready(&cam),
        "another drive can be used"
    );
    st.restart_ingest(&cam);
    assert!(recording_dir(&st, &cam).starts_with(fx.b.join(&cam.id)));
    assert_eq!(st.placement.assigned(&cam.id), Some(fx.b.clone()));
    // Every drive gone: not recorded, and blocked with a reason (as with one drive).
    st.stop_supervisor(&cam.id);
    unplug(&st, &fx.b);
    st.recording.pause_automatic(&cam.id);
    st.restart_ingest(&cam);
    assert!(st.recording.recording_storage_path(&cam.id).is_none());
    assert!(st.storage_blocked(&cam.id).is_some());
    assert!(!st.automatic_location_ready(&cam));
    st.stop_supervisor(&cam.id);
}

#[tokio::test]
async fn a_full_drive_gets_no_new_recordings() {
    let _ = gstreamer::init();
    let fx = Fixture::new("full");
    let cam = camera("cam-f");
    let mut st = fx.state(std::slice::from_ref(&cam), true);
    st.check_storage_now(&fx.a).unwrap();
    st.check_storage_now(&fx.b).unwrap();
    const GB: u64 = 1 << 30;
    st.pool_drives = vec![
        Drive {
            root: fx.a.clone(),
            ready: true,
            problem: None,
            settling: false,
            space: Some((1000 * GB, GB / 2)),
            recorded_bytes: 0,
            recent_bytes: 0,
        },
        Drive {
            root: fx.b.clone(),
            ready: true,
            problem: None,
            settling: false,
            space: Some((1000 * GB, 500 * GB)),
            recorded_bytes: 0,
            recent_bytes: 0,
        },
    ];
    plan(&st, &[(&cam, &fx.a)]);
    st.restart_ingest(&cam);
    assert!(recording_dir(&st, &cam).starts_with(fx.b.join(&cam.id)));
    st.stop_supervisor(&cam.id);
}

#[test]
fn the_periodic_check_plans_once_a_day_and_when_drives_change() {
    let fx = Fixture::new("plan");
    let (one, two) = (camera("cam-1"), camera("cam-2"));
    let mut st = fx.state(&[one.clone(), two.clone()], true);
    let check = st.pool_check().expect("two drives");
    assert!(check.due, "never planned");
    let result = check.run(|_| true, &st.storage.clone());
    assert!(result.plan.is_some());
    st.apply_pool_check(result);
    let placed = st.placement.assignments();
    assert_eq!(placed.len(), 2);
    assert_ne!(
        placed["cam-1"], placed["cam-2"],
        "two equal cameras, two drives"
    );
    // Same day, same drives: no new plan.
    let check = st.pool_check().unwrap();
    assert!(!check.due);
    let result = check.run(|_| true, &st.storage.clone());
    assert!(result.plan.is_none());
    st.apply_pool_check(result);
    // Drive b missing: a new plan, everything on a.
    let check = st.pool_check().unwrap();
    let b = fx.b.clone();
    let result = check.run(move |root| root != b, &st.storage.clone());
    let plan = result.plan.clone().expect("drives changed");
    assert!(plan.values().all(|root| *root == fx.a));
    st.apply_pool_check(result);
    // Another day: a new plan.
    st.pool_planned = Some(("2000-01-01".into(), vec![fx.a.clone()]));
    assert!(st.pool_check().unwrap().due);
}

#[test]
fn settings_add_and_remove_drives_and_refuse_overlaps() {
    let fx = Fixture::new("settings");
    let cam = camera("cam-s");
    let mut st = fx.state(std::slice::from_ref(&cam), false);
    let b = fx.b.to_string_lossy().into_owned();
    st.update_config_settings(&serde_json::json!({"recording": {"extra_storage_paths": [b]}}))
        .unwrap();
    assert_eq!(st.pool_roots(), vec![fx.a.clone(), fx.b.clone()]);
    assert_eq!(st.placement.pool(), vec![fx.a.clone(), fx.b.clone()]);
    assert!(
        fx.b.join(MARKER_FILE).is_file(),
        "a new drive is marked at once"
    );
    for bad in [
        serde_json::json!([fx.a.join("inside").to_string_lossy()]),
        serde_json::json!(["relative/folder"]),
        serde_json::json!([b, b]),
        serde_json::json!("not a list"),
    ] {
        let refused = st.update_config_settings(
            &serde_json::json!({"recording": {"extra_storage_paths": bad}}),
        );
        assert!(refused.is_err(), "{bad}");
    }
    let failover = fx.b.join("spare").to_string_lossy().into_owned();
    assert!(st
        .update_config_settings(&serde_json::json!({"recording": {"failover_path": failover}}))
        .is_err());
    assert_eq!(st.config.recording.extra_storage_paths.len(), 1);
    st.update_config_settings(&serde_json::json!({"recording": {"extra_storage_paths": []}}))
        .unwrap();
    assert_eq!(st.pool_roots(), vec![fx.a.clone()]);
}

#[tokio::test]
async fn a_removed_drive_s_recordings_continue_on_the_others() {
    let _ = gstreamer::init();
    let fx = Fixture::new("removed");
    let cam = camera("cam-r");
    let mut st = fx.state(std::slice::from_ref(&cam), true);
    plan(&st, &[(&cam, &fx.b)]);
    st.restart_ingest(&cam);
    assert!(recording_dir(&st, &cam).starts_with(&fx.b));
    st.update_config_settings(&serde_json::json!({"recording": {"extra_storage_paths": []}}))
        .unwrap();
    assert!(recording_dir(&st, &cam).starts_with(fx.a.join(&cam.id)));
    st.stop_supervisor(&cam.id);
}

#[tokio::test]
async fn storage_commands_add_list_and_remove_drives() {
    let fx = Fixture::new("rpc");
    let cam = camera("cam-rpc");
    let st = fx.state(std::slice::from_ref(&cam), false);
    let state = Arc::new(tokio::sync::RwLock::new(st));
    let handler = crate::ipc::storage_handler::StorageHandler::new(Arc::clone(&state));
    let listed = handler
        .dispatch("storage.list", &serde_json::json!({}))
        .await
        .unwrap();
    assert_eq!(listed["pool_supported"], true);
    assert_eq!(listed["pool"].as_array().unwrap().len(), 1);
    // The only drive cannot be removed.
    let only = handler
        .dispatch(
            "storage.remove",
            &serde_json::json!({"path": fx.a.to_string_lossy()}),
        )
        .await;
    assert!(only.is_err());
    // Add b directly (a folder; `storage.add_folder` is Linux-only), then
    // remove the recording folder: b takes its place.
    state
        .write()
        .await
        .update_config_settings(
            &serde_json::json!({"recording": {"extra_storage_paths": [fx.b.to_string_lossy()]}}),
        )
        .unwrap();
    let listed = handler
        .dispatch("storage.list", &serde_json::json!({}))
        .await
        .unwrap();
    let pool = listed["pool"].as_array().unwrap();
    assert_eq!(pool.len(), 2);
    assert_eq!(pool[0]["primary"], true);
    assert_eq!(pool[1]["state"], "recording");
    let unknown = handler
        .dispatch(
            "storage.remove",
            &serde_json::json!({"path": fx.dir.join("nope").to_string_lossy()}),
        )
        .await;
    assert!(unknown.is_err());
    let removed = handler
        .dispatch(
            "storage.remove",
            &serde_json::json!({"path": fx.a.to_string_lossy()}),
        )
        .await
        .unwrap();
    assert_eq!(removed["storage_path"], fx.b.to_string_lossy().as_ref());
    let st = state.read().await;
    assert_eq!(st.pool_roots(), vec![fx.b.clone()]);
    assert!(st.config.recording.extra_storage_paths.is_empty());
}

fn found(st: &AppState, problem_on: Option<&Path>) -> PoolCheckResult {
    const GB: u64 = 1 << 30;
    let mut check = st.pool_check().expect("two drives");
    check.due = true;
    let drives: Vec<Drive> = check
        .pool
        .iter()
        .map(|root| Drive {
            root: root.clone(),
            ready: true,
            problem: (problem_on == Some(root.as_path())).then(|| "read-only".to_owned()),
            settling: check.returning.contains(root),
            space: Some((1000 * GB, 500 * GB)),
            recorded_bytes: 0,
            recent_bytes: 0,
        })
        .collect();
    let cameras: Vec<_> = check
        .cameras
        .iter()
        .map(|id| (id.clone(), Some(GB)))
        .collect();
    PoolCheckResult {
        usable: crate::recording::pool::candidates(&drives)
            .into_iter()
            .map(|drive| drive.root.clone())
            .collect(),
        plan: Some(crate::recording::pool::plan(
            &drives,
            90,
            &cameras,
            &check.current,
        )),
        pool: check.pool,
        drives,
        claimed: Vec::new(),
        today: check.today,
    }
}

/// A failing drive often turns read-only: its marker is still there.
#[tokio::test]
async fn a_drive_that_turns_read_only_is_left_and_used_again_only_after_a_while() {
    let _ = gstreamer::init();
    let fx = Fixture::new("read-only");
    let cam = camera("cam-ro");
    let mut st = fx.state(std::slice::from_ref(&cam), true);
    plan(&st, &[(&cam, &fx.b)]);
    st.restart_ingest(&cam);
    assert_eq!(st.writing_root(&cam), Some(fx.b.clone()));

    let result = found(&st, Some(&fx.b));
    let (lost, _) = st.apply_pool_check(result);
    assert_eq!(lost, vec![fx.b.clone()]);
    assert!(!st.pool_drive_usable(&fx.b));
    assert_eq!(
        st.pool_problems(),
        vec![(fx.b.clone(), "read-only".to_owned())]
    );
    crate::storage_guard::restart_cameras_at_for_tests(&mut st, &lost);
    assert!(recording_dir(&st, &cam).starts_with(&fx.a));
    // Reported once, not at every check.
    let result = found(&st, Some(&fx.b));
    assert!(st.apply_pool_check(result).0.is_empty());

    // It works again: not given cameras before it has for a while.
    let result = found(&st, None);
    let (lost, usable_again) = st.apply_pool_check(result);
    assert!(lost.is_empty() && usable_again);
    let result = found(&st, None);
    assert_eq!(result.usable, vec![fx.a.clone()], "still settling");
    let _ = st.apply_pool_check(result);
    let long_ago = Instant::now()
        .checked_sub(crate::recording::failover::RETURN_AFTER)
        .expect("the computer has run for two minutes");
    st.pool_returning.insert(fx.b.clone(), Some(long_ago));
    let result = found(&st, None);
    let _ = st.apply_pool_check(result);
    assert_eq!(found(&st, None).usable, vec![fx.a.clone(), fx.b.clone()]);
    st.stop_supervisor(&cam.id);
}

/// The failover folder is for when no recording drive can be used.
#[test]
fn the_failover_folder_waits_while_another_drive_can_be_used() {
    let fx = Fixture::new("failover");
    let cam = camera("cam-fo");
    let mut st = fx.state(std::slice::from_ref(&cam), true);
    let spare = fx.dir.join("spare");
    st.config.recording.failover_path = Some(spare.to_string_lossy().into_owned());
    st.check_storage_now(&fx.b).unwrap();
    unplug(&st, &fx.a);
    let judged = crate::recording::failover::plan(&st).expect("failover is on");
    assert!(judged.locations.is_empty(), "{:?}", judged.locations);
    assert!(st.prepare_pool_dir(&cam).unwrap().starts_with(&fx.b));
    assert!(!st.failover.is_active(&fx.a));
    // Both gone: now it is needed.
    unplug(&st, &fx.b);
    let judged = crate::recording::failover::plan(&st).unwrap();
    assert_eq!(judged.locations.len(), 1);
    assert!(st.prepare_pool_dir(&cam).unwrap().starts_with(&spare));
}

/// A drive that does not answer (a check of it still running) is a problem
/// of that drive only: the check comes back with the others measured.
#[test]
fn a_drive_that_does_not_answer_leaves_the_others_checked() {
    let fx = Fixture::new("hang");
    let mut st = fx.state(&[camera("cam-h")], true);
    st.check_storage_now(&fx.a).unwrap();
    st.check_storage_now(&fx.b).unwrap();
    let (hang, answer) = std::sync::mpsc::channel::<()>();
    let timed_out = crate::storage_guard::bounded_run(&fx.b, &st.storage, move |_| {
        let _ = answer.recv();
        Ok(())
    });
    assert!(timed_out.is_err());
    let started = Instant::now();
    let result = st.pool_check().unwrap().run(|_| true, &st.storage);
    assert!(started.elapsed() < crate::storage_guard::CHECK_TIMEOUT);
    assert!(result.drives[0].problem.is_none() && result.drives[0].space.is_some());
    let problem = result.drives[1].problem.as_deref().unwrap_or_default();
    assert!(problem.contains("not responding"), "{problem}");
    assert_eq!(result.usable, vec![fx.a.clone()]);
    drop(hang);
}

/// A drive written into the config file by hand has no marker yet. The
/// periodic check marks it, so the cameras planned there really record there:
/// before 2026-12-21 the plan named it and every file stayed on the first.
#[test]
fn a_drive_added_in_the_config_file_is_marked_and_recorded_to() {
    let fx = Fixture::new("by-hand");
    let cams = [camera("cam-1"), camera("cam-2")];
    let mut st = fx.state_by_hand(&cams, true);
    st.check_storage_now(&fx.a).unwrap();
    assert!(!fx.b.join(MARKER_FILE).exists());

    let result = st.pool_check().unwrap().run(|_| true, &st.storage);
    assert_eq!(result.usable, vec![fx.a.clone(), fx.b.clone()]);
    st.apply_pool_check(result);

    assert!(fx.b.join(MARKER_FILE).exists());
    let key = fx.b.to_string_lossy().into_owned();
    assert!(st.config.recording.storage_ids.contains_key(&key));
    let saved = std::fs::read_to_string(fx.dir.join("config.json")).unwrap();
    assert!(saved.contains(&key));
    let on_b = cams
        .iter()
        .filter(|cam| st.prepare_pool_dir(cam).unwrap().starts_with(&fx.b))
        .count();
    assert_eq!(on_b, 1, "one camera on each drive");
}

/// Its folder not being there means the drive is more likely unplugged:
/// nothing is created in its place, and recording goes on on the first.
#[test]
fn a_drive_in_the_config_file_that_is_not_there_is_never_created() {
    let fx = Fixture::new("by-hand-gone");
    let cam = camera("cam-1");
    let mut st = fx.state_by_hand(std::slice::from_ref(&cam), true);
    st.check_storage_now(&fx.a).unwrap();
    std::fs::remove_dir_all(&fx.b).unwrap();

    // Before the first check too.
    assert!(st.prepare_pool_dir(&cam).unwrap().starts_with(&fx.a));
    let result = st.pool_check().unwrap().run(|_| true, &st.storage);
    let problem = result.drives[1].problem.clone().unwrap_or_default();
    assert!(problem.contains("does not exist"), "{problem}");
    st.apply_pool_check(result);
    assert!(st.prepare_pool_dir(&cam).unwrap().starts_with(&fx.a));
    assert!(!fx.b.exists());
}

/// A new recorder with two empty drives: when the first plan is made one
/// camera has a minute of footage on the first drive. That minute must not
/// count as the camera's whole day (it put three of four cameras on the
/// second drive until midnight).
#[test]
fn a_minute_of_footage_does_not_unbalance_the_first_plan() {
    let fx = Fixture::new("first-minute");
    let cams: Vec<_> = (0..4).map(|n| camera(&format!("cam-{n}"))).collect();
    let mut st = fx.state(&cams, true);
    st.check_storage_now(&fx.a).unwrap();
    let now_ms = (OffsetDateTime::now_utc().unix_timestamp_nanos() / 1_000_000) as i64;
    let path = fx.a.join("cam-0").join("one.mkv");
    st.db
        .lock()
        .unwrap()
        .execute(
            "INSERT INTO segments(camera_id, start_ts, end_ts, path, size_bytes) \
             VALUES('cam-0', ?1, ?2, ?3, 2000000)",
            rusqlite::params![now_ms - 60_000, now_ms, path.to_string_lossy()],
        )
        .unwrap();
    let plan = st
        .pool_check()
        .unwrap()
        .run(|_| true, &st.storage)
        .plan
        .expect("the first plan");
    let on_b = plan.values().filter(|root| **root == fx.b).count();
    assert_eq!((plan.len(), on_b), (4, 2), "{plan:?}");
}

#[test]
fn a_camera_s_day_is_scaled_up_only_while_it_is_new() {
    let fx = Fixture::new("rates");
    let st = fx.state(&[], true);
    let conn = st.db.lock().unwrap();
    const HOUR: i64 = 3_600_000;
    let now = 100 * 24 * HOUR;
    let add = |cam: &str, hours_ago: i64, bytes: i64| {
        conn.execute(
            "INSERT INTO segments(camera_id, start_ts, end_ts, path, size_bytes) \
             VALUES(?1, ?2, ?2, ?1 || ?2, ?3)",
            rusqlite::params![cam, now - hours_ago * HOUR, bytes],
        )
        .unwrap();
    };
    add("new", 6, 100);
    // Records events only, for weeks: today's one clip is its day.
    add("events", 500, 100);
    add("events", 6, 100);
    let rates = camera_bytes_per_day(&conn, now);
    assert_eq!((rates["new"], rates["events"]), (400, 100));
}
