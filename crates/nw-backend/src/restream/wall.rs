//! Smart streams on the desktop's video wall.
//!
//! A picture is made for the wall only for a tile the user plays
//! ([`super::streams::WallTile::play`]), while a desktop shows that tile
//! ([`super::composite::web::WebScreens::play`]). It is written into a frame
//! ring of its own (`smart_<id>`), which the desktop reads as it reads a
//! camera's; so is the picture of a stream made for a player or a browser
//! anyway. Otherwise the wall shows the stream's name, and one opened large
//! is laid out by the desktop from the cameras' own tiles: this says only
//! which cameras, and which of them are forward ([`WallScreens::watch`]), by
//! the same rules as the picture.
//!
//! A smart stream is not a camera: nothing here is in the camera list, the
//! view lease (`view.update`) or a camera's pipeline.
//!
//! A desktop asks again every few seconds (`restream.watch`): one that
//! crashes stops asking, and what was done for it ends with its lease.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use serde::Serialize;

use crate::shm::ring_buffer::ShmRingBufferWriter;

use super::activity::SharedActivity;
use super::composite::canvas::Canvas;
use super::composite::director::Director;
use super::composite::tiles::Snapshot;
use super::composite::{bring_forward, wanted};
use super::config::EnlargedStream;
use super::streams::CombinedStream;
use super::urls::ViewKind;

/// The longest a desktop may ask for at once.
pub const MAX_LEASE: Duration = Duration::from_secs(30);
/// A tile a desktop shows no more is still asked for this long: one that
/// moves to another page or window goes on there.
const LINGER: Duration = Duration::from_secs(1);
/// Desktops asking at once.
const MAX_CLIENTS: usize = 32;
/// Pictures handed over at once, whatever is asked for.
const MAX_RINGS: usize = 16;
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
    /// Whether the cameras' names are shown.
    pub show_names: bool,
}

struct Lease {
    ids: Vec<String>,
    /// Those of `ids` to make a picture of though nobody plays them.
    make: Vec<String>,
    open: Option<String>,
    until: Instant,
}

#[derive(Default)]
struct Inner {
    leases: HashMap<String, Lease>,
    /// Streams a desktop just stopped showing, until when they are asked for.
    left: HashMap<String, Instant>,
    /// Who is forward in each opened stream.
    directors: HashMap<String, Director>,
}

