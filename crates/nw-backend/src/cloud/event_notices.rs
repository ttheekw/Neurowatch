//! Email alerts, recorder side: tell NeuroWatch Cloud which events happened,
//! but only the ones an email rule there asks for, and only their basics.
//!
//! * **Demand.** The cloud says what it wants (`event_notice_demand`: kinds
//!   per camera, kinds for any camera, kinds for the whole recorder, and the
//!   smallest gap between repeats). No demand means no notice at all.
//! * **Notices.** Every event on the [`EventHub`] goes through the same
//!   [`DetectionWatch`] as the recorder's own alerts: an event counts once,
//!   when it starts (or when a detection is upgraded to an alert); a plugin
//!   detection never counts. What the demand wants and the gap allows goes
//!   into the bounded [`Outbox`]; a sender task posts batches of at most 50,
//!   at most one a second (`event_notices`). Kind, camera id, start time and
//!   event id are all that leave: no picture, detail, topic or box. Never
//!   sent: `backend_started` and `bookmark`.
//! * **Missed events.** The cloud's `through_id` is kept beside the link
//!   (`event_notice_cursor`). After a start or a reconnect, events stored
//!   after it, started within 24 hours, matching the demand (500 at most),
//!   are sent as `live: false`, so the cloud learns what happened while the
//!   link was down. With no cursor the recorder starts from now.
//!
//! Nothing here blocks a producer: the hub's broadcast receiver is drained by
//! one task that only routes (a lagged receiver is logged and goes on), SQLite
//! is read on the blocking pool, and the network is the sender task's alone.
//! Locks (`Outbox`) are never held across an await.

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use nw_core::event::{EventKind, EventNotice};
use tokio::sync::{broadcast, watch, Notify, RwLock};

use super::link::event_notices::{
    EventNoticeDemand, EventNoticeOut, EVENT_NOTICE_DEMAND_WAIT, MAX_NOTICES_PER_REQUEST,
};
use super::link::{self, CloudError, CloudNode, LinkPhase};
use crate::alerts::DetectionWatch;
use crate::app_state::AppState;

/// Notices waiting to be sent; the oldest are dropped past this.
pub const QUEUE_LIMIT: usize = 256;
/// Most missed events sent after a reconnect.
pub const MISSED_LIMIT: usize = 500;
/// How far back a missed event may be.
pub const MISSED_WINDOW_MS: i64 = 24 * 60 * 60 * 1000;
/// Requests with notices are at least this far apart.
const SEND_SPACING: Duration = Duration::from_secs(1);
/// A failed send is retried after this.
const SEND_RETRY: Duration = Duration::from_secs(5);
/// A demand pull that came back at once is not repeated sooner than this.
const DEMAND_MIN_CYCLE: Duration = Duration::from_secs(2);
/// A cloud without the operation is asked again this rarely.
const UNSUPPORTED_RETRY: Duration = Duration::from_secs(300);
/// Most (camera, kind) gaps remembered.
const MAX_GAPS: usize = 4096;
/// How often the camera-id map is refreshed from the config.
const CAMERAS_STALE: Duration = Duration::from_secs(5);

/// What repeats are counted by: the camera (or none), the kind, and for a
/// plugin's events the plugin and its label (two classes are two emails).
type Gap = (Option<String>, EventKind, Option<String>, Option<String>);

/// Routes hub notices to [`EventNoticeOut`]s: the alert rules' started-phase
/// logic, then the demand, then the gap per (camera, kind).
#[derive(Debug, Default)]
pub struct Router {
    watch: DetectionWatch,
    last: HashMap<Gap, Instant>,
}

impl Router {
    /// Whether a notice needs more than the watch's bookkeeping: it is an
    /// alert that starts now, and something is asked for.
    pub fn routed(&mut self, notice: &EventNotice, demand: &EventNoticeDemand) -> bool {
        // Always, so the detection set stays right even while nothing is asked.
        let starts = self.watch.should_route(notice);
        starts
            && !demand.is_empty()
            && !notice.event.detection
            && notice.event.id > 0
            && link::event_notices::is_reportable(notice.event.kind)
    }

    /// The notice to send for an event [`Self::routed`] accepted, or `None`
    /// (not asked for, or inside its gap). `camera` is the camera's reported
    /// id, `None` for a recorder-wide event; an event of a camera the
    /// inventory does not report is the caller's to drop.
    pub fn offer(
        &mut self,
        notice: &EventNotice,
        camera: Option<&str>,
        demand: &EventNoticeDemand,
        now: Instant,
    ) -> Option<EventNoticeOut> {
        let event = &notice.event;
        let out = EventNoticeOut::from_event(event, camera, true)?;
        if !demand.wants(camera, event.kind, out.plugin.as_deref()) {
            return None;
        }
        let key = (
            camera.map(str::to_owned),
            event.kind,
            out.plugin.clone(),
            out.label.clone(),
        );
        if self
            .last
            .get(&key)
            .is_some_and(|at| now.saturating_duration_since(*at) < demand.min_gap)
        {
            return None;
        }
        if self.last.len() >= MAX_GAPS {
            let gap = demand.min_gap;
            self.last
                .retain(|_, at| now.saturating_duration_since(*at) < gap);
        }
        if self.last.len() >= MAX_GAPS {
            // Everything is recent: forget the oldest rather than grow.
            if let Some(oldest) = self
                .last
                .iter()
                .min_by_key(|(_, at)| **at)
                .map(|(k, _)| k.clone())
            {
                self.last.remove(&oldest);
            }
        }
        self.last.insert(key, now);
        Some(out)
    }
}

#[derive(Debug, Default)]
struct OutboxInner {
    /// Missed events found after a reconnect, oldest first (sent first).
    missed: VecDeque<EventNoticeOut>,
    live: VecDeque<EventNoticeOut>,
    dropped: u64,
}

