//! Events: motion, camera analytics, camera offline, recording failed, disk
//! low, bookmarks.
//!
//! Producers (the ONVIF event subscriber in [`crate::onvif_events`], the
//! [`health`] monitor, `events.bookmark`) report through the one
//! [`EventHub`] on [`crate::app_state::AppState`]. The hub numbers each
//! event, keeps the latest notices in memory for `events.wait` (the IPC has
//! no push stream), broadcasts them to in-process consumers and hands the
//! database writes to its own thread, so a producer never waits for SQLite.
//!
//! Every event ends: one still open when the backend stops is closed at its
//! last-seen time on the next start.

pub mod health;
pub mod picture;
pub mod review;
pub mod store;

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{mpsc, Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use nw_core::camera::CameraId;
use nw_core::event::{EventKind, EventNotice, EventPhase, EventRecord, EventSource};
use tokio::sync::{broadcast, watch};

/// Notices kept for `events.wait`; a client further behind starts over.
const RECENT_NOTICES: usize = 1024;
/// The most space event pictures take; past it the oldest go first, whatever
/// the retention says (2026-12-15: 256 busy cameras over 30 days came to about
/// 20 GB on the system drive).
const MAX_PICTURE_BYTES: u64 = 10 * 1024 * 1024 * 1024;
/// Events looked at for each time the database is held.
const PICTURE_SPAN: i64 = 2000;
/// Longest `events.wait` holds a request open.
pub const MAX_WAIT: Duration = Duration::from_secs(25);
/// Events whose best-scored picture is remembered; the oldest go first.
const MAX_SCORED: usize = 512;

/// Event pictures: `<local data dir>/neurowatch/events`.
pub fn events_dir() -> std::path::PathBuf {
    dirs::data_local_dir()
        .unwrap_or_else(|| std::path::PathBuf::from("."))
        .join("neurowatch")
        .join("events")
}

/// Remove event pictures (paths relative to [`events_dir`]); never a path
/// outside it.
pub async fn remove_thumbnails(thumbnails: Vec<String>) {
    if thumbnails.is_empty() {
        return;
    }
    let _ = tokio::task::spawn_blocking(move || {
        let root = events_dir();
        for relative in thumbnails {
            let path = std::path::Path::new(&relative);
            if path.is_absolute()
                || path
                    .components()
                    .any(|c| matches!(c, std::path::Component::ParentDir))
            {
                continue;
            }
            let _ = std::fs::remove_file(root.join(path));
        }
    })
    .await;
}

/// Delete finished events older than the configured retention.
pub async fn prune_old(state: &Arc<tokio::sync::RwLock<crate::app_state::AppState>>) {
    let (db, days) = {
        let st = state.read().await;
        (Arc::clone(&st.db), st.config.events.retention_days)
    };
    if days == 0 {
        return;
    }
    let before = now_ms() - i64::from(days) * 24 * 60 * 60 * 1000;
    let pruned = tokio::task::spawn_blocking(move || {
        let conn = db.lock().ok()?;
        store::prune(&conn, before).ok()
    })
    .await
    .ok()
    .flatten();
    if let Some(thumbnails) = pruned {
        remove_thumbnails(thumbnails).await;
    }
}

/// The picture of event `id`, relative to [`events_dir`]: a folder for each
/// day, so none grows without end.
pub fn picture_name(id: i64, start_ms: i64) -> String {
    let day = time::OffsetDateTime::from_unix_timestamp(start_ms.div_euclid(1000))
        .unwrap_or(time::OffsetDateTime::UNIX_EPOCH)
        .date();
    format!("{day}/{id}.jpg")
}

/// Keep event pictures within their space, and remove day folders with none.
pub async fn limit_pictures(state: &Arc<tokio::sync::RwLock<crate::app_state::AppState>>) {
    let db = Arc::clone(&state.read().await.db);
    let removed = tokio::task::spawn_blocking(move || {
        limit_pictures_in(&db, &events_dir(), MAX_PICTURE_BYTES)
    })
    .await;
    match removed {
        Ok(Ok(0)) | Err(_) => {}
        Ok(Ok(removed)) => tracing::info!(removed, "Oldest event pictures deleted (space limit)"),
        Ok(Err(error)) => {
            tracing::warn!(%error, "Event pictures could not be kept within their space")
        }
    }
}

/// [`limit_pictures`] for pictures in `root`; returns how many were deleted.
/// Files are only touched while the database is free.
fn limit_pictures_in(
    db: &Mutex<rusqlite::Connection>,
    root: &std::path::Path,
    limit: u64,
) -> rusqlite::Result<usize> {
    let lock = || db.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    let mut held = picture_space(root);
    if held <= limit {
        return Ok(0);
    }
    // Well under it, so this is not done again for every new picture.
    let target = limit / 10 * 9;
    let (oldest, newest) = store::id_range(&lock())?;
    let (mut after, mut removed) = (oldest - 1, 0);
    while held > target && after < newest {
        let found = store::pictures(&lock(), after, PICTURE_SPAN)?;
        let mut chosen = Vec::new();
        let mut freed = 0;
        for (id, name) in found {
            if held.saturating_sub(freed) <= target {
                break;
            }
            // Only a picture's own name is ever deleted.
            if let Ok(path) = crate::snapshot::picture_in(root, &name) {
                let bytes = std::fs::metadata(&path).map_or(0, |file| file.len());
                freed += bytes;
                chosen.push((id, path, bytes));
            }
        }
        let ids: Vec<i64> = chosen.iter().map(|(id, ..)| *id).collect();
        let forgotten: std::collections::HashSet<i64> = store::forget_pictures(&mut lock(), &ids)?
            .into_iter()
            .collect();
        for (id, path, bytes) in chosen {
            if forgotten.contains(&id) && std::fs::remove_file(path).is_ok() {
                held = held.saturating_sub(bytes);
                removed += 1;
            }
        }
        after += PICTURE_SPAN;
        std::thread::sleep(Duration::from_millis(2));
    }
    Ok(removed)
}

/// Bytes of pictures in `root` and its day folders. Day folders of the past
/// without any are removed.
fn picture_space(root: &std::path::Path) -> u64 {
    let files = |dir: &std::path::Path| {
        std::fs::read_dir(dir)
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|entry| entry.metadata().ok().map(|data| (entry, data)))
    };
    let today = now_ms() - 2 * 24 * 60 * 60 * 1000;
    let recent = picture_name(1, today);
    let recent = recent.split('/').next().unwrap_or_default().to_owned();
    let mut held = 0;
    for (entry, data) in files(root) {
        if !data.is_dir() {
            held += data.len();
            continue;
        }
        let name = entry.file_name();
        let Some(day) = name
            .to_str()
            .filter(|name| crate::pipeline::builder::is_date_stamp(name))
        else {
            continue;
        };
        let bytes: u64 = files(&entry.path()).map(|(_, data)| data.len()).sum();
        held += bytes;
        if bytes == 0 && day < recent.as_str() {
            // Refused by the system when it holds anything.
            let _ = std::fs::remove_dir(entry.path());
        }
    }
    held
}

