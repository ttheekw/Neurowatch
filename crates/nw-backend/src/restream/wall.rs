//! Smart streams on the desktop's video wall.
//!
//! A smart stream switched on for the wall is drawn into a frame ring of its
//! own (`smart_<id>`), which the desktop reads as it reads a camera's: no
//! encoding, no player, and restreaming may be off. It is not a camera:
//! nothing here is in the camera list, the view lease (`view.update`) or a
//! camera's pipeline.
//!
//! It is drawn only while a desktop asks for it (`restream.watch`, renewed
//! every few seconds): one that crashes stops asking and the drawing ends
//! with its lease. Each runs on a thread of its own that never waits on a
//! camera.

use std::collections::HashMap;
use std::sync::{Arc, Condvar, Mutex, PoisonError, Weak};
use std::time::{Duration, Instant};

use tokio_util::sync::CancellationToken;

use crate::events::EventHub;
use crate::shm::ring_buffer::ShmRingBufferWriter;

use super::activity::{self, SharedActivity};
use super::composite::canvas::Canvas;
use super::composite::tiles::ViewInputs;
use super::composite::{Drawing, Settings};
use super::streams::CombinedStream;
use super::urls::ViewKind;

/// The longest a desktop may ask for at once.
pub const MAX_LEASE: Duration = Duration::from_secs(30);
/// Desktops asking at once.
const MAX_CLIENTS: usize = 32;
/// Smart streams drawn at once, whatever is asked for.
const MAX_SCREENS: usize = 16;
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

struct Lease {
    ids: Vec<String>,
    until: Instant,
}

#[derive(Default)]
struct Inner {
    leases: HashMap<String, Lease>,
    /// The settings of each one being drawn, by id.
    screens: HashMap<String, Settings>,
    /// Ends the follower of motion and detections.
    follow: Option<CancellationToken>,
}

impl Inner {
    fn wanted(&self, id: &str, now: Instant) -> bool {
        self.leases
            .values()
            .any(|lease| lease.until > now && lease.ids.iter().any(|leased| leased == id))
    }

    fn unfollow_if_idle(&mut self) {
        if self.screens.is_empty() {
            if let Some(follow) = self.follow.take() {
                follow.cancel();
            }
        }
    }
}

/// The smart streams drawn for desktops now.
#[derive(Default)]
pub struct WallScreens {
    inner: Mutex<Inner>,
    /// Leases ended: a screen waiting for its next picture looks at once.
    changed: Condvar,
    activity: Arc<SharedActivity>,
}

impl WallScreens {
    fn inner(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// `client` shows exactly `streams` for the next `lease`. Call it on the
    /// runtime (it follows the events while anything is shown).
    pub(crate) fn watch(
        self: &Arc<Self>,
        client: &str,
        streams: &[CombinedStream],
        lease: Duration,
        inputs: &Arc<dyn ViewInputs>,
        hub: &EventHub,
    ) {
        let now = Instant::now();
        let mut inner = self.inner();
        inner.leases.retain(|_, lease| lease.until > now);
        let streams: Vec<&CombinedStream> = streams.iter().filter(|s| on_wall(s)).collect();
        if streams.is_empty() {
            inner.leases.remove(client);
            self.changed.notify_all();
            return;
        }
        if inner.leases.len() >= MAX_CLIENTS && !inner.leases.contains_key(client) {
            return;
        }
        inner.leases.insert(
            client.to_owned(),
            Lease {
                ids: streams.iter().map(|stream| stream.id.clone()).collect(),
                until: now + lease.min(MAX_LEASE),
            },
        );
        for stream in streams {
            if let Some(settings) = inner.screens.get(&stream.id) {
                *settings.lock().unwrap_or_else(PoisonError::into_inner) = stream.view.clone();
                continue;
            }
            if inner.screens.len() >= MAX_SCREENS {
                break;
            }
            if inner.follow.is_none() {
                let follow = CancellationToken::new();
                tokio::spawn(activity::follow(
                    hub.subscribe(),
                    Arc::clone(&self.activity),
                    follow.clone(),
                ));
                inner.follow = Some(follow);
            }
            let settings: Settings = Arc::new(Mutex::new(stream.view.clone()));
            let screen = Screen {
                id: stream.id.clone(),
                name: stream.name.clone(),
                settings: Arc::clone(&settings),
                inputs: Arc::clone(inputs),
                activity: Arc::clone(&self.activity),
                owner: Arc::downgrade(self),
            };
            let started = std::thread::Builder::new()
                .name("smart-wall".into())
                .spawn(move || screen.run());
            match started {
                Ok(_) => {
                    inner.screens.insert(stream.id.clone(), settings);
                }
                Err(error) => {
                    tracing::warn!(stream = %stream.name, %error, "A smart stream could not start on the video wall");
                }
            }
        }
        inner.unfollow_if_idle();
    }

    /// Nothing is shown any more (the recorder stops).
    pub fn stop(&self) {
        self.inner().leases.clear();
        self.changed.notify_all();
    }

    /// Smart streams being drawn now.
    pub fn running(&self) -> usize {
        self.inner().screens.len()
    }

    /// Wait until `next` while `id` is wanted; `false` once, when its thread
    /// must end. That is noticed at once: a recorder that stops is gone
    /// within a few hundredths of a second, and the ring must be gone too.
    fn goes_on(&self, id: &str, next: Instant) -> bool {
        let mut inner = self.inner();
        loop {
            let now = Instant::now();
            if !inner.wanted(id, now) {
                break;
            }
            let Some(wait) = next.checked_duration_since(now).filter(|w| !w.is_zero()) else {
                return true;
            };
            inner = self
                .changed
                .wait_timeout(inner, wait)
                .unwrap_or_else(PoisonError::into_inner)
                .0;
        }
        inner.screens.remove(id);
        inner.unfollow_if_idle();
        false
    }

    fn failed(&self, id: &str) {
        let mut inner = self.inner();
        inner.screens.remove(id);
        inner.unfollow_if_idle();
    }
}

/// One smart stream being drawn.
struct Screen {
    id: String,
    name: String,
    settings: Settings,
    inputs: Arc<dyn ViewInputs>,
    activity: Arc<SharedActivity>,
    owner: Weak<WallScreens>,
}

impl Screen {
    fn run(self) {
        let ring = ring_key(&self.id).ok_or_else(|| std::io::Error::other("an unusable id"));
        let mut ring = match ring.and_then(|key| ShmRingBufferWriter::create(&key)) {
            Ok(ring) => ring,
            Err(error) => {
                // Tried again with the desktop's next request.
                tracing::warn!(stream = %self.name, %error, "No shared memory for a smart stream on the video wall");
                if let Some(owner) = self.owner.upgrade() {
                    owner.failed(&self.id);
                }
                return;
            }
        };
        tracing::info!(stream = %self.name, "Smart stream on the video wall started");
        let mut drawing = Drawing::new(
            ViewKind::Smart,
            self.name.clone(),
            Arc::clone(&self.inputs),
            Arc::clone(&self.settings),
            Arc::clone(&self.activity),
        );
        let mut packed = Vec::new();
        let mut next = Instant::now();
        while self
            .owner
            .upgrade()
            .is_some_and(|o| o.goes_on(&self.id, next))
        {
            let now = Instant::now();
            let interval = drawing.interval();
            write(&mut ring, drawing.draw(now), &mut packed);
            next = (next + interval).max(Instant::now());
        }
        // Before the cameras' decoders, which take longer to end.
        drop(ring);
        tracing::info!(stream = %self.name, "Smart stream on the video wall stopped");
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
}