/// What waits to be sent. Bounded: past [`QUEUE_LIMIT`] live notices the
/// oldest are dropped, so a runaway producer can never grow it.
#[derive(Debug, Default)]
pub struct Outbox {
    inner: Mutex<OutboxInner>,
    wake: Notify,
}

impl Outbox {
    fn lock(&self) -> std::sync::MutexGuard<'_, OutboxInner> {
        self.inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    pub fn push_live(&self, notice: EventNoticeOut) {
        {
            let mut inner = self.lock();
            if inner.live.len() >= QUEUE_LIMIT {
                inner.live.pop_front();
                inner.dropped += 1;
            }
            inner.live.push_back(notice);
        }
        self.wake.notify_one();
    }

    /// Replace the missed events waiting (a new reconnect scan supersedes).
    pub fn set_missed(&self, mut notices: Vec<EventNoticeOut>) {
        notices.truncate(MISSED_LIMIT);
        let any = !notices.is_empty();
        self.lock().missed = notices.into();
        if any {
            self.wake.notify_one();
        }
    }

    pub fn clear(&self) {
        let mut inner = self.lock();
        inner.missed.clear();
        inner.live.clear();
    }

    pub fn is_empty(&self) -> bool {
        let inner = self.lock();
        inner.missed.is_empty() && inner.live.is_empty()
    }

    pub fn len(&self) -> usize {
        let inner = self.lock();
        inner.missed.len() + inner.live.len()
    }

    /// Notices dropped from a full queue so far.
    pub fn dropped(&self) -> u64 {
        self.lock().dropped
    }

    /// Up to `max` notices, missed ones first.
    pub fn take_batch(&self, max: usize) -> Vec<EventNoticeOut> {
        let mut inner = self.lock();
        let mut batch = Vec::with_capacity(max.min(inner.missed.len() + inner.live.len()));
        while batch.len() < max {
            match inner.missed.pop_front().or_else(|| inner.live.pop_front()) {
                Some(notice) => batch.push(notice),
                None => break,
            }
        }
        batch
    }

    /// A batch that could not be sent goes back to the front of its queue.
    pub fn put_back(&self, batch: Vec<EventNoticeOut>) {
        let mut inner = self.lock();
        for notice in batch.into_iter().rev() {
            if notice.live {
                inner.live.push_front(notice);
            } else {
                inner.missed.push_front(notice);
            }
        }
        while inner.live.len() > QUEUE_LIMIT {
            inner.live.pop_front();
            inner.dropped += 1;
        }
        inner.missed.truncate(MISSED_LIMIT);
    }
}

/// The notices the stored events add since `cursor`: alerts that started
/// within 24 hours of `now_ms`, matching the demand, oldest first, at most
/// [`MISSED_LIMIT`], all `live: false`. `reported` maps local camera ids to
/// the ids the inventory reports; an event of another camera is skipped.
pub fn missed_notices(
    conn: &rusqlite::Connection,
    cursor: i64,
    now_ms: i64,
    demand: &EventNoticeDemand,
    reported: &HashMap<String, String>,
) -> rusqlite::Result<Vec<EventNoticeOut>> {
    let mut kinds: Vec<EventKind> = demand
        .all_cameras
        .iter()
        .chain(demand.recorder_kinds.iter())
        .chain(demand.cameras.values().flatten())
        .copied()
        .filter(|kind| link::event_notices::is_reportable(*kind))
        .collect();
    kinds.sort_by_key(|kind| kind.as_str());
    kinds.dedup();
    let plugins = !demand.all_camera_plugins.is_empty()
        || demand.camera_plugins.values().any(|ids| !ids.is_empty());
    let rows = crate::events::store::alerts_after(
        conn,
        cursor,
        now_ms - MISSED_WINDOW_MS,
        &kinds,
        plugins,
        // More than we keep: some are filtered out below by camera.
        (MISSED_LIMIT * 4) as u32,
    )?;
    let mut out = Vec::new();
    for event in rows {
        let camera = match event.camera_id.as_deref() {
            None => None,
            Some(local) => match reported.get(local) {
                Some(id) => Some(id.as_str()),
                None => continue,
            },
        };
        if event.id <= 0 {
            continue;
        }
        let Some(notice) = EventNoticeOut::from_event(&event, camera, false) else {
            continue;
        };
        if !demand.wants(camera, event.kind, notice.plugin.as_deref()) {
            continue;
        }
        out.push(notice);
        if out.len() >= MISSED_LIMIT {
            break;
        }
    }
    Ok(out)
}

/// What the demand loop tells the router: the current demand, and a counter
/// that grows each time the link (re)connects, so the router scans the store.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct Feed {
    demand: Arc<EventNoticeDemand>,
    session: u64,
}

/// Local camera id → reported id, refreshed from the config.
#[derive(Default)]
struct Cameras {
    map: HashMap<String, String>,
    at: Option<Instant>,
}

impl Cameras {
    async fn refresh(&mut self, state: &Arc<RwLock<AppState>>) {
        let map = {
            let st = state.read().await;
            link::reported_camera_ids(&st.config.cameras)
        };
        self.map = map;
        self.at = Some(Instant::now());
    }

    /// The reported id of `local`, refreshing a stale or missing entry (at
    /// most once a second for a camera that is not there).
    async fn reported(&mut self, state: &Arc<RwLock<AppState>>, local: &str) -> Option<String> {
        let stale = self.at.is_none_or(|at| at.elapsed() >= CAMERAS_STALE);
        let missing = !self.map.contains_key(local)
            && self
                .at
                .is_none_or(|at| at.elapsed() >= Duration::from_secs(1));
        if stale || missing {
            self.refresh(state).await;
        }
        self.map.get(local).cloned()
    }
}

