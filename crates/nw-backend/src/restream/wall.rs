//! Smart streams on the desktop's video wall.
//!
//! No picture is made for the wall. While a stream is being made for a
//! player anyway, its picture is also written into a frame ring of its own
//! (`smart_<id>`), which the desktop reads as it reads a camera's. Otherwise
//! the wall shows the stream's name, and one opened large is laid out by the
//! desktop from the cameras' own tiles: this says only which cameras, and
//! which of them are forward ([`WallScreens::watch`]), by the same rules as
//! the picture.
//!
//! A smart stream is not a camera: nothing here is in the camera list, the
//! view lease (`view.update`) or a camera's pipeline.
//!
//! A desktop asks again every few seconds (`restream.watch`): one that
//! crashes stops asking, and what was done for it ends with its lease.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use nw_core::event::EventNotice;
use serde::Serialize;
use tokio_util::sync::CancellationToken;

use crate::events::EventHub;
use crate::shm::ring_buffer::ShmRingBufferWriter;

use super::activity::{self, SharedActivity};
use super::composite::canvas::Canvas;
use super::composite::director::Director;
use super::composite::tiles::Snapshot;
use super::composite::{bring_forward, wanted};
use super::config::EnlargedStream;
use super::streams::CombinedStream;
use super::urls::ViewKind;

/// The longest a desktop may ask for at once.
pub const MAX_LEASE: Duration = Duration::from_secs(30);
/// Desktops asking at once.
const MAX_CLIENTS: usize = 32;
/// Pictures handed over at once, whatever is asked for.
const MAX_RINGS: usize = 16;
/// How often the feed of events checks that a desktop still asks.
const IDLE_CHECK: Duration = Duration::from_secs(2);
/// The canvas's colours (BT.601, limited range) for the desktop's shader.
const NV12_DESCRIPTOR: u32 = 1;

/// The frame ring of the smart stream `id`; `None` for an id the settings
/// file could not have got from NeuroWatch (it becomes part of a file name).
pub fn ring_key(id: &str) -> Option<String> {
    let safe = (1..=64).contains(&id.len())
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_');
    safe.then(|| format!("smart_{id}"))
}

/// Whether `stream` belongs on the wall.
pub fn on_wall(stream: &CombinedStream) -> bool {
    stream.wall.shown && stream.kind == ViewKind::Smart && ring_key(&stream.id).is_some()
}

/// A smart stream a desktop lays out itself.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Opened {
    pub id: String,
    /// The cameras to show, in order.
    pub cameras: Vec<String>,
    /// Those to show large, in the order they came forward.
    pub forward: Vec<String>,
    /// Which stream a large one shows.
    pub enlarged: EnlargedStream,
}

struct Lease {
    ids: Vec<String>,
    open: Option<String>,
    until: Instant,
}

#[derive(Default)]
struct Inner {
    leases: HashMap<String, Lease>,
    /// Who is forward in each opened stream.
    directors: HashMap<String, Director>,
    /// The events are followed ([`SharedActivity`]).
    following: bool,
}

impl Inner {
    /// Forget leases that lapsed, and what was kept for them.
    fn tidy(&mut self, now: Instant) {
        self.leases.retain(|_, lease| lease.until > now);
        let leases = &self.leases;
        self.directors
            .retain(|id, _| leases.values().any(|lease| lease.open.as_ref() == Some(id)));
    }
}

