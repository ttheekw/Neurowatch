//! Which cameras the Motion and Smart views single out: those with activity now
//! or within the inactivity window, from the events NeuroWatch raises.
//!
//! - Motion View: [`EventKind::Motion`].
//! - Smart View (zooms in on them): motion, object detection ([`EventKind::Object`]) and the
//!   cameras' analytics ([`EventKind::Intrusion`], [`EventKind::LineCrossing`]).
//! - Stitched View shows every included camera and does not ask.
//!
//! An event that started and has not ended counts as activity while it
//! lasts, for at most [`MAX_ONGOING`], so an end that never arrives cannot
//! keep a camera on screen for ever. After its end (or its last update) a
//! camera stays for the inactivity window.
//!
//! The tracker itself is pure: the time is passed in (milliseconds on any
//! steady clock), so it is tested without waiting. [`follow`] feeds it
//! from the event hub's broadcast; reading that never slows the hub (a
//! tracker that falls behind skips what it missed).

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use nw_core::event::{EventKind, EventNotice, EventPhase};
use tokio::sync::broadcast;
use tokio_util::sync::CancellationToken;

use super::config::{DEFAULT_INACTIVITY_SECS, MAX_INACTIVITY_SECS};
use super::urls::ViewKind;

/// Longest an event that never ended counts as going on.
pub const MAX_ONGOING: Duration = Duration::from_secs(10 * 60);
/// The longest inactivity window the settings allow.
const MAX_WINDOW: Duration = Duration::from_secs(MAX_INACTIVITY_SECS as u64);
/// Most events held open per camera and view; the oldest give way.
const MAX_OPEN: usize = 64;

/// Whether `kind` brings a camera into the Motion View.
pub fn counts_for_motion(kind: EventKind) -> bool {
    kind == EventKind::Motion
}

/// Whether `kind` brings a camera into the Smart View.
pub fn counts_for_smart(kind: EventKind) -> bool {
    matches!(
        kind,
        EventKind::Motion | EventKind::Object | EventKind::Intrusion | EventKind::LineCrossing
    )
}

/// One camera's activity for one view.
#[derive(Debug, Clone, Default)]
struct Span {
    /// Events going on: event id → when the tracker first saw it.
    open: HashMap<i64, i64>,
    /// When activity last ended or was last seen.
    last_ms: Option<i64>,
}

impl Span {
    fn observe(&mut self, id: i64, ended: bool, now_ms: i64) {
        self.last_ms = Some(self.last_ms.map_or(now_ms, |last| last.max(now_ms)));
        if ended {
            self.open.remove(&id);
            return;
        }
        self.open.entry(id).or_insert(now_ms);
        while self.open.len() > MAX_OPEN {
            let oldest = self
                .open
                .iter()
                .min_by_key(|(_, since)| **since)
                .map(|(id, _)| *id);
            match oldest {
                Some(oldest) => {
                    self.open.remove(&oldest);
                }
                None => break,
            }
        }
    }

    fn active(&self, now_ms: i64, window_ms: i64, max_ongoing_ms: i64) -> bool {
        let ongoing = self
            .open
            .values()
            .any(|since| now_ms.saturating_sub(*since) < max_ongoing_ms);
        ongoing
            || self
                .last_ms
                .is_some_and(|last| now_ms.saturating_sub(last) <= window_ms)
    }

    /// Forget what can no longer make the camera active.
    fn prune(&mut self, now_ms: i64, window_ms: i64, max_ongoing_ms: i64) {
        self.open
            .retain(|_, since| now_ms.saturating_sub(*since) < max_ongoing_ms);
        if self
            .last_ms
            .is_some_and(|last| now_ms.saturating_sub(last) > window_ms)
        {
            self.last_ms = None;
        }
    }

    fn is_empty(&self) -> bool {
        self.open.is_empty() && self.last_ms.is_none()
    }
}

#[derive(Debug, Clone, Default)]
struct CamActivity {
    motion: Span,
    smart: Span,
}

/// Each camera's recent activity.
#[derive(Debug, Clone)]
pub struct ActivityTracker {
    window_ms: i64,
    max_ongoing_ms: i64,
    cams: HashMap<String, CamActivity>,
}