/// Run until `stop` says so: the demand pull, the router and the sender.
pub(crate) async fn run_loop(
    node: CloudNode,
    state: Arc<RwLock<AppState>>,
    stop: watch::Receiver<bool>,
) {
    let outbox = Arc::new(Outbox::default());
    let (feed_tx, feed_rx) = watch::channel(Feed::default());
    let demand_task = tokio::spawn(demand_loop(node.shared(), feed_tx, stop.clone()));
    let sender_task = tokio::spawn(send_loop(node.shared(), Arc::clone(&outbox), stop.clone()));
    route_loop(node, state, outbox, feed_rx, stop).await;
    for task in [demand_task, sender_task] {
        if tokio::time::timeout(Duration::from_secs(5), task)
            .await
            .is_err()
        {
            tracing::warn!("An email alert task did not stop in time");
        }
    }
}

async fn demand_loop(node: CloudNode, feed: watch::Sender<Feed>, mut stop: watch::Receiver<bool>) {
    let signals = node.event_notice_signal();
    let mut known = String::new();
    let mut session = 0_u64;
    // True until a pull has worked since the link came up or came back.
    let mut needs_scan = true;
    let mut unsupported_logged = false;
    loop {
        let started = tokio::time::Instant::now();
        let mut pause = DEMAND_MIN_CYCLE;
        let pushed = node.events_pushed();
        let mut wake = pushed;
        if node.status().phase == LinkPhase::Linked {
            let wait = if pushed {
                Duration::ZERO
            } else {
                EVENT_NOTICE_DEMAND_WAIT
            };
            let pull = tokio::time::timeout(
                wait + Duration::from_secs(5),
                node.pull_event_notice_demand(wait, &known),
            );
            let pulled = tokio::select! {
                pulled = pull => pulled,
                changed = stop.changed() => {
                    if changed.is_err() || *stop.borrow() { break; }
                    continue;
                }
            };
            match pulled {
                Ok(Ok(demand)) => {
                    unsupported_logged = false;
                    known.clone_from(&demand.generation);
                    if needs_scan {
                        session += 1;
                        needs_scan = false;
                    }
                    let next = Feed {
                        demand: Arc::new(demand),
                        session,
                    };
                    feed.send_if_modified(|current| {
                        let changed = *current != next;
                        if changed {
                            *current = next;
                        }
                        changed
                    });
                }
                Ok(Err(CloudError::Network(message))) if message == "HTTP 404 Not Found" => {
                    if !unsupported_logged {
                        tracing::info!("This cloud does not offer email alerts");
                        unsupported_logged = true;
                    }
                    needs_scan = true;
                    pause = UNSUPPORTED_RETRY;
                    wake = false;
                }
                Ok(Err(error)) => {
                    tracing::warn!(error = %error, "Cloud email alert demand poll failed");
                    needs_scan = true;
                }
                Err(_) => {
                    tracing::warn!("Cloud email alert demand poll timed out");
                    needs_scan = true;
                }
            }
        } else {
            // Not linked: nothing is asked for, and the link starts afresh.
            known.clear();
            needs_scan = true;
            feed.send_if_modified(|current| {
                let changed = !current.demand.is_empty();
                if changed {
                    current.demand = Arc::default();
                }
                changed
            });
        }
        let earliest = started + pause;
        let deadline = if wake {
            tokio::time::Instant::now() + link::EVENT_FALLBACK
        } else {
            earliest
        };
        if !link::rest(earliest, deadline, wake.then_some(signals), &mut stop).await {
            break;
        }
    }
}

async fn route_loop(
    node: CloudNode,
    state: Arc<RwLock<AppState>>,
    outbox: Arc<Outbox>,
    mut feed: watch::Receiver<Feed>,
    mut stop: watch::Receiver<bool>,
) {
    let hub = Arc::clone(&state.read().await.events);
    let mut notices = hub.subscribe();
    let mut router = Router::default();
    let mut cameras = Cameras::default();
    let mut demand = Arc::<EventNoticeDemand>::default();
    let mut scanned = 0_u64;
    // With no cursor yet, start from now.
    if node.status().phase == LinkPhase::Linked {
        scan(&node, &state, &EventNoticeDemand::default(), false, &outbox).await;
    }
    loop {
        tokio::select! {
            biased;
            changed = stop.changed() => {
                if changed.is_err() || *stop.borrow() { break; }
            }
            changed = feed.changed() => {
                if changed.is_err() { break; }
                let current = feed.borrow_and_update().clone();
                if current.demand.is_empty() {
                    // Nothing asked for: nothing waits.
                    outbox.clear();
                }
                demand = Arc::clone(&current.demand);
                if current.session != scanned {
                    scanned = current.session;
                    scan(&node, &state, &demand, true, &outbox).await;
                }
            }
            notice = notices.recv() => match notice {
                Ok(notice) => {
                    if !router.routed(&notice, &demand) {
                        continue;
                    }
                    let camera = match notice.event.camera_id.as_deref() {
                        None => None,
                        Some(local) => match cameras.reported(&state, local).await {
                            Some(id) => Some(id),
                            None => continue,
                        },
                    };
                    if let Some(out) = router.offer(&notice, camera.as_deref(), &demand, Instant::now()) {
                        outbox.push_live(out);
                    }
                }
                Err(broadcast::error::RecvError::Lagged(skipped)) => {
                    tracing::warn!(skipped, "Email alerts fell behind the events; some were not checked");
                }
                Err(broadcast::error::RecvError::Closed) => break,
            },
        }
    }
}

