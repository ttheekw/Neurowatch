use super::*;
use crate::config::AppConfig;
use crate::license::testing as licenses;
use crate::pipeline::hwaccel::HwAccelKind;

const DAY: i64 = 24 * 60 * 60;
const HOUR: Duration = Duration::from_secs(60 * 60);
const DAY_RAN: Duration = Duration::from_secs(24 * 60 * 60);

/// A recorder with `count` cameras (unreachable addresses, all supervised)
/// and the Free tier, verifying with the test key.
struct Recorder {
    state: Arc<RwLock<AppState>>,
    dir: std::path::PathBuf,
}

impl Recorder {
    async fn new(name: &str, count: usize) -> Self {
        let dir = licenses::temp_dir(name);
        let mut state = AppState::with_database(
            AppConfig::default(),
            dir.join("config.json"),
            HwAccelKind::Software,
            crate::db::connection::open_in_memory().unwrap(),
        );
        state.license = licenses::state(&dir);
        let recorder = Self {
            state: Arc::new(RwLock::new(state)),
            dir,
        };
        recorder.add(0..count).await;
        recorder
    }

    async fn add(&self, numbers: std::ops::Range<usize>) {
        let mut st = self.state.write().await;
        for n in numbers {
            let id = format!("cam-{n:03}");
            let mut camera = CameraConfig::new(&id, "file:///nowhere.invalid/none.mkv");
            camera.id = id;
            st.spawn_supervisor(&camera);
            st.config.cameras.push(camera);
        }
    }

    async fn install(&self, token: &str) {
        self.state.write().await.use_license(token).unwrap();
    }

    /// Start again from what is on disk, as after a restart.
    async fn restart(&self) {
        let license = licenses::state(&self.dir);
        self.state.write().await.set_license(license);
    }

    async fn check(&self, now: i64, ran: Duration) -> Option<Step> {
        check(&self.state, now, ran).await
    }

    /// (running, held, supervised)
    async fn counts(&self) -> (usize, usize, usize) {
        let st = self.state.read().await;
        let supervised = st.supervisor_states();
        (
            st.config.cameras.len(),
            st.config.cameras_over_limit.len(),
            st.config
                .cameras
                .iter()
                .chain(&st.config.cameras_over_limit)
                .filter(|c| supervised.contains_key(&c.id))
                .count(),
        )
    }

    /// Run through the whole grace, from the first warning.
    async fn grace(&self, now: i64) -> Vec<Step> {
        let mut steps = Vec::new();
        for day in 0..=14 {
            steps.extend(self.check(now + day * DAY, DAY_RAN).await);
        }
        steps
    }
}