fn millis(duration: Duration) -> i64 {
    i64::try_from(duration.as_millis()).unwrap_or(i64::MAX)
}

impl Default for ActivityTracker {
    fn default() -> Self {
        Self::new(Duration::from_secs(u64::from(DEFAULT_INACTIVITY_SECS)))
    }
}

impl ActivityTracker {
    /// A tracker keeping cameras `window` after their last activity.
    pub fn new(window: Duration) -> Self {
        Self {
            window_ms: millis(window),
            max_ongoing_ms: millis(MAX_ONGOING),
            cams: HashMap::new(),
        }
    }

    /// With another cap on events that never end (tests).
    #[cfg(test)]
    pub fn with_max_ongoing(mut self, max_ongoing: Duration) -> Self {
        self.max_ongoing_ms = millis(max_ongoing);
        self
    }

    /// The inactivity window from now on (the settings changed).
    pub fn set_window(&mut self, window: Duration) {
        self.window_ms = millis(window);
    }

    pub fn window(&self) -> Duration {
        Duration::from_millis(u64::try_from(self.window_ms).unwrap_or(0))
    }

    /// Take in one event notice seen at `now_ms`. Events of the whole node
    /// and kinds no view shows are ignored.
    pub fn observe(&mut self, notice: &EventNotice, now_ms: i64) {
        let event = &notice.event;
        let Some(camera_id) = event.camera_id.as_deref() else {
            return;
        };
        let motion = counts_for_motion(event.kind);
        let smart = counts_for_smart(event.kind);
        if !motion && !smart {
            return;
        }
        let ended = notice.phase == EventPhase::End || event.end_ms.is_some();
        // Bounded: a flood of camera ids that are not configured is
        // forgotten by `prune` as soon as their window is over.
        let cam = self.cams.entry(camera_id.to_owned()).or_default();
        if motion {
            cam.motion.observe(event.id, ended, now_ms);
        }
        if smart {
            cam.smart.observe(event.id, ended, now_ms);
        }
    }

    /// Whether `camera_id` belongs in `view` at `now_ms`. Every camera
    /// belongs in the Stitched View.
    pub fn is_active(&self, view: ViewKind, camera_id: &str, now_ms: i64) -> bool {
        let span = match view {
            ViewKind::Stitched => return true,
            ViewKind::Motion => self.cams.get(camera_id).map(|cam| &cam.motion),
            ViewKind::Smart => self.cams.get(camera_id).map(|cam| &cam.smart),
        };
        span.is_some_and(|span| span.active(now_ms, self.window_ms, self.max_ongoing_ms))
    }

    /// The cameras of `cameras` (in their order) that belong in `view` at
    /// `now_ms`.
    pub fn active<'a, I>(&self, view: ViewKind, cameras: I, now_ms: i64) -> Vec<String>
    where
        I: IntoIterator<Item = &'a str>,
    {
        cameras
            .into_iter()
            .filter(|id| self.is_active(view, id, now_ms))
            .map(str::to_owned)
            .collect()
    }

    /// Forget activity that can no longer show a camera.
    pub fn prune(&mut self, now_ms: i64) {
        self.prune_after(now_ms, self.window());
    }

    /// Forget activity that is over for longer than `window`.
    fn prune_after(&mut self, now_ms: i64, window: Duration) {
        let (window_ms, max_ongoing_ms) = (millis(window), self.max_ongoing_ms);
        self.cams.retain(|_, cam| {
            cam.motion.prune(now_ms, window_ms, max_ongoing_ms);
            cam.smart.prune(now_ms, window_ms, max_ongoing_ms);
            !(cam.motion.is_empty() && cam.smart.is_empty())
        });
    }

    /// Cameras with anything remembered (tests, status).
    pub fn tracked(&self) -> usize {
        self.cams.len()
    }
}

/// A steady millisecond clock for the tracker, starting at 0 when made.
#[derive(Debug, Clone, Copy)]
pub struct Clock {
    origin: Instant,
}

impl Default for Clock {
    fn default() -> Self {
        Self::new()
    }
}