impl Inner {
    /// Forget leases that lapsed, and what was kept for them.
    fn tidy(&mut self, now: Instant) {
        self.leases.retain(|_, lease| lease.until > now);
        self.left.retain(|_, until| *until > now);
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
    /// Threads making each stream's picture now ([`Feed`]).
    feeds: Mutex<HashMap<String, usize>>,
    activity: Arc<SharedActivity>,
}

/// Held by a thread that makes a stream's picture: the ring goes with the
/// last of them, so that one may take over from another unseen.
pub(crate) struct Feed {
    screens: Arc<WallScreens>,
    id: String,
}

impl Drop for Feed {
    fn drop(&mut self) {
        let mut feeds = lock(&self.screens.feeds);
        let left = feeds.get(&self.id).map_or(0, |n| n.saturating_sub(1));
        if left > 0 {
            feeds.insert(self.id.clone(), left);
        } else {
            feeds.remove(&self.id);
            lock(&self.screens.rings).remove(&self.id);
        }
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl WallScreens {
    /// `activity`: the one every view of the streams goes by, so that they
    /// show the same cameras large.
    pub fn new(activity: Arc<SharedActivity>) -> Self {
        Self {
            activity,
            ..Self::default()
        }
    }

    /// `client` shows `streams` for the next `lease`, and has `open` large
    /// (with the cameras and its settings now).
    pub(crate) fn watch(
        &self,
        client: &str,
        streams: &[CombinedStream],
        open: Option<(&CombinedStream, &Snapshot)>,
        lease: Duration,
    ) -> Option<Opened> {
        let now = Instant::now();
        let mut inner = lock(&self.inner);
        let ids: Vec<String> = streams
            .iter()
            .filter(|stream| on_wall(stream))
            .map(|stream| stream.id.clone())
            .collect();
        let open = open.filter(|(stream, _)| on_wall(stream));
        if let Some(before) = inner.leases.remove(client) {
            let until = now + LINGER;
            let left = before.ids.into_iter().filter(|id| !ids.contains(id));
            inner.left.extend(left.map(|id| (id, until)));
        }
        inner.left.retain(|id, _| !ids.contains(id));
        if !(ids.is_empty() && open.is_none()) && inner.leases.len() < MAX_CLIENTS {
            inner.leases.insert(
                client.to_owned(),
                Lease {
                    ids,
                    make: Vec::new(),
                    open: open.map(|(stream, _)| stream.id.clone()),
                    until: now + lease.min(MAX_LEASE),
                },
            );
        }
        inner.tidy(now);
        let (stream, snapshot) = open.filter(|_| inner.leases.contains_key(client))?;
        let director = inner.directors.entry(stream.id.clone()).or_default();
        let forward = bring_forward(director, stream.kind, snapshot, &self.activity, now);
        let cameras = wanted(stream.kind, snapshot, &self.activity, &forward);
        Some(Opened {
            id: stream.id.clone(),
            cameras: cameras.into_iter().map(|camera| camera.id).collect(),
            forward,
            enlarged: snapshot.settings.enlarged,
            show_names: snapshot.settings.show_names,
        })
    }

    /// `client`, whose lease was just taken, wants the picture of `ids` for
    /// as long, though they are not set to play (opened large as one video).
    pub(crate) fn make(&self, client: &str, ids: Vec<String>) {
        if let Some(lease) = lock(&self.inner).leases.get_mut(client) {
            lease.make = ids;
            lease.make.retain(|id| lease.ids.contains(id));
        }
    }

    /// Whether any desktop wants the picture of `id` so.
    pub(crate) fn makes(&self, id: &str) -> bool {
        let now = Instant::now();
        let wanted = |lease: &Lease| lease.until > now && lease.make.iter().any(|one| one == id);
        lock(&self.inner).leases.values().any(wanted)
    }

    /// Whether a desktop shows the tile of `id` now.
    pub(crate) fn asked(&self, id: &str) -> bool {
        let now = Instant::now();
        let inner = lock(&self.inner);
        let leased = |lease: &Lease| lease.until > now && lease.ids.iter().any(|one| one == id);
        inner.leases.values().any(leased) || inner.left.get(id).is_some_and(|until| *until > now)
    }

    /// The caller makes the picture of `id` until it drops this.
    pub(crate) fn feed(self: &Arc<Self>, id: &str) -> Feed {
        *lock(&self.feeds).entry(id.to_owned()).or_default() += 1;
        Feed {
            screens: Arc::clone(self),
            id: id.to_owned(),
        }
    }

    /// `canvas` is the picture of `id` now: hand it to the desktops showing
    /// it. For the thread that makes it; costs nothing when there are none.
    pub(crate) fn show(&self, id: &str, canvas: &Canvas) {
        let shown = self.asked(id);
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

    /// Nothing is shown any more (the recorder stops).
    pub fn stop(&self) {
        {
            let mut inner = lock(&self.inner);
            inner.leases.clear();
            inner.left.clear();
        }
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

    #[test]
    fn a_picture_is_handed_over_only_to_a_desktop_that_asks() {
        let screens = Arc::new(WallScreens::default());
        let id = format!("test-{}", uuid::Uuid::new_v4());
        let stream: CombinedStream = serde_json::from_value(serde_json::json!({
            "id": id, "name": "Shop", "kind": "smart", "path": "shop", "wall": {"shown": true}
        }))
        .unwrap();
        let streams = [stream];
        let canvas = Canvas::new(64, 36);
        screens.show(&id, &canvas);
        assert_eq!(screens.rings(), 0, "nobody asks");
        let ask = |lease: Duration| screens.watch("ui", &streams, None, lease);
        ask(Duration::from_secs(10));
        screens.show(&id, &canvas);
        assert_eq!(screens.rings(), 1);
        // It moves from one window to another: nothing is made anew.
        screens.watch("ui", &[], None, Duration::from_secs(10));
        screens.show(&id, &canvas);
        assert_eq!(screens.rings(), 1);
        ask(Duration::from_secs(10));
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