/// After a start or reconnect: move the cursor to now when there is none (or
/// the database is a new one), and queue the events stored since it that the
/// demand wants. With `advance_when_empty`, an empty demand moves the cursor
/// to now: rules made later never replay old events.
async fn scan(
    node: &CloudNode,
    state: &Arc<RwLock<AppState>>,
    demand: &EventNoticeDemand,
    advance_when_empty: bool,
    outbox: &Outbox,
) {
    let (db, hub, reported) = {
        let st = state.read().await;
        (
            Arc::clone(&st.db),
            Arc::clone(&st.events),
            link::reported_camera_ids(&st.config.cameras),
        )
    };
    // Events are written by the hub's own thread: wait for it, so the store
    // has everything the hub has numbered.
    let _ = hub.flush_async().await;
    let cursor = node.event_notice_cursor();
    let demand = demand.clone();
    let empty = demand.is_empty();
    let now_ms = crate::events::now_ms();
    let read = tokio::task::spawn_blocking(move || {
        let conn = db
            .lock()
            .map_err(|_| "events database lock poisoned".to_owned())?;
        let max = crate::events::store::max_id(&conn).map_err(|e| e.to_string())?;
        let missed = match cursor {
            Some(cursor) if cursor <= max && !demand.is_empty() => {
                missed_notices(&conn, cursor, now_ms, &demand, &reported)
                    .map_err(|e| e.to_string())?
            }
            _ => Vec::new(),
        };
        Ok::<_, String>((max, missed))
    })
    .await;
    let (max, missed) = match read {
        Ok(Ok(found)) => found,
        Ok(Err(error)) => {
            tracing::warn!(%error, "Could not read stored events for email alerts");
            return;
        }
        Err(error) => {
            tracing::warn!(%error, "Reading stored events for email alerts failed");
            return;
        }
    };
    let move_to_now = match cursor {
        None => true,
        Some(cursor) => cursor > max || (advance_when_empty && empty),
    };
    if move_to_now {
        if let Err(error) = node.set_event_notice_cursor(max) {
            tracing::warn!(%error, "Could not store the email alert cursor");
        }
        return;
    }
    if !missed.is_empty() {
        tracing::info!(
            count = missed.len(),
            "Sending events missed while the cloud link was down"
        );
        outbox.set_missed(missed);
    }
}