pub fn now_ms() -> i64 {
    (time::OffsetDateTime::now_utc().unix_timestamp_nanos() / 1_000_000) as i64
}

/// A new event, before the hub numbers it.
#[derive(Debug, Clone)]
pub struct NewEvent {
    pub camera_id: Option<CameraId>,
    pub kind: EventKind,
    pub source: EventSource,
    pub topic: Option<String>,
    pub detail: Option<String>,
    pub score: Option<f32>,
    /// Keep the recordings it covers (bookmarks).
    pub kept: bool,
    /// A plugin marked it a detection: listed, never alerting.
    pub detection: bool,
}

impl NewEvent {
    pub fn new(camera_id: Option<CameraId>, kind: EventKind, source: EventSource) -> Self {
        Self {
            camera_id,
            kind,
            source,
            topic: None,
            detail: None,
            score: None,
            kept: false,
            detection: false,
        }
    }

    pub fn kept(mut self, kept: bool) -> Self {
        self.kept = kept;
        self
    }

    pub fn topic(mut self, topic: impl Into<String>) -> Self {
        self.topic = Some(topic.into());
        self
    }

    pub fn detail(mut self, detail: impl Into<String>) -> Self {
        self.detail = Some(detail.into());
        self
    }
}

/// The picture with an event's highest score so far, as its producer
/// reported it (a plugin's `event.start` or `event.update` naming the frame
/// it measured): the event's picture is taken near it ([`crate::snapshot`]).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ScoredPicture {
    /// The picture's time, µs since the Unix epoch (the clock of
    /// `frames::Identity::time_us`).
    pub time_us: i64,
    pub score: f32,
    /// The producer's own box on that picture, if it gave one.
    pub bbox: Option<[f32; 4]>,
}