impl Clock {
    pub fn new() -> Self {
        Self {
            origin: Instant::now(),
        }
    }

    pub fn now_ms(&self) -> i64 {
        millis(self.origin.elapsed())
    }
}

/// A tracker shared by the views and its feed.
pub struct SharedActivity {
    tracker: Mutex<ActivityTracker>,
    clock: Clock,
}

impl Default for SharedActivity {
    fn default() -> Self {
        Self::new(ActivityTracker::default())
    }
}

impl SharedActivity {
    pub fn new(tracker: ActivityTracker) -> Self {
        Self {
            tracker: Mutex::new(tracker),
            clock: Clock::new(),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, ActivityTracker> {
        self.tracker.lock().unwrap_or_else(|p| p.into_inner())
    }

    pub fn now_ms(&self) -> i64 {
        self.clock.now_ms()
    }

    pub fn observe(&self, notice: &EventNotice) {
        let now = self.now_ms();
        let mut tracker = self.lock();
        // No view may be watched for months: what is over is forgotten here
        // too. Every stream has its own window: the longest one counts.
        tracker.prune_after(now, MAX_WINDOW);
        tracker.observe(notice, now);
    }

    /// The cameras of `cameras` that belong now in a `view` that keeps them
    /// `window` after their last activity (each stream has its own); forgets
    /// what is over for every stream on the way.
    pub fn active<'a, I>(&self, view: ViewKind, window: Duration, cameras: I) -> Vec<String>
    where
        I: IntoIterator<Item = &'a str>,
    {
        let now = self.now_ms();
        let mut tracker = self.lock();
        tracker.prune_after(now, MAX_WINDOW);
        tracker.set_window(window);
        tracker.active(view, cameras, now)
    }
}

/// Feed `activity` from `notices` (the event hub's broadcast) until `stop`
/// or the hub closes. Never slows the hub: a feed that falls behind skips
/// what it missed.
pub async fn follow(
    mut notices: broadcast::Receiver<EventNotice>,
    activity: Arc<SharedActivity>,
    stop: CancellationToken,
) {
    loop {
        let received = tokio::select! {
            received = notices.recv() => received,
            _ = stop.cancelled() => return,
        };
        match received {
            Ok(notice) => activity.observe(&notice),
            Err(broadcast::error::RecvError::Lagged(missed)) => {
                tracing::debug!(missed, "Restreaming activity feed fell behind the events");
            }
            Err(broadcast::error::RecvError::Closed) => return,
        }
    }
}

#[cfg(test)]
mod tests {
    use nw_core::event::{EventRecord, EventSource};

    use super::*;

    fn notice(id: i64, camera: Option<&str>, kind: EventKind, phase: EventPhase) -> EventNotice {
        let event: EventRecord = serde_json::from_value(serde_json::json!({
            "id": id,
            "camera_id": camera,
            "kind": kind,
            "source": EventSource::Builtin,
            "start_ms": 1_000,
            "end_ms": if phase == EventPhase::End { Some(2_000) } else { None },
        }))
        .unwrap();
        EventNotice {
            seq: u64::try_from(id).unwrap(),
            phase,
            event,
        }
    }

    const CAMERAS: [&str; 3] = ["front", "yard", "garage"];
    const SECOND: i64 = 1_000;

    fn tracker() -> ActivityTracker {
        ActivityTracker::new(Duration::from_secs(30))
    }

    #[test]
    fn the_stitched_view_shows_every_camera_whatever_happens() {
        let tracker = tracker();
        assert_eq!(
            tracker.active(ViewKind::Stitched, CAMERAS, 0),
            ["front", "yard", "garage"]
        );
        // Order is the configuration's; an excluded camera is simply not
        // passed in.
        assert_eq!(
            tracker.active(ViewKind::Stitched, ["garage", "front"], 0),
            ["garage", "front"]
        );
        assert!(tracker.active(ViewKind::Motion, CAMERAS, 0).is_empty());
        assert!(tracker.active(ViewKind::Smart, CAMERAS, 0).is_empty());
    }

    #[test]
    fn motion_shows_a_camera_within_the_window_and_hides_it_after() {
        let mut tracker = tracker();
        let start = 100 * SECOND;
        tracker.observe(
            &notice(1, Some("yard"), EventKind::Motion, EventPhase::Start),
            start,
        );
        assert_eq!(tracker.active(ViewKind::Motion, CAMERAS, start), ["yard"]);
        // Going on: still there long after the window, while it lasts.
        assert_eq!(
            tracker.active(ViewKind::Motion, CAMERAS, start + 120 * SECOND),
            ["yard"]
        );
        let end = start + 130 * SECOND;
        tracker.observe(
            &notice(1, Some("yard"), EventKind::Motion, EventPhase::End),
            end,
        );
        assert!(tracker.is_active(ViewKind::Motion, "yard", end + 30 * SECOND));
        assert!(!tracker.is_active(ViewKind::Motion, "yard", end + 30 * SECOND + 1));
        assert!(tracker
            .active(ViewKind::Motion, CAMERAS, end + 31 * SECOND)
            .is_empty());
        // Motion counts for the Smart View too.
        assert!(tracker.is_active(ViewKind::Smart, "yard", end + 30 * SECOND));
    }

    #[test]
    fn an_event_that_never_ends_counts_for_ten_minutes_at_most() {
        let mut tracker = tracker();
        tracker.observe(
            &notice(7, Some("front"), EventKind::Motion, EventPhase::Start),
            0,
        );
        let cap = millis(MAX_ONGOING);
        assert!(tracker.is_active(ViewKind::Motion, "front", cap - 1));
        // Then only the window after it was last seen... which is long over.
        assert!(!tracker.is_active(ViewKind::Motion, "front", cap));
        tracker.prune(cap);
        assert_eq!(tracker.tracked(), 0, "forgotten");
        // A short cap for the test clock works the same way.
        let mut short =
            ActivityTracker::new(Duration::from_secs(30)).with_max_ongoing(Duration::from_secs(5));
        short.observe(
            &notice(8, Some("front"), EventKind::Motion, EventPhase::Start),
            0,
        );
        assert!(short.is_active(ViewKind::Motion, "front", 4 * SECOND));
        // Seen at 0: the window keeps it to 30 s, the cap no longer matters.
        assert!(short.is_active(ViewKind::Motion, "front", 30 * SECOND));
        assert!(!short.is_active(ViewKind::Motion, "front", 31 * SECOND));
    }

    #[test]
    fn updates_keep_an_event_alive_and_its_end_starts_the_window() {
        let mut tracker = tracker();
        tracker.observe(
            &notice(3, Some("garage"), EventKind::Motion, EventPhase::Start),
            0,
        );
        tracker.observe(
            &notice(3, Some("garage"), EventKind::Motion, EventPhase::Update),
            50 * SECOND,
        );
        tracker.observe(
            &notice(3, Some("garage"), EventKind::Motion, EventPhase::End),
            60 * SECOND,
        );
        assert!(tracker.is_active(ViewKind::Motion, "garage", 89 * SECOND));
        assert!(!tracker.is_active(ViewKind::Motion, "garage", 91 * SECOND));
        // An end that arrives alone (its start was missed) still shows the
        // camera for the window.
        tracker.observe(
            &notice(4, Some("front"), EventKind::Motion, EventPhase::End),
            100 * SECOND,
        );
        assert!(tracker.is_active(ViewKind::Motion, "front", 120 * SECOND));
    }

    #[test]
    fn object_events_count_for_smart_only() {
        let mut tracker = tracker();
        tracker.observe(
            &notice(1, Some("front"), EventKind::Object, EventPhase::Start),
            0,
        );
        assert!(tracker.active(ViewKind::Motion, CAMERAS, 0).is_empty());
        assert_eq!(tracker.active(ViewKind::Smart, CAMERAS, 0), ["front"]);
    }

    #[test]
    fn smart_counts_motion_objects_and_analytics_but_not_tamper() {
        for (kind, counts) in [
            (EventKind::Motion, true),
            (EventKind::Object, true),
            (EventKind::Intrusion, true),
            (EventKind::LineCrossing, true),
            (EventKind::Tamper, false),
            (EventKind::DigitalInput, false),
            (EventKind::CameraOffline, false),
            (EventKind::CameraEvent, false),
        ] {
            let mut tracker = tracker();
            tracker.observe(&notice(1, Some("yard"), kind, EventPhase::Start), 0);
            assert_eq!(
                tracker.is_active(ViewKind::Smart, "yard", 0),
                counts,
                "{kind:?}"
            );
            assert_eq!(
                tracker.is_active(ViewKind::Motion, "yard", 0),
                kind == EventKind::Motion,
                "{kind:?}"
            );
            assert_eq!(counts_for_smart(kind), counts);
        }
    }

    #[test]
    fn node_events_and_unknown_cameras_change_nothing() {
        let mut tracker = tracker();
        tracker.observe(&notice(1, None, EventKind::Motion, EventPhase::Start), 0);
        assert_eq!(tracker.tracked(), 0);
        tracker.observe(
            &notice(2, Some("gone"), EventKind::Motion, EventPhase::End),
            0,
        );
        assert!(tracker.active(ViewKind::Motion, CAMERAS, 0).is_empty());
        tracker.prune(31 * SECOND);
        assert_eq!(tracker.tracked(), 0);
    }

    #[test]
    fn a_shorter_window_applies_at_once() {
        let mut tracker = tracker();
        tracker.observe(
            &notice(1, Some("yard"), EventKind::Motion, EventPhase::End),
            0,
        );
        assert!(tracker.is_active(ViewKind::Motion, "yard", 20 * SECOND));
        tracker.set_window(Duration::from_secs(10));
        assert_eq!(tracker.window(), Duration::from_secs(10));
        assert!(!tracker.is_active(ViewKind::Motion, "yard", 20 * SECOND));
    }

    #[test]
    fn a_flood_of_open_events_is_bounded() {
        let mut tracker = tracker();
        for id in 0..1_000 {
            tracker.observe(
                &notice(id, Some("yard"), EventKind::Motion, EventPhase::Start),
                id,
            );
        }
        let cam = tracker.cams.get("yard").unwrap();
        assert_eq!(cam.motion.open.len(), MAX_OPEN);
        assert!(cam.motion.open.contains_key(&999), "the newest are kept");
    }

    #[tokio::test]
    async fn the_feed_follows_the_event_hub() {
        use crate::events::{EventHub, NewEvent};
        let db = crate::db::connection::open_in_memory().unwrap();
        let hub = EventHub::new(Arc::new(std::sync::Mutex::new(db)));
        let activity = Arc::new(SharedActivity::default());
        let stop = CancellationToken::new();
        let feed = tokio::spawn(follow(hub.subscribe(), Arc::clone(&activity), stop.clone()));
        let started = hub.start(NewEvent::new(
            Some("yard".into()),
            EventKind::Object,
            EventSource::Plugin,
        ));
        let window = Duration::from_secs(30);
        let mut seen = false;
        for _ in 0..100 {
            if activity.active(ViewKind::Smart, window, CAMERAS) == ["yard"] {
                seen = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(seen, "the object event reached the tracker");
        assert!(activity
            .active(ViewKind::Motion, window, CAMERAS)
            .is_empty());
        hub.end(started.id);
        stop.cancel();
        tokio::time::timeout(Duration::from_secs(2), feed)
            .await
            .unwrap()
            .unwrap();
    }

    #[test]
    fn activity_is_forgotten_even_when_nobody_watches_a_view() {
        let long_ago = -(millis(MAX_ONGOING) + millis(MAX_WINDOW) + 1);
        let shared = SharedActivity::default();
        for n in 0..500 {
            let gone = format!("gone{n}");
            shared.lock().observe(
                &notice(n, Some(&gone), EventKind::Motion, EventPhase::Start),
                long_ago,
            );
        }
        assert_eq!(shared.lock().tracked(), 500);
        shared.observe(&notice(
            501,
            Some("front"),
            EventKind::Motion,
            EventPhase::Start,
        ));
        assert_eq!(shared.lock().tracked(), 1);
    }
}