/// Post the outbox: batches of at most 50, at most one a second, missed
/// events first; a failed batch goes back and is retried after a pause. The
/// cursor follows the cloud's `through_id`.
async fn send_loop(node: CloudNode, outbox: Arc<Outbox>, mut stop: watch::Receiver<bool>) {
    let mut last = tokio::time::Instant::now() - SEND_SPACING;
    loop {
        if outbox.is_empty() {
            tokio::select! {
                biased;
                changed = stop.changed() => {
                    if changed.is_err() || *stop.borrow() { break; }
                }
                () = outbox.wake.notified() => {}
            }
        }
        tokio::select! {
            biased;
            changed = stop.changed() => {
                if changed.is_err() || *stop.borrow() { break; }
            }
            () = tokio::time::sleep_until(last + SEND_SPACING) => {}
        }
        if node.status().phase != LinkPhase::Linked {
            outbox.clear();
            continue;
        }
        let batch = outbox.take_batch(MAX_NOTICES_PER_REQUEST);
        if batch.is_empty() {
            continue;
        }
        let sent =
            tokio::time::timeout(Duration::from_secs(25), node.push_event_notices(&batch)).await;
        last = tokio::time::Instant::now();
        match sent {
            Ok(Ok(receipt)) => {
                let cursor = node
                    .event_notice_cursor()
                    .unwrap_or(0)
                    .max(receipt.through_id);
                if let Err(error) = node.set_event_notice_cursor(cursor) {
                    tracing::warn!(%error, "Could not store the email alert cursor");
                }
                tracing::debug!(
                    sent = batch.len(),
                    accepted = receipt.accepted,
                    through_id = receipt.through_id,
                    "Event notices sent"
                );
            }
            failed => {
                match failed {
                    Ok(Err(error)) => tracing::warn!(error = %error, "Cloud event notices failed"),
                    _ => tracing::warn!("Cloud event notices timed out"),
                }
                outbox.put_back(batch);
                tokio::select! {
                    biased;
                    changed = stop.changed() => {
                        if changed.is_err() || *stop.borrow() { break; }
                    }
                    () = tokio::time::sleep(SEND_RETRY) => {}
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nw_core::event::{EventPhase, EventRecord, EventSource};
    use serde_json::json;

    const MIN: Duration = Duration::from_secs(900);

    fn demand(value: serde_json::Value) -> EventNoticeDemand {
        EventNoticeDemand::parse(&value).unwrap()
    }

    fn record(id: i64, camera: Option<&str>, kind: EventKind, start_ms: i64) -> EventRecord {
        EventRecord {
            id,
            camera_id: camera.map(str::to_owned),
            kind,
            source: EventSource::Onvif,
            start_ms,
            end_ms: None,
            topic: Some("tns1:secret/topic".into()),
            score: None,
            zones: Vec::new(),
            bbox: None,
            thumbnail: None,
            detail: Some("a private detail".into()),
            acknowledged: false,
            kept: false,
            detection: false,
            legacy: false,
        }
    }

    /// An alert a plugin raised: kind object (motion for the Motion plugin),
    /// its manifest id as the topic and its label as the detail.
    fn plugin_record(
        id: i64,
        camera: Option<&str>,
        plugin: &str,
        label: Option<&str>,
        start_ms: i64,
    ) -> EventRecord {
        let mut event = record(id, camera, EventKind::Object, start_ms);
        event.source = EventSource::Plugin;
        event.topic = Some(plugin.to_owned());
        event.detail = label.map(str::to_owned);
        event
    }

    fn notice(phase: EventPhase, event: EventRecord) -> EventNotice {
        EventNotice {
            seq: 1,
            phase,
            event,
        }
    }

    fn started(id: i64, camera: Option<&str>, kind: EventKind) -> EventNotice {
        notice(EventPhase::Start, record(id, camera, kind, 1_000 + id))
    }

    /// What the loop does with one hub notice (the camera is its own reported id).
    fn route(
        router: &mut Router,
        notice: &EventNotice,
        demand: &EventNoticeDemand,
        now: Instant,
    ) -> Option<EventNoticeOut> {
        if !router.routed(notice, demand) {
            return None;
        }
        router.offer(notice, notice.event.camera_id.as_deref(), demand, now)
    }

    #[test]
    fn an_empty_demand_reports_nothing() {
        let demand = EventNoticeDemand::default();
        assert!(demand.is_empty());
        let mut router = Router::default();
        let now = Instant::now();
        for kind in EventKind::ALL {
            assert!(route(&mut router, &started(5, Some("cam-1"), kind), &demand, now).is_none());
        }
        assert!(
            EventNoticeDemand::parse(&json!({"cameras": {}, "all_cameras": []}))
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn the_demand_filters_by_camera_all_cameras_and_recorder_kinds() {
        let demand = demand(json!({
            "generation": "g", "cameras": {"cam-1": ["intrusion", "motion"]},
            "all_cameras": ["camera_offline"], "recorder_kinds": ["disk_low"], "min_gap_sec": 900,
        }));
        let mut router = Router::default();
        let now = Instant::now();
        let mut sent = |id, camera: Option<&str>, kind| {
            route(&mut router, &started(id, camera, kind), &demand, now)
        };
        // Per camera.
        assert_eq!(
            sent(1, Some("cam-1"), EventKind::Intrusion).unwrap().kind,
            "intrusion"
        );
        assert!(
            sent(2, Some("cam-2"), EventKind::Intrusion).is_none(),
            "another camera"
        );
        assert!(
            sent(3, Some("cam-1"), EventKind::Tamper).is_none(),
            "another kind"
        );
        // For any camera.
        assert!(sent(4, Some("cam-2"), EventKind::CameraOffline).is_some());
        assert!(sent(5, Some("cam-9"), EventKind::CameraOffline).is_some());
        // For the whole recorder: not for a camera, and a camera kind not without one.
        let out = sent(6, None, EventKind::DiskLow).unwrap();
        assert_eq!(out.camera_id, None);
        assert!(sent(7, Some("cam-1"), EventKind::DiskLow).is_none());
        assert!(sent(8, None, EventKind::Intrusion).is_none());
        assert!(sent(9, None, EventKind::CameraOffline).is_none());
    }

    #[test]
    fn a_notice_carries_only_its_kind_camera_time_and_id() {
        let demand = demand(json!({"cameras": {"cam-1": ["motion"]}}));
        let mut router = Router::default();
        let out = route(
            &mut router,
            &started(41, Some("cam-1"), EventKind::Motion),
            &demand,
            Instant::now(),
        )
        .unwrap();
        assert_eq!(
            serde_json::to_value(&out).unwrap(),
            json!({"id": 41, "kind": "motion", "source": "camera", "plugin": null, "label": null,
                   "camera_id": "cam-1", "started_at_ms": 1041, "live": true})
        );
    }

    #[test]
    fn repeats_are_held_back_per_camera_and_kind_for_the_gap() {
        let demand = demand(json!({
            "cameras": {"cam-1": ["motion", "intrusion"], "cam-2": ["motion"]}, "min_gap_sec": 900,
        }));
        assert_eq!(demand.min_gap, MIN);
        let mut router = Router::default();
        let t0 = Instant::now();
        assert!(route(
            &mut router,
            &started(1, Some("cam-1"), EventKind::Motion),
            &demand,
            t0
        )
        .is_some());
        // The same pair: held back for the whole gap, a minute or 14 minutes later.
        assert!(route(
            &mut router,
            &started(2, Some("cam-1"), EventKind::Motion),
            &demand,
            t0 + Duration::from_secs(60)
        )
        .is_none());
        assert!(route(
            &mut router,
            &started(3, Some("cam-1"), EventKind::Motion),
            &demand,
            t0 + Duration::from_secs(899)
        )
        .is_none());
        // Another kind, or another camera, has its own gap.
        assert!(route(
            &mut router,
            &started(4, Some("cam-1"), EventKind::Intrusion),
            &demand,
            t0 + Duration::from_secs(61)
        )
        .is_some());
        assert!(route(
            &mut router,
            &started(5, Some("cam-2"), EventKind::Motion),
            &demand,
            t0 + Duration::from_secs(62)
        )
        .is_some());
        // The held-back ones did not extend the gap: it ends 15 minutes after the one sent.
        assert!(route(
            &mut router,
            &started(6, Some("cam-1"), EventKind::Motion),
            &demand,
            t0 + MIN
        )
        .is_some());
    }

    #[test]
    fn the_gap_is_at_least_fifteen_minutes_whatever_the_cloud_says() {
        for gap in [json!(0), json!(1), json!(899), json!(null)] {
            let demand = demand(json!({"all_cameras": ["motion"], "min_gap_sec": gap}));
            assert_eq!(demand.min_gap, MIN);
        }
        assert_eq!(
            demand(json!({"all_cameras": ["motion"], "min_gap_sec": 3600})).min_gap,
            Duration::from_secs(3600)
        );
        assert_eq!(
            demand(json!({"all_cameras": ["motion"], "min_gap_sec": 99_999_999_u64})).min_gap,
            Duration::from_secs(7 * 24 * 3600)
        );
    }

    #[test]
    fn plugin_detections_are_never_sent_but_an_upgrade_to_an_alert_is_once() {
        let demand = demand(
            json!({"all_camera_plugins": ["*"], "all_cameras": ["motion"], "recorder_kinds": ["disk_low"]}),
        );
        let mut router = Router::default();
        let now = Instant::now();
        let mut detection = plugin_record(10, Some("cam-1"), "nw.detect", Some("Person"), 5);
        detection.detection = true;
        assert!(route(
            &mut router,
            &notice(EventPhase::Start, detection.clone()),
            &demand,
            now
        )
        .is_none());
        // Updates while it is a detection, and its end, send nothing.
        assert!(route(
            &mut router,
            &notice(EventPhase::Update, detection.clone()),
            &demand,
            now
        )
        .is_none());
        // A detection that never upgrades.
        let mut other = plugin_record(11, Some("cam-1"), "nw.detect", Some("Person"), 6);
        other.detection = true;
        assert!(route(
            &mut router,
            &notice(EventPhase::Start, other.clone()),
            &demand,
            now
        )
        .is_none());
        assert!(route(&mut router, &notice(EventPhase::End, other), &demand, now).is_none());
        // Upgraded to an alert: counted then, as if it had just started, with its own start time.
        let mut upgraded = detection;
        upgraded.detection = false;
        let out = route(
            &mut router,
            &notice(EventPhase::Update, upgraded.clone()),
            &demand,
            now,
        )
        .unwrap();
        assert_eq!((out.id, out.started_at_ms), (10, 5));
        // Once only: the alert's later updates and end send nothing.
        assert!(route(
            &mut router,
            &notice(EventPhase::Update, upgraded.clone()),
            &demand,
            now + MIN * 2
        )
        .is_none());
        assert!(route(
            &mut router,
            &notice(EventPhase::End, upgraded),
            &demand,
            now + MIN * 2
        )
        .is_none());
        // An alert's own start counts once and its end never does.
        let alert = record(12, None, EventKind::DiskLow, 7);
        assert!(route(
            &mut router,
            &notice(EventPhase::Start, alert.clone()),
            &demand,
            now
        )
        .is_some());
        assert!(route(&mut router, &notice(EventPhase::End, alert), &demand, now).is_none());
    }

    #[test]
    fn backend_started_and_bookmarks_are_never_sent_even_when_asked_for() {
        // The cloud names them anyway; they are dropped on parsing and again on routing.
        let demand = demand(json!({
            "cameras": {"cam-1": ["bookmark", "backend_started", "motion"]},
            "all_cameras": ["bookmark"], "recorder_kinds": ["backend_started", "bookmark"],
        }));
        assert!(!demand.recorder_kinds.contains(&EventKind::BackendStarted));
        let mut router = Router::default();
        let now = Instant::now();
        assert!(route(
            &mut router,
            &started(1, None, EventKind::BackendStarted),
            &demand,
            now
        )
        .is_none());
        assert!(route(
            &mut router,
            &started(2, None, EventKind::Bookmark),
            &demand,
            now
        )
        .is_none());
        assert!(route(
            &mut router,
            &started(3, Some("cam-1"), EventKind::Bookmark),
            &demand,
            now
        )
        .is_none());
        assert!(route(
            &mut router,
            &started(4, Some("cam-1"), EventKind::Motion),
            &demand,
            now
        )
        .is_some());
        let mut forced = EventNoticeDemand::default();
        forced.recorder_kinds.insert(EventKind::Bookmark);
        assert!(!forced.wants(None, EventKind::Bookmark, None));
    }

    fn out(id: i64, live: bool) -> EventNoticeOut {
        EventNoticeOut {
            id,
            kind: "motion",
            source: "camera",
            plugin: None,
            label: None,
            camera_id: Some("cam-1".into()),
            started_at_ms: id,
            live,
        }
    }

    #[test]
    fn the_queue_is_bounded_and_drops_the_oldest() {
        let outbox = Outbox::default();
        for id in 1..=(QUEUE_LIMIT as i64 + 10) {
            outbox.push_live(out(id, true));
        }
        assert_eq!(outbox.len(), QUEUE_LIMIT);
        assert_eq!(outbox.dropped(), 10);
        let first = outbox.take_batch(MAX_NOTICES_PER_REQUEST);
        assert_eq!(first.len(), 50);
        assert_eq!(first[0].id, 11, "the ten oldest are gone");
        // A batch that could not be sent returns to the front, in order, still bounded.
        outbox.put_back(first);
        assert_eq!(outbox.take_batch(1)[0].id, 11);
        for id in 1000..1100 {
            outbox.push_live(out(id, true));
        }
        assert!(outbox.len() <= QUEUE_LIMIT);
        outbox.clear();
        assert!(outbox.is_empty());
    }

    #[test]
    fn missed_events_are_sent_before_live_ones_and_replaced_by_a_newer_scan() {
        let outbox = Outbox::default();
        outbox.push_live(out(900, true));
        outbox.set_missed(vec![out(1, false), out(2, false)]);
        let batch = outbox.take_batch(3);
        assert_eq!(batch.iter().map(|n| n.id).collect::<Vec<_>>(), [1, 2, 900]);
        outbox.put_back(batch);
        outbox.set_missed(vec![out(3, false)]);
        assert_eq!(
            outbox
                .take_batch(10)
                .iter()
                .map(|n| n.id)
                .collect::<Vec<_>>(),
            [3, 900],
            "a new scan replaces the missed ones, the live one stays"
        );
        outbox.set_missed((1..=600).map(|n| out(n, false)).collect());
        assert_eq!(outbox.len(), MISSED_LIMIT);
    }

    fn store_with(events: &[EventRecord]) -> rusqlite::Connection {
        let conn = crate::db::connection::open_in_memory().unwrap();
        for event in events {
            crate::events::store::insert(&conn, event, event.start_ms).unwrap();
        }
        conn
    }

    fn reported() -> HashMap<String, String> {
        HashMap::from([
            ("local-1".to_owned(), "cam-1".to_owned()),
            ("local-2".to_owned(), "cam-2".to_owned()),
        ])
    }

    const NOW: i64 = 1_800_000_000_000;
    const HOUR: i64 = 3_600_000;

    #[test]
    fn missed_events_follow_the_cursor_the_window_and_the_demand_and_are_not_live() {
        let demand = demand(json!({
            "cameras": {"cam-1": ["motion"]},
            "camera_plugins": {"cam-1": ["nw.detect"]},
            "all_cameras": ["camera_offline"], "recorder_kinds": ["disk_low"],
        }));
        let mut detection =
            plugin_record(7, Some("local-1"), "nw.detect", Some("Person"), NOW - HOUR);
        detection.detection = true;
        let conn = store_with(&[
            // At or before the cursor: already known to the cloud.
            record(3, Some("local-1"), EventKind::Motion, NOW - HOUR),
            record(5, Some("local-1"), EventKind::Motion, NOW - HOUR),
            // Too old (25 hours).
            record(6, Some("local-1"), EventKind::Motion, NOW - 25 * HOUR),
            // Wanted.
            plugin_record(
                17,
                Some("local-1"),
                "nw.detect",
                Some("Forklift"),
                NOW - HOUR,
            ),
            record(8, Some("local-1"), EventKind::Motion, NOW - 23 * HOUR),
            record(9, Some("local-2"), EventKind::CameraOffline, NOW - HOUR),
            record(10, None, EventKind::DiskLow, NOW - 2 * HOUR),
            // Not wanted: other camera and kind, a camera kind without a camera, never-sent
            // kinds, a camera not reported, a detection.
            record(11, Some("local-2"), EventKind::Motion, NOW - HOUR),
            plugin_record(
                12,
                Some("local-1"),
                "nw.other",
                Some("Forklift"),
                NOW - HOUR,
            ),
            record(13, None, EventKind::Motion, NOW - HOUR),
            record(14, None, EventKind::BackendStarted, NOW - HOUR),
            record(15, None, EventKind::Bookmark, NOW - HOUR),
            record(16, Some("gone"), EventKind::CameraOffline, NOW - HOUR),
            detection,
        ]);
        let missed = missed_notices(&conn, 5, NOW, &demand, &reported()).unwrap();
        assert_eq!(
            missed.iter().map(|n| n.id).collect::<Vec<_>>(),
            [8, 9, 10, 17],
            "by id: the plugin's alert too, not another plugin's, not a detection"
        );
        assert!(missed.iter().all(|n| !n.live));
        assert_eq!(
            missed[0].camera_id.as_deref(),
            Some("cam-1"),
            "the reported id"
        );
        assert_eq!(missed[1].camera_id.as_deref(), Some("cam-2"));
        assert_eq!(missed[2].camera_id, None);
        assert_eq!(missed[3].plugin.as_deref(), Some("nw.detect"));
        assert_eq!(missed[3].label.as_deref(), Some("Forklift"));
        assert_eq!(missed[0].started_at_ms, NOW - 23 * HOUR);
        // An empty demand finds nothing.
        assert!(
            missed_notices(&conn, 0, NOW, &EventNoticeDemand::default(), &reported())
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn at_most_five_hundred_missed_events_are_found() {
        let events: Vec<_> = (1..=700)
            .map(|id| record(id, Some("local-1"), EventKind::Motion, NOW - HOUR))
            .collect();
        let conn = store_with(&events);
        let demand = demand(json!({"all_cameras": ["motion"]}));
        let missed = missed_notices(&conn, 0, NOW, &demand, &reported()).unwrap();
        assert_eq!(missed.len(), MISSED_LIMIT);
        assert_eq!(missed[0].id, 1, "oldest first");
        assert_eq!(missed[MISSED_LIMIT - 1].id, 500);
    }

    #[test]
    fn plugin_events_are_asked_for_by_plugin_and_never_by_kind() {
        let demand = demand(json!({
            "cameras": {"cam-1": ["motion"]}, "all_cameras": ["tamper"],
            "camera_plugins": {"cam-1": ["nw.detect"], "cam-2": ["nw.motion"]},
            "all_camera_plugins": ["nw.other"],
        }));
        let mut router = Router::default();
        let now = Instant::now();
        let mut sent = |event: EventRecord| {
            route(&mut router, &notice(EventPhase::Start, event), &demand, now)
        };
        let out = sent(plugin_record(
            1,
            Some("cam-1"),
            "nw.detect",
            Some("Forklift"),
            10,
        ))
        .unwrap();
        assert_eq!(
            serde_json::to_value(&out).unwrap(),
            json!({"id": 1, "kind": "object", "source": "plugin", "plugin": "nw.detect",
                   "label": "Forklift", "camera_id": "cam-1", "started_at_ms": 10, "live": true})
        );
        // Another plugin on that camera, or that plugin on another camera: not asked for.
        assert!(sent(plugin_record(2, Some("cam-1"), "nw.third", Some("Dog"), 11)).is_none());
        assert!(sent(plugin_record(
            3,
            Some("cam-3"),
            "nw.detect",
            Some("Dog"),
            12
        ))
        .is_none());
        // A plugin asked for on any camera.
        assert!(sent(plugin_record(4, Some("cam-3"), "nw.other", Some("Dog"), 13)).is_some());
        // The Motion plugin's motion is the plugin's, whatever kinds are asked
        // for: cam-1 asks for motion from the camera, not from the plugin.
        let mut plugin_motion = plugin_record(5, Some("cam-1"), "nw.motion", None, 14);
        plugin_motion.kind = EventKind::Motion;
        assert!(sent(plugin_motion.clone()).is_none());
        plugin_motion.camera_id = Some("cam-2".into());
        plugin_motion.id = 6;
        let out = sent(plugin_motion).unwrap();
        assert_eq!(
            (out.kind, out.source, out.label.as_deref()),
            ("motion", "plugin", Some("Motion"))
        );
        // The camera's own motion is by kind, and says so.
        let out = sent(record(7, Some("cam-1"), EventKind::Motion, 15)).unwrap();
        assert_eq!((out.source, out.plugin, out.label), ("camera", None, None));
        // A plugin's event is never asked for by its kind.
        let mut by_kind = plugin_record(8, Some("cam-3"), "nw.third", None, 16);
        by_kind.kind = EventKind::Tamper;
        assert!(
            sent(by_kind).is_none(),
            "all_cameras tamper is not a plugin's"
        );
    }

    #[test]
    fn any_plugin_matches_every_plugin_on_the_camera_asked_for() {
        let demand = demand(json!({"camera_plugins": {"cam-1": ["*"]}}));
        assert!(!demand.is_empty());
        assert!(demand.wants(Some("cam-1"), EventKind::Object, Some("nw.anything")));
        assert!(!demand.wants(Some("cam-2"), EventKind::Object, Some("nw.anything")));
        assert!(!demand.wants(None, EventKind::Object, Some("nw.anything")));
        assert!(!demand.wants(Some("cam-1"), EventKind::Object, None));
        let all = EventNoticeDemand::parse(&json!({"all_camera_plugins": ["*"]})).unwrap();
        assert!(all.wants(Some("cam-9"), EventKind::Object, Some("nw.x")));
        assert!(!all.is_empty());
    }

    #[test]
    fn a_notice_says_who_raised_the_event() {
        let from = |source, kind, plugin: Option<&str>| {
            let mut event = record(1, Some("cam-1"), kind, 5);
            event.source = source;
            event.topic = plugin.map(str::to_owned);
            EventNoticeOut::from_event(&event, Some("cam-1"), true)
        };
        for (source, label) in [
            (EventSource::Onvif, "camera"),
            (EventSource::Builtin, "camera"),
            (EventSource::System, "recorder"),
            (EventSource::User, "recorder"),
        ] {
            let out = from(source, EventKind::DiskLow, Some("nw.detect")).unwrap();
            assert_eq!(
                (out.source, out.plugin, out.label),
                (label, None, None),
                "{source:?}"
            );
        }
        // A plugin's event needs a valid plugin id and a camera.
        assert!(from(EventSource::Plugin, EventKind::Object, None).is_none());
        assert!(from(EventSource::Plugin, EventKind::Object, Some("Bad Id!")).is_none());
        let mut orphan = plugin_record(2, None, "nw.detect", Some("Dog"), 5);
        assert!(EventNoticeOut::from_event(&orphan, None, true).is_none());
        // The label: control characters out, at most 64 characters.
        orphan.camera_id = Some("local".into());
        orphan.detail = Some(format!("Fork\nlift {}", "x".repeat(100)));
        let out = EventNoticeOut::from_event(&orphan, Some("cam-1"), false).unwrap();
        let label = out.label.unwrap();
        assert_eq!(label.chars().count(), 64);
        assert!(label.starts_with("Forklift xxx"), "{label}");
        assert!(!out.live);
    }

    #[test]
    fn plugin_repeats_are_held_back_per_plugin_and_label() {
        let demand = demand(json!({"all_camera_plugins": ["*"], "min_gap_sec": 900}));
        let mut router = Router::default();
        let t0 = Instant::now();
        let mut go = |id, plugin, label, after: u64| {
            route(
                &mut router,
                &notice(
                    EventPhase::Start,
                    plugin_record(id, Some("cam-1"), plugin, Some(label), id),
                ),
                &demand,
                t0 + Duration::from_secs(after),
            )
            .is_some()
        };
        assert!(go(1, "nw.detect", "Person", 0));
        assert!(!go(2, "nw.detect", "Person", 60), "the same email");
        assert!(
            go(3, "nw.detect", "Forklift", 61),
            "another class is another email"
        );
        assert!(go(4, "nw.other", "Person", 62), "another plugin too");
        assert!(go(5, "nw.detect", "Person", 900));
    }

    #[test]
    fn a_demand_names_plugins_by_valid_id_or_any() {
        let parsed = demand(json!({
            "camera_plugins": {"cam-1": ["nw.detect", "*"]}, "all_camera_plugins": ["nw.motion"],
        }));
        assert!(parsed.camera_plugins["cam-1"].contains("nw.detect"));
        assert!(parsed.all_camera_plugins.contains("nw.motion"));
        for bad in [
            json!({"camera_plugins": []}),
            json!({"camera_plugins": {"cam-1": "nw.detect"}}),
            json!({"camera_plugins": {"bad id!": ["nw.detect"]}}),
            json!({"all_camera_plugins": ["Not Valid"]}),
            json!({"all_camera_plugins": [3]}),
            json!({"all_camera_plugins": (0..65).map(|n| format!("p{n}")).collect::<Vec<_>>()}),
        ] {
            assert!(EventNoticeDemand::parse(&bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn a_malformed_demand_is_an_error() {
        for bad in [
            json!([]),
            json!({"cameras": []}),
            json!({"all_cameras": "motion"}),
            json!({"min_gap_sec": "x"}),
        ] {
            assert!(EventNoticeDemand::parse(&bad).is_err(), "{bad}");
        }
    }
}