/// `events.wait`'s answer: notices after the client's cursor, or `reset`
/// when the cursor is from another backend run or too old to continue.
#[derive(Debug, Clone, PartialEq)]
pub struct WaitResult {
    pub boot: String,
    pub seq: u64,
    pub reset: bool,
    pub notices: Vec<EventNotice>,
}

enum Write {
    Insert(EventRecord, i64),
    Update(EventRecord, i64),
    Touch(Vec<i64>, i64),
    Flush(mpsc::Sender<()>),
    FlushAsync(tokio::sync::oneshot::Sender<()>),
}

struct Inner {
    seq: u64,
    recent: VecDeque<EventNotice>,
    open: HashMap<i64, EventRecord>,
    /// Kept a little past the event's end (bounded by [`MAX_SCORED`]): its
    /// picture may still be taken just after.
    scored: HashMap<i64, ScoredPicture>,
}

pub struct EventHub {
    boot: String,
    activity_pause: Mutex<HashMap<String, (std::time::Instant, u64)>>,
    activity_generation: std::sync::atomic::AtomicU64,
    next_id: AtomicI64,
    inner: Mutex<Inner>,
    latest: watch::Sender<u64>,
    notices: broadcast::Sender<EventNotice>,
    writer: Mutex<mpsc::Sender<Write>>,
}

impl EventHub {
    /// Close events a previous run left open, and start the writer thread.
    pub fn new(db: Arc<Mutex<rusqlite::Connection>>) -> Self {
        let next_id = match db.lock() {
            Ok(conn) => {
                if let Err(error) = store::close_dangling(&conn) {
                    tracing::warn!(%error, "Could not close events left open by the last run");
                }
                store::max_id(&conn).unwrap_or(0) + 1
            }
            Err(_) => 1,
        };
        let (writer, writes) = mpsc::channel();
        let spawned = std::thread::Builder::new()
            .name("nw-events-db".into())
            .spawn(move || write_loop(&db, &writes));
        if let Err(error) = spawned {
            tracing::error!(%error, "Events database writer did not start; events are not stored");
        }
        let mut boot = [0u8; 8];
        let _ = getrandom::getrandom(&mut boot);
        Self {
            activity_pause: Mutex::new(HashMap::new()),
            activity_generation: std::sync::atomic::AtomicU64::new(0),
            boot: boot.iter().map(|b| format!("{b:02x}")).collect(),
            next_id: AtomicI64::new(next_id),
            inner: Mutex::new(Inner {
                seq: 0,
                recent: VecDeque::new(),
                open: HashMap::new(),
                scored: HashMap::new(),
            }),
            latest: watch::channel(0).0,
            notices: broadcast::channel(RECENT_NOTICES).0,
            writer: Mutex::new(writer),
        }
    }

    pub fn pause_activity(&self, camera_id: &str, duration: std::time::Duration) {
        if let Ok(mut pauses) = self.activity_pause.lock() {
            pauses.retain(|_, (until, _)| *until > std::time::Instant::now());
            pauses.insert(
                camera_id.into(),
                (
                    std::time::Instant::now() + duration,
                    self.activity_generation.fetch_add(1, Ordering::SeqCst) + 1,
                ),
            );
        }
        for event in self.open_events().into_iter().filter(|event| {
            event.camera_id.as_deref() == Some(camera_id) && event.kind.is_activity()
        }) {
            self.end(event.id);
        }
    }
    pub fn activity_generation(&self, camera_id: &str) -> u64 {
        self.activity_pause
            .lock()
            .ok()
            .and_then(|pauses| pauses.get(camera_id).map(|(_, seq)| *seq))
            .unwrap_or(0)
    }
    pub fn activity_paused(&self, camera_id: &str) -> bool {
        self.activity_pause
            .lock()
            .map(|pauses| {
                pauses
                    .get(camera_id)
                    .is_some_and(|(until, _)| *until > std::time::Instant::now())
            })
            .unwrap_or(true)
    }

    /// Identifies this backend run; cursors from another run start over.
    pub fn boot(&self) -> &str {
        &self.boot
    }

