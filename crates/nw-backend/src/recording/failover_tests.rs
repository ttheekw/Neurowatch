//! Recording storage failover inside `AppState` (`recording::failover`):
//! where recordings go, switching over and back, no restart loop, and
//! nothing changed without a failover folder.
use super::*;
use crate::config::AppConfig;
use crate::pipeline::hwaccel::HwAccelKind;
use crate::recording::failover::Judged;
use crate::storage_guard::{Readiness, MARKER_FILE};

struct Fixture {
    dir: PathBuf,
    main: PathBuf,
    spare: PathBuf,
}

impl Fixture {
    fn new(name: &str) -> Self {
        let dir = std::env::temp_dir().join(format!(
            "nw-failover-{name}-{}",
            uuid::Uuid::new_v4().simple()
        ));
        let (main, spare) = (dir.join("main"), dir.join("spare"));
        Self { dir, main, spare }
    }

    fn state(&self, cam: &CameraConfig, failover: bool) -> AppState {
        let mut cfg = AppConfig::default();
        cfg.recording.storage_path = self.main.to_string_lossy().into_owned();
        cfg.recording.failover_path = failover.then(|| self.spare.to_string_lossy().into_owned());
        cfg.cameras.push(cam.clone());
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

/// The main location's drive is unplugged: an empty folder without its marker.
fn unplug(st: &AppState, root: &Path) {
    std::fs::remove_dir_all(root).unwrap();
    std::fs::create_dir_all(root).unwrap();
    st.storage.set(
        root,
        Readiness::Missing(format!("{} is not there", root.display())),
    );
}

#[test]
fn without_a_failover_folder_nothing_changes() {
    let fx = Fixture::new("off");
    let cam = camera("cam-off");
    let mut st = fx.state(&cam, false);
    assert_eq!(st.failover_root(), None);
    assert!(crate::recording::failover::plan(&st).is_none());
    let dir = fx.main.join(&cam.id).join("2026-12-11");
    assert_eq!(st.prepare_recording_dir(&fx.main, &dir), Ok(dir.clone()));
    // A missing location is refused with the guard's reason, as before.
    unplug(&st, &fx.main);
    assert_eq!(
        st.prepare_recording_dir(&fx.main, &dir),
        Err(format!("{} is not there", fx.main.display()))
    );
    assert!(!st.location_ready(&fx.main));
    assert!(st.apply_failover_check(None).is_empty());
    assert!(!fx.spare.exists());
}

#[tokio::test]
async fn a_missing_location_records_to_the_failover_folder_without_a_restart_loop() {
    let _ = gstreamer::init();
    let fx = Fixture::new("missing");
    let cam = camera("cam-missing");
    let mut st = fx.state(&cam, true);
    st.restart_ingest(&cam);
    assert!(recording_dir(&st, &cam).starts_with(&fx.main));
    assert!(!fx.spare.exists(), "nothing written there while not needed");

    st.stop_supervisor(&cam.id);
    unplug(&st, &fx.main);
    st.restart_ingest(&cam);
    let dir = recording_dir(&st, &cam);
    assert!(dir.starts_with(fx.spare.join(&cam.id)), "{}", dir.display());
    assert!(dir.is_dir() && fx.spare.join(MARKER_FILE).is_file());
    assert!(st.storage_blocked(&cam.id).is_none());
    assert!(st.failover.is_active(&fx.main));
    assert_eq!(
        std::fs::read_dir(&fx.main).unwrap().count(),
        0,
        "nothing on the empty mount point"
    );

    // The 1 s policy pass leaves the running recording alone.
    assert!(st.location_ready(&fx.main));
    let mut stopped = st.ingest[&cam.id].stop_tx.subscribe();
    for _ in 0..3 {
        st.reconcile_recording_policies();
    }
    assert!(!*stopped.borrow_and_update(), "not restarted");
    assert!(recording_dir(&st, &cam).starts_with(&fx.spare));
    st.stop_supervisor(&cam.id);
}

#[tokio::test]
async fn a_recording_under_way_moves_over_and_comes_back() {
    let _ = gstreamer::init();
    let fx = Fixture::new("move");
    let mut cam = camera("cam-move");
    cam.recording.local.enabled = false;
    let mut st = fx.state(&cam, true);
    st.config.recording.local_all_cameras = true;
    st.restart_ingest(&cam);
    assert!(recording_dir(&st, &cam).starts_with(&fx.main));
    // Claim the failover folder (as `config.set` does).
    st.check_storage_now(&fx.spare).unwrap();

    // The periodic check finds the location full: over.
    let full = Judged {
        failover: Ok(()),
        locations: vec![(
            fx.main.clone(),
            Err("its drive is full (12 MB free)".into()),
        )],
    };
    assert_eq!(st.apply_failover_check(Some(&full)), vec![fx.main.clone()]);
    st.restart_ingest(&cam);
    assert!(recording_dir(&st, &cam).starts_with(fx.spare.join(&cam.id)));
    let (_, active) = st.failover.active().next().unwrap();
    assert!(active.reason.contains("full"));

    // Good again, but too soon: stays.
    let good = Judged {
        failover: Ok(()),
        locations: vec![(fx.main.clone(), Ok(()))],
    };
    assert!(st.apply_failover_check(Some(&good)).is_empty());
    assert!(st.failover.is_active(&fx.main));
    // The failover folder fails while the location is fine: back now.
    let spare_gone = Judged {
        failover: Err("gone".into()),
        locations: vec![(fx.main.clone(), Ok(()))],
    };
    assert_eq!(
        st.apply_failover_check(Some(&spare_gone)),
        vec![fx.main.clone()]
    );
    st.restart_ingest(&cam);
    assert!(recording_dir(&st, &cam).starts_with(fx.main.join(&cam.id)));

    // A check that began before failover was turned off switches nothing on.
    st.config.recording.failover_path = None;
    assert!(st.apply_failover_check(Some(&full)).is_empty());
    assert!(st.failover.active().next().is_none());
    st.stop_supervisor(&cam.id);
}

#[tokio::test]
async fn both_folders_missing_blocks_as_before_and_writes_nowhere() {
    let _ = gstreamer::init();
    let fx = Fixture::new("both");
    let cam = camera("cam-both");
    let mut st = fx.state(&cam, true);
    st.check_storage_now(&fx.spare).unwrap();
    st.restart_ingest(&cam);
    st.stop_supervisor(&cam.id);
    unplug(&st, &fx.main);
    unplug(&st, &fx.spare);
    st.restart_ingest(&cam);
    let blocked = st.storage_blocked(&cam.id).unwrap().to_owned();
    assert!(
        blocked.contains("failover folder cannot be used either"),
        "{blocked}"
    );
    assert!(!st.failover.is_active(&fx.main));
    assert_eq!(std::fs::read_dir(&fx.spare).unwrap().count(), 0);
    assert!(!st.location_ready(&fx.main));
    st.stop_supervisor(&cam.id);
}

#[test]
fn config_set_checks_claims_and_turns_off_the_failover_folder() {
    let fx = Fixture::new("config");
    let cam = camera("cam-config");
    let mut st = fx.state(&cam, false);
    let set = |st: &mut AppState, path: serde_json::Value| {
        st.update_config_settings(&serde_json::json!({"recording": {"failover_path": path}}))
    };
    let inside = fx.main.join("spare").to_string_lossy().into_owned();
    let error = set(&mut st, inside.into()).unwrap_err().to_string();
    assert!(error.contains("outside the recording folder"), "{error}");
    let error = set(&mut st, "relative/spare".into())
        .unwrap_err()
        .to_string();
    assert!(error.contains("full path"), "{error}");
    assert_eq!(st.config.recording.failover_path, None, "nothing changed");

    set(&mut st, fx.spare.to_string_lossy().into_owned().into()).unwrap();
    assert_eq!(st.failover_root(), Some(fx.spare.clone()));
    assert!(fx.spare.join(MARKER_FILE).is_file(), "marked at once");
    assert!(st
        .config
        .recording
        .storage_ids
        .contains_key(&fx.spare.to_string_lossy().into_owned()));
    let saved = AppConfig::load_or_default(&st.config_path).unwrap();
    assert_eq!(
        saved.recording.failover_path.as_deref(),
        Some(fx.spare.to_string_lossy().as_ref())
    );
    // Moving the recording folder into the failover folder is refused.
    let into = fx.spare.join("rec").to_string_lossy().into_owned();
    assert!(st
        .update_config_settings(&serde_json::json!({"recording": {"storage_path": into}}))
        .is_err());
    // Saving other settings with the same value re-checks nothing.
    std::fs::remove_file(fx.spare.join(MARKER_FILE)).unwrap();
    set(&mut st, fx.spare.to_string_lossy().into_owned().into()).unwrap();

    set(&mut st, "".into()).unwrap();
    assert_eq!(st.config.recording.failover_path, None);
    assert_eq!(st.failover_root(), None);
    set(&mut st, serde_json::Value::Null).unwrap();
    assert_eq!(st.config.recording.failover_path, None);
}

#[test]
fn an_older_config_loads_with_failover_off_and_round_trips() {
    // The config a real 0.2.1 recorder wrote (core test R7's fixture).
    let old: AppConfig = serde_json::from_str(include_str!(
        "../../../../tests/core/fixtures/v0.2.1/config.json"
    ))
    .unwrap();
    assert_eq!(old.recording.failover_path, None);
    let written = serde_json::to_value(&old).unwrap();
    assert!(
        written["recording"].get("failover_path").is_none(),
        "not written while off"
    );
    let mut new = old.clone();
    new.recording.failover_path = Some("/spare".into());
    let written = serde_json::to_value(&new).unwrap();
    assert_eq!(written["recording"]["failover_path"], "/spare");
}

#[test]
fn a_failover_folder_overlapping_a_location_or_the_archive_is_not_used() {
    let fx = Fixture::new("overlap");
    let mut cam = camera("cam-overlap");
    cam.recording.local.storage_path = Some(fx.spare.join("own").to_string_lossy().into_owned());
    let st = fx.state(&cam, true);
    assert_eq!(st.failover_root(), None, "a camera's own folder inside it");

    let cam = camera("cam-archive");
    let mut st = fx.state(&cam, true);
    assert_eq!(st.failover_root(), Some(fx.spare.clone()));
    st.config.recording.archive.enabled = true;
    st.config.recording.archive.path = fx.spare.to_string_lossy().into_owned();
    assert_eq!(st.failover_root(), None, "the archive folder");
}