/// What desktops show of the smart streams now.
#[derive(Default)]
pub struct WallScreens {
    inner: Mutex<Inner>,
    /// Pictures handed over, by stream. Here and not with the threads that
    /// make them: a recorder that stops is gone before those have ended, and
    /// would leave the ring in memory.
    rings: Mutex<HashMap<String, (ShmRingBufferWriter, Vec<u8>)>>,
    activity: Arc<SharedActivity>,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl WallScreens {
    /// `client` shows `streams` for the next `lease`, and has `open` large
    /// (with the cameras and its settings now). Call it on the runtime: the
    /// events are followed while anything is shown.
    pub(crate) fn watch(
        self: &Arc<Self>,
        client: &str,
        streams: &[CombinedStream],
        open: Option<(&CombinedStream, &Snapshot)>,
        lease: Duration,
        hub: &EventHub,
    ) -> Option<Opened> {
        let now = Instant::now();
        let mut inner = lock(&self.inner);
        let ids: Vec<String> = streams
            .iter()
            .filter(|stream| on_wall(stream))
            .map(|stream| stream.id.clone())
            .collect();
        let open = open.filter(|(stream, _)| on_wall(stream));
        inner.leases.remove(client);
        if !(ids.is_empty() && open.is_none()) && inner.leases.len() < MAX_CLIENTS {
            inner.leases.insert(
                client.to_owned(),
                Lease {
                    ids,
                    open: open.map(|(stream, _)| stream.id.clone()),
                    until: now + lease.min(MAX_LEASE),
                },
            );
        }
        inner.tidy(now);
        if !inner.leases.is_empty() && !inner.following {
            inner.following = true;
            tokio::spawn(Arc::clone(self).follow(hub.subscribe()));
        }
        let (stream, snapshot) = open.filter(|_| inner.leases.contains_key(client))?;
        let director = inner.directors.entry(stream.id.clone()).or_default();
        let forward = bring_forward(director, stream.kind, snapshot, &self.activity, now);
        let cameras = wanted(stream.kind, snapshot, &self.activity, &forward);
        Some(Opened {
            id: stream.id.clone(),
            cameras: cameras.into_iter().map(|camera| camera.id).collect(),
            forward,
            enlarged: snapshot.settings.enlarged,
        })
    }

    /// Follow the events until no desktop asks any more.
    async fn follow(self: Arc<Self>, notices: tokio::sync::broadcast::Receiver<EventNotice>) {
        let feed = activity::follow(
            notices,
            Arc::clone(&self.activity),
            CancellationToken::new(),
        );
        tokio::pin!(feed);
        loop {
            tokio::select! {
                () = &mut feed => {
                    lock(&self.inner).following = false;
                    return;
                }
                () = tokio::time::sleep(IDLE_CHECK) => {
                    let mut inner = lock(&self.inner);
                    inner.tidy(Instant::now());
                    if inner.leases.is_empty() {
                        inner.following = false;
                        return;
                    }
                }
            }
        }
    }

    /// `canvas` is the picture of `id` now: hand it to the desktops showing
    /// it. For the thread that makes it; costs nothing when there are none.
    pub(crate) fn show(&self, id: &str, canvas: &Canvas) {
        let now = Instant::now();
        let shown = lock(&self.inner)
            .leases
            .values()
            .any(|lease| lease.until > now && lease.ids.iter().any(|leased| leased == id));
        let mut rings = lock(&self.rings);
        if !shown {
            rings.remove(id);
            return;
        }
        if !rings.contains_key(id) {
            if rings.len() >= MAX_RINGS {
                return;
            }
            let ring = ring_key(id).map(|key| ShmRingBufferWriter::create(&key));
            match ring {
                Some(Ok(ring)) => {
                    rings.insert(id.to_owned(), (ring, Vec::new()));
                }
                Some(Err(error)) => {
                    tracing::debug!(stream = %id, %error, "No shared memory for a smart stream on the video wall");
                    return;
                }
                None => return,
            }
        }
        if let Some((ring, packed)) = rings.get_mut(id) {
            write(ring, canvas, packed);
        }
    }

    /// The pictures of `id` are over.
    pub(crate) fn ended(&self, id: &str) {
        lock(&self.rings).remove(id);
    }

    /// Nothing is shown any more (the recorder stops).
    pub fn stop(&self) {
        lock(&self.inner).leases.clear();
        lock(&self.rings).clear();
    }

    /// Pictures handed over now (tests).
    #[cfg(test)]
    pub(crate) fn rings(&self) -> usize {
        lock(&self.rings).len()
    }
}

/// Hand `canvas` to the desktop in the format it reads.
fn write(ring: &mut ShmRingBufferWriter, canvas: &Canvas, packed: &mut Vec<u8>) -> bool {
    let (width, height) = (canvas.width(), canvas.height());
    let [luma, u, v] = canvas.image().planes;
    let row = width as usize;
    packed.clear();
    if ring.accepts_nv12() {
        packed.extend(u.iter().zip(v).flat_map(|(u, v)| [*u, *v]));
        return ring.write_nv12_frame(width, height, [row, row], [luma, packed], NV12_DESCRIPTOR);
    }
    packed.reserve(luma.len().saturating_mul(3));
    let half = (row / 2).max(1);
    for (y, line) in luma.chunks_exact(row.max(1)).enumerate() {
        let chroma = u.chunks_exact(half).nth(y / 2).unwrap_or_default();
        let chroma = chroma
            .iter()
            .zip(v.chunks_exact(half).nth(y / 2).unwrap_or_default());
        for (pair, (u, v)) in line.chunks(2).zip(chroma) {
            for y in pair {
                packed.extend(rgb(*y, *u, *v));
            }
        }
    }
    ring.write_frame(width, height, row.saturating_mul(3), packed)
}

/// The opposite of [`super::composite::canvas::Yuv::from_rgb`].
fn rgb(y: u8, u: u8, v: u8) -> [u8; 3] {
    let (y, u, v) = (
        298 * (i32::from(y) - 16) + 128,
        i32::from(u) - 128,
        i32::from(v) - 128,
    );
    [y + 409 * v, y - 100 * u - 208 * v, y + 516 * u]
        .map(|value| u8::try_from((value >> 8).clamp(0, 255)).unwrap_or(0))
}

#[cfg(test)]
mod tests {
    use super::super::composite::canvas::Yuv;
    use super::*;