    /// Notices as they happen, for consumers inside the backend. A consumer
    /// that falls behind loses the oldest (it never slows a producer).
    pub fn subscribe(&self) -> broadcast::Receiver<EventNotice> {
        self.notices.subscribe()
    }

    /// Start an event now.
    pub fn start(&self, event: NewEvent) -> EventRecord {
        self.start_at(event, now_ms())
    }

    /// Start an event at `start_ms`.
    pub fn start_at(&self, event: NewEvent, start_ms: i64) -> EventRecord {
        let record = EventRecord {
            id: self.next_id.fetch_add(1, Ordering::Relaxed),
            camera_id: event.camera_id,
            kind: event.kind,
            source: event.source,
            start_ms,
            end_ms: None,
            topic: event.topic,
            score: event.score,
            zones: Vec::new(),
            bbox: None,
            thumbnail: None,
            detail: event.detail,
            acknowledged: false,
            kept: event.kept,
            detection: event.detection,
            legacy: false,
        };
        self.lock().open.insert(record.id, record.clone());
        self.write(Write::Insert(record.clone(), start_ms));
        self.notify(EventPhase::Start, record.clone());
        record
    }

    /// An event without duration (a line crossed, a bookmark).
    pub fn instant(&self, event: NewEvent, at_ms: i64) -> EventRecord {
        let record = self.start_at(event, at_ms);
        self.end_at(record.id, at_ms).unwrap_or(record)
    }

    /// Change an open event (score, zones, detail). `None` if it is not open.
    pub fn update(&self, id: i64, change: impl FnOnce(&mut EventRecord)) -> Option<EventRecord> {
        let record = {
            let mut inner = self.lock();
            let record = inner.open.get_mut(&id)?;
            change(record);
            record.clone()
        };
        self.write(Write::Update(record.clone(), now_ms()));
        self.notify(EventPhase::Update, record.clone());
        Some(record)
    }

    /// Note that open event `id` scored `picture.score` on the picture of
    /// `picture.time_us`. Only a higher score than every earlier one (a
    /// tie keeps the earlier picture) is kept; `true` when this one is.
    /// Nothing for an event that is not open or a score that is not finite.
    pub fn note_scored_picture(&self, id: i64, picture: ScoredPicture) -> bool {
        if !picture.score.is_finite() {
            return false;
        }
        let mut inner = self.lock();
        if !inner.open.contains_key(&id) {
            return false;
        }
        if inner
            .scored
            .get(&id)
            .is_some_and(|best| best.score >= picture.score)
        {
            return false;
        }
        inner.scored.insert(id, picture);
        while inner.scored.len() > MAX_SCORED {
            let Some(oldest) = inner.scored.keys().min().copied() else {
                break;
            };
            inner.scored.remove(&oldest);
        }
        true
    }

    /// The best-scored picture noted for event `id`
    /// ([`Self::note_scored_picture`]), also shortly after the event ended.
    pub fn scored_picture(&self, id: i64) -> Option<ScoredPicture> {
        self.lock().scored.get(&id).copied()
    }

    /// Tell clients about a stored event changed outside the hub (a
    /// bookmark's note or kept footage).
    pub fn changed(&self, record: EventRecord) {
        self.notify(EventPhase::Update, record);
    }

    /// End an open event now.
    pub fn end(&self, id: i64) -> Option<EventRecord> {
        self.end_at(id, now_ms())
    }

    /// End an open event at `end_ms` (never before it started).
    pub fn end_at(&self, id: i64, end_ms: i64) -> Option<EventRecord> {
        let mut record = self.lock().open.remove(&id)?;
        let end_ms = end_ms.max(record.start_ms);
        record.end_ms = Some(end_ms);
        self.write(Write::Update(record.clone(), end_ms));
        self.notify(EventPhase::End, record.clone());
        Some(record)
    }

    /// Events still going on.
    /// One open event as it is now.
    pub fn open_event(&self, id: i64) -> Option<EventRecord> {
        self.lock().open.get(&id).cloned()
    }

    pub fn open_events(&self) -> Vec<EventRecord> {
        let mut open: Vec<EventRecord> = self.lock().open.values().cloned().collect();
        open.sort_by_key(|record| record.id);
        open
    }