impl Drop for Recorder {
    fn drop(&mut self) {
        if let Ok(mut st) = self.state.try_write() {
            st.stop_all();
        }
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// A trial of `tier` that ends in 30 days, and its end.
fn trial(tier: u32) -> (String, i64) {
    let end = crate::license::now_epoch() + 30 * DAY;
    (licenses::trial_token(tier, end), end)
}

#[tokio::test]
async fn after_a_trial_and_14_running_days_the_cameras_over_16_stop_and_a_license_starts_them() {
    let recorder = Recorder::new("trial-stop", 10).await;
    let (token, end) = trial(64);
    recorder.install(&token).await;
    recorder.add(10..40).await;

    assert_eq!(recorder.check(end - 1, HOUR).await, None, "still running");
    let mut events = recorder.state.read().await.events.subscribe();
    let steps = recorder.grace(end).await;
    assert!(
        matches!(&steps[..], [Step::Ended(a), Step::Reminder(b), Step::Stop(c)]
            if a.cameras.len() == 24 && b.cameras == a.cameras && *c == a.cameras
                && a.stops_at == end + 14 * DAY),
        "{steps:?}"
    );
    assert_eq!(recorder.counts().await, (16, 24, 16));
    // Told each time, through the alerts.
    let told = events.try_recv().unwrap().event;
    assert_eq!(told.kind, EventKind::RecordingWarning);
    assert!(told
        .detail
        .unwrap()
        .contains("24 cameras over your camera limit"));

    // Removing the license, or a restart, undoes nothing.
    recorder.state.write().await.license.remove().unwrap();
    recorder.restart().await;
    assert_eq!(recorder.counts().await, (16, 24, 16));
    let saved = AppConfig::load_or_default(&recorder.dir.join("config.json")).unwrap();
    assert_eq!(saved.cameras.len(), 16);
    assert_eq!(saved.cameras_over_limit.len(), 24);

    // A license for them all: every camera runs, and the trial is forgotten.
    recorder.install(&licenses::token(64)).await;
    assert_eq!(recorder.counts().await, (40, 0, 40));
    assert!(!recorder.dir.join(TRIAL_FILE).exists());
    assert!(recorder.grace(end + 100 * DAY).await.is_empty());
    assert_eq!(recorder.counts().await, (40, 0, 40));
}

#[tokio::test]
async fn nothing_without_a_trial_ever_stops_a_camera() {
    let later = crate::license::now_epoch() + 5000 * DAY;
    // Always had more than 16 (NeuroWatch Unlimited), no license.
    let unlimited = Recorder::new("trial-none", 40).await;
    assert!(unlimited.grace(later).await.is_empty());
    assert_eq!(unlimited.counts().await, (40, 0, 40));

    // A paid license, then its file missing, damaged or removed.
    let paid = Recorder::new("trial-paid", 40).await;
    paid.install(&licenses::token(64)).await;
    assert!(paid.grace(later).await.is_empty());
    for name in [super::super::LICENSE_FILE, super::super::LAST_GOOD_FILE] {
        std::fs::write(paid.dir.join(name), "damaged").unwrap();
    }
    paid.restart().await;
    assert_eq!(paid.state.read().await.license.camera_limit(), 16);
    assert!(paid.grace(later).await.is_empty());
    paid.state.write().await.license.remove().unwrap();
    assert!(paid.grace(later).await.is_empty());
    assert_eq!(paid.counts().await, (40, 0, 40));

    // An ended trial whose record is gone or damaged.
    let ended = Recorder::new("trial-no-record", 40).await;
    std::fs::write(
        ended.dir.join(super::super::LICENSE_FILE),
        licenses::trial_token(64, 1_000_000),
    )
    .unwrap();
    std::fs::write(ended.dir.join(TRIAL_FILE), "{").unwrap();
    ended.restart().await;
    assert!(ended.grace(later).await.is_empty());
    assert_eq!(ended.counts().await, (40, 0, 40));
}

#[tokio::test]
async fn before_the_license_is_read_nothing_is_decided() {
    let recorder = Recorder::new("trial-unread", 40).await;
    recorder.state.write().await.license = crate::license::LicenseState::unloaded();
    let later = crate::license::now_epoch() + 5000 * DAY;
    assert!(recorder.grace(later).await.is_empty());
}

#[tokio::test]
async fn cameras_from_before_the_first_trial_never_stop() {
    let recorder = Recorder::new("trial-had", 20).await;
    let (first, end) = trial(32);
    recorder.install(&first).await;
    recorder.add(20..30).await;
    // A second trial does not count the first one's cameras as had.
    let (second, _) = trial(64);
    recorder.install(&second).await;
    let steps = recorder.grace(end + DAY).await;
    let Some(Step::Stop(stopped)) = steps.last() else {
        panic!("{steps:?}");
    };
    assert_eq!(stopped.len(), 10);
    assert!(stopped.iter().all(|id| id.as_str() >= "cam-020"));
    assert_eq!(recorder.counts().await, (20, 10, 20));
}

#[tokio::test]
async fn a_smaller_license_bought_after_a_trial_is_the_limit_once_the_grace_is_over() {
    let recorder = Recorder::new("trial-smaller", 0).await;
    let (token, end) = trial(256);
    recorder.install(&token).await;
    recorder.add(0..40).await;
    recorder.install(&licenses::token(32)).await;
    assert_eq!(recorder.counts().await, (40, 0, 40), "not at once");
    // Its file damaged since: the limit it gave is remembered.
    for name in [super::super::LICENSE_FILE, super::super::LAST_GOOD_FILE] {
        std::fs::write(recorder.dir.join(name), "damaged").unwrap();
    }
    recorder.restart().await;
    recorder.grace(end).await;
    assert_eq!(recorder.counts().await, (32, 8, 32));
}

#[tokio::test]
async fn only_running_time_counts_and_a_clock_set_right_starts_over() {
    let recorder = Recorder::new("trial-clock", 0).await;
    let (token, end) = trial(64);
    recorder.install(&token).await;
    recorder.add(0..20).await;
    // The clock jumps ten years ahead: a warning, not a stop.
    let wrong = end + 3650 * DAY;
    assert!(matches!(
        recorder.check(wrong, HOUR).await,
        Some(Step::Ended(_))
    ));
    assert_eq!(recorder.check(wrong + 100 * DAY, HOUR).await, None);
    recorder.restart().await;
    for _ in 0..10 {
        assert_eq!(recorder.check(wrong + 200 * DAY, DAY_RAN).await, None);
    }
    // Set right: the trial goes on, and its end gets the whole grace.
    assert_eq!(recorder.check(end - DAY, DAY_RAN).await, None);
    assert!(recorder.state.read().await.license_status()["trial_stop"].is_null());
    assert!(
        matches!(recorder.check(end, DAY_RAN).await, Some(Step::Ended(p))
        if p.stops_at == end + 14 * DAY)
    );
    assert_eq!(recorder.check(end + DAY, DAY_RAN).await, None);
    assert_eq!(recorder.counts().await, (20, 0, 20));
}

#[tokio::test]
async fn cameras_removed_in_time_leave_nothing_to_stop() {
    let recorder = Recorder::new("trial-removed", 0).await;
    let (token, end) = trial(64);
    recorder.install(&token).await;
    recorder.add(0..20).await;
    assert!(recorder.check(end, HOUR).await.is_some());
    recorder.state.write().await.config.cameras.truncate(16);
    assert!(recorder.grace(end).await.is_empty());
}

#[test]
fn the_status_names_the_cameras_and_the_day() {
    let cameras: Vec<_> = (0..18)
        .map(|n| CameraConfig::new(format!("Gate {n}"), "rtsp://192.0.2.1/a"))
        .collect();
    let record = TrialRecord::installed(None, 1_800_662_400, &[], 0);
    assert_eq!(record.pending_at(&cameras, 16, 1_800_662_399), None);
    let pending = record.pending_at(&cameras, 16, 1_800_662_400).unwrap();
    assert_eq!(pending.cameras.len(), 2);
    let text = message(&Step::Ended(pending));
    assert!(
        text.contains("2 cameras over your camera limit will stop"),
        "{text}"
    );
    assert!(text.contains(" Feb "), "{text}");
}