    #[test]
    fn colours_survive_the_way_to_the_wall() {
        for (r, g, b) in [(0, 0, 0), (255, 255, 255), (200, 40, 60), (20, 120, 220)] {
            let Yuv { y, u, v } = Yuv::from_rgb(r, g, b);
            let back = rgb(y, u, v);
            let off = |a: u8, b: u8| a.abs_diff(b);
            assert!(
                off(back[0], r) <= 4 && off(back[1], g) <= 4 && off(back[2], b) <= 4,
                "{r} {g} {b}: {back:?}"
            );
        }
    }

    #[test]
    fn a_ring_is_named_only_after_a_plain_id() {
        assert_eq!(ring_key("a-1_B").as_deref(), Some("smart_a-1_B"));
        for id in ["", "../x", "a/b", "a b", &"x".repeat(65)] {
            assert_eq!(ring_key(id), None, "{id}");
        }
    }

    #[tokio::test]
    async fn a_picture_is_handed_over_only_to_a_desktop_that_asks() {
        let screens = Arc::new(WallScreens::default());
        let database = crate::db::connection::open_in_memory().unwrap();
        let hub = EventHub::new(Arc::new(Mutex::new(database)));
        let id = format!("test-{}", uuid::Uuid::new_v4());
        let stream: CombinedStream = serde_json::from_value(serde_json::json!({
            "id": id, "name": "Shop", "kind": "smart", "path": "shop", "wall": {"shown": true}
        }))
        .unwrap();
        let streams = [stream];
        let canvas = Canvas::new(64, 36);
        screens.show(&id, &canvas);
        assert_eq!(screens.rings(), 0, "nobody asks");
        let ask = |lease: Duration| screens.watch("ui", &streams, None, lease, &hub);
        ask(Duration::from_secs(10));
        screens.show(&id, &canvas);
        assert_eq!(screens.rings(), 1);
        // The desktop crashed: with its lease the picture goes.
        ask(Duration::from_millis(20));
        std::thread::sleep(Duration::from_millis(40));
        screens.show(&id, &canvas);
        assert_eq!(screens.rings(), 0);
        // The recorder stops: nothing is left in memory, though the thread
        // that makes the picture has not ended.
        ask(Duration::from_secs(10));
        screens.show(&id, &canvas);
        #[cfg(target_os = "linux")]
        let path = crate::shm::ring_buffer::ring_path(&format!("smart_{id}"));
        #[cfg(target_os = "linux")]
        assert!(std::path::Path::new(&path).exists());
        screens.stop();
        screens.show(&id, &canvas);
        assert_eq!(screens.rings(), 0);
        #[cfg(target_os = "linux")]
        assert!(!std::path::Path::new(&path).exists());
    }
}