    /// Note that open events are still going on, so a backend that stops
    /// closes them at about the right time on its next start.
    pub fn touch_open(&self) {
        let ids: Vec<i64> = self.lock().open.keys().copied().collect();
        if !ids.is_empty() {
            self.write(Write::Touch(ids, now_ms()));
        }
    }

    /// Notices after `after`, waiting up to `timeout` for one. `after: None`
    /// only reports the current cursor.
    pub async fn wait(
        &self,
        boot: Option<&str>,
        after: Option<u64>,
        timeout: Duration,
    ) -> WaitResult {
        let mut latest = self.latest.subscribe();
        let current = *latest.borrow_and_update();
        let after = match (boot, after) {
            (Some(boot), _) if boot != self.boot => return self.reset(current),
            (_, None) => return self.result(current, Vec::new()),
            (_, Some(after)) if after > current => return self.reset(current),
            (_, Some(after)) => after,
        };
        if current == after {
            let waiting = Instant::now();
            let deadline = tokio::time::sleep(timeout.min(MAX_WAIT));
            tokio::pin!(deadline);
            loop {
                tokio::select! {
                    changed = latest.changed() => {
                        if changed.is_err() || *latest.borrow_and_update() > after {
                            break;
                        }
                    }
                    _ = &mut deadline => break,
                }
            }
            crate::stats::ipc_metrics::record_idle_wait(waiting.elapsed());
        }
        self.since(after)
    }

    /// Notices after `after`, without waiting.
    pub fn since(&self, after: u64) -> WaitResult {
        let inner = self.lock();
        let oldest = inner.recent.front().map_or(inner.seq + 1, |n| n.seq);
        if after + 1 < oldest {
            let seq = inner.seq;
            drop(inner);
            return self.reset(seq);
        }
        let notices = inner
            .recent
            .iter()
            .filter(|notice| notice.seq > after)
            .cloned()
            .collect();
        self.result(inner.seq, notices)
    }

    /// Wait until the writer stored everything sent so far (tests, shutdown).
    pub fn flush(&self) {
        let (done, finished) = mpsc::channel();
        self.write(Write::Flush(done));
        let _ = finished.recv_timeout(Duration::from_secs(5));
    }

    /// Await the writer barrier without blocking a Tokio worker. Used by
    /// history/image/acknowledgement RPCs; synchronous flush is for threads.
    pub async fn flush_async(&self) -> Result<(), &'static str> {
        let (done, finished) = tokio::sync::oneshot::channel();
        self.write(Write::FlushAsync(done));
        tokio::time::timeout(Duration::from_secs(5), finished)
            .await
            .map_err(|_| "Timed out waiting for the events writer")?
            .map_err(|_| "The events writer stopped")
    }

    fn result(&self, seq: u64, notices: Vec<EventNotice>) -> WaitResult {
        WaitResult {
            boot: self.boot.clone(),
            seq,
            reset: false,
            notices,
        }
    }

    fn reset(&self, seq: u64) -> WaitResult {
        WaitResult {
            reset: true,
            ..self.result(seq, Vec::new())
        }
    }

    fn notify(&self, phase: EventPhase, event: EventRecord) {
        let notice = {
            let mut inner = self.lock();
            inner.seq += 1;
            let notice = EventNotice {
                seq: inner.seq,
                phase,
                event,
            };
            inner.recent.push_back(notice.clone());
            while inner.recent.len() > RECENT_NOTICES {
                inner.recent.pop_front();
            }
            notice
        };
        tracing::info!(
            seq = notice.seq,
            id = notice.event.id,
            kind = notice.event.kind.as_str(),
            phase = ?notice.phase,
            cam_id = notice.event.camera_id.as_deref().unwrap_or("-"),
            "Event"
        );
        self.latest.send_replace(notice.seq);
        let _ = self.notices.send(notice);
    }

    fn write(&self, write: Write) {
        let sent = self
            .writer
            .lock()
            .map(|writer| writer.send(write).is_ok())
            .unwrap_or(false);
        if !sent {
            tracing::warn!("Events database writer stopped; event not stored");
        }
    }

    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

fn write_loop(db: &Arc<Mutex<rusqlite::Connection>>, writes: &mpsc::Receiver<Write>) {
    while let Ok(write) = writes.recv() {
        let Ok(conn) = db.lock() else {
            tracing::error!("Events database lock poisoned; events are no longer stored");
            return;
        };
        let result = match write {
            Write::Insert(record, seen) => store::insert(&conn, &record, seen),
            Write::Update(record, seen) => store::update(&conn, &record, seen),
            Write::Touch(ids, seen) => store::touch(&conn, &ids, seen),
            Write::Flush(done) => {
                let _ = done.send(());
                Ok(())
            }
            Write::FlushAsync(done) => {
                let _ = done.send(());
                Ok(())
            }
        };
        if let Err(error) = result {
            tracing::warn!(%error, "Could not store an event");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Over their space the oldest pictures go, their events stay, and a kept
    /// event's picture stays too.
    #[test]
    fn event_pictures_stay_within_their_space_oldest_first() {
        let root = std::env::temp_dir().join(format!("nw-pictures-{}", uuid::Uuid::new_v4()));
        let conn = crate::db::connection::open_in_memory().unwrap();
        let day = 24 * 60 * 60 * 1000;
        for id in 1..=20i64 {
            // The first ones as they were saved until now: no folder.
            let name = if id <= 5 {
                format!("{id}.jpg")
            } else {
                picture_name(id, id * day)
            };
            let path = crate::snapshot::picture_in(&root, &name).unwrap();
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, [0; 1000]).unwrap();
            conn.execute(
                "INSERT INTO events (id, ts, end_ts, last_ts, camera_id, event_type, source, thumbnail, kept) \
                 VALUES (?1, ?2, ?2, ?2, 'cam', 'motion', 'plugin', ?3, ?4)",
                rusqlite::params![id, id * day, name, id == 2],
            )
            .unwrap();
        }
        // A name that is not a picture's is never followed.
        std::fs::write(root.join("notes.txt"), b"mine").unwrap();
        conn.execute("UPDATE events SET thumbnail = '../nw.txt' WHERE id = 1", [])
            .unwrap();
        let db = Mutex::new(conn);
        assert_eq!(limit_pictures_in(&db, &root, 30_000).unwrap(), 0);
        assert_eq!(limit_pictures_in(&db, &root, 10_000).unwrap(), 12);
        let left: Vec<i64> = store::pictures(&db.lock().unwrap(), 0, 100)
            .unwrap()
            .iter()
            .map(|(id, _)| *id)
            .collect();
        assert_eq!(left, [1, 15, 16, 17, 18, 19, 20]);
        assert!(root.join("2.jpg").exists(), "a kept event's picture");
        assert!(root.join("notes.txt").exists());
        assert!(!root.join("3.jpg").exists() && !root.join(picture_name(6, 6 * day)).exists());
        let events: i64 = db
            .lock()
            .unwrap()
            .query_row("SELECT COUNT(*) FROM events", [], |r| r.get(0))
            .unwrap();
        assert_eq!(events, 20, "the events stay");
        assert_eq!(limit_pictures_in(&db, &root, 10_000).unwrap(), 0);
        assert!(
            !root.join("1970-01-07").exists(),
            "its empty day folder is gone"
        );
        std::fs::remove_dir_all(&root).unwrap();
    }

    fn hub() -> (EventHub, Arc<Mutex<rusqlite::Connection>>) {
        let db = Arc::new(Mutex::new(
            crate::db::connection::open_in_memory().expect("db"),
        ));
        (EventHub::new(Arc::clone(&db)), db)
    }

    fn motion(cam: &str) -> NewEvent {
        NewEvent::new(Some(cam.into()), EventKind::Motion, EventSource::Onvif)
    }

    #[test]
    fn events_are_numbered_stored_and_closed() {
        let (hub, db) = hub();
        let first = hub.start_at(motion("a"), 1_000);
        let second = hub.start_at(motion("b"), 2_000);
        assert_eq!(second.id, first.id + 1);
        assert_eq!(hub.open_events().len(), 2);
        let ended = hub.end_at(first.id, 500).expect("open");
        assert_eq!(ended.end_ms, Some(1_000), "never ends before it started");
        assert!(hub.end(first.id).is_none(), "already ended");
        hub.flush();
        let conn = db.lock().unwrap();
        let stored = store::get(&conn, first.id).unwrap().expect("stored");
        assert_eq!(stored.end_ms, Some(1_000));
        let open = store::get(&conn, second.id).unwrap().expect("stored");
        assert_eq!(open.end_ms, None);
    }

    #[test]
    fn the_best_scored_picture_of_an_open_event_is_kept() {
        let (hub, _db) = hub();
        let event = hub.start_at(motion("a"), 1_000);
        let at = |time_us: i64, score: f32| ScoredPicture {
            time_us,
            score,
            bbox: None,
        };
        assert_eq!(hub.scored_picture(event.id), None);
        assert!(hub.note_scored_picture(event.id, at(1_000_000, 0.5)));
        assert!(
            !hub.note_scored_picture(event.id, at(2_000_000, 0.5)),
            "a tie keeps the earlier picture"
        );
        assert!(!hub.note_scored_picture(event.id, at(3_000_000, 0.4)));
        assert!(!hub.note_scored_picture(event.id, at(3_000_000, f32::NAN)));
        assert!(hub.note_scored_picture(event.id, at(4_000_000, 0.9)));
        assert_eq!(hub.scored_picture(event.id), Some(at(4_000_000, 0.9)));
        hub.end(event.id);
        assert_eq!(
            hub.scored_picture(event.id),
            Some(at(4_000_000, 0.9)),
            "still known just after the end, for its picture"
        );
        assert!(
            !hub.note_scored_picture(event.id, at(5_000_000, 1.0)),
            "an ended event takes no more"
        );
        assert!(!hub.note_scored_picture(999, at(1, 1.0)), "unknown event");
        // Bounded: the oldest events' go first.
        let events: Vec<i64> = (0..MAX_SCORED + 5)
            .map(|_| hub.start_at(motion("b"), 2_000).id)
            .collect();
        for id in &events {
            assert!(hub.note_scored_picture(*id, at(1, 0.5)));
        }
        assert_eq!(hub.scored_picture(event.id), None);
        assert!(hub.scored_picture(events[4]).is_none());
        assert!(hub.scored_picture(events[5]).is_some());
    }

    #[test]
    fn a_new_hub_closes_events_the_last_run_left_open_and_continues_ids() {
        let (hub, db) = hub();
        let open = hub.start_at(motion("a"), 1_000);
        hub.flush();
        drop(hub);
        db.lock()
            .unwrap()
            .execute("UPDATE events SET last_ts = 4000 WHERE id = ?1", [open.id])
            .unwrap();
        let next = EventHub::new(Arc::clone(&db));
        let closed = store::get(&db.lock().unwrap(), open.id).unwrap().unwrap();
        assert_eq!(closed.end_ms, Some(4_000));
        assert_eq!(next.start(motion("a")).id, open.id + 1);
    }

    #[tokio::test]
    async fn wait_returns_notices_after_the_cursor() {
        let (hub, _db) = hub();
        let cursor = hub.wait(None, None, Duration::ZERO).await;
        assert_eq!((cursor.seq, cursor.reset), (0, false));
        let event = hub.instant(motion("a"), 10);
        let got = hub
            .wait(Some(hub.boot()), Some(cursor.seq), Duration::from_secs(1))
            .await;
        let phases: Vec<_> = got.notices.iter().map(|n| n.phase).collect();
        assert_eq!(phases, [EventPhase::Start, EventPhase::End]);
        assert_eq!(got.notices[1].event.id, event.id);
        assert_eq!(got.seq, 2);
        let other_run = hub.wait(Some("other"), Some(2), Duration::ZERO).await;
        assert!(other_run.reset);
    }

    #[tokio::test]
    async fn wait_wakes_when_an_event_arrives() {
        let (hub, _db) = hub();
        let hub = Arc::new(hub);
        let waiter = {
            let hub = Arc::clone(&hub);
            tokio::spawn(async move { hub.wait(None, Some(0), Duration::from_secs(10)).await })
        };
        tokio::time::sleep(Duration::from_millis(50)).await;
        hub.start(motion("a"));
        let got = tokio::time::timeout(Duration::from_secs(2), waiter)
            .await
            .expect("woke")
            .expect("joined");
        assert_eq!(got.notices.len(), 1);
    }

    #[test]
    fn a_cursor_older_than_the_kept_notices_starts_over() {
        let (hub, _db) = hub();
        for _ in 0..(RECENT_NOTICES + 10) {
            hub.update(-1, |_| {});
            hub.instant(motion("a"), 1);
        }
        assert!(hub.since(1).reset);
        assert!(!hub.since(hub.since(0).seq).reset);
    }
}
