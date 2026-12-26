//! A desktop view that starts at the present on a connection that is already
//! open: a camera made full screen (its main stream, being recorded), and the
//! wall's other tiles when it goes back, or on another page.
//!
//! A decoder can only start at a keyframe, and cameras send one as seldom as
//! every 12 s. So the view takes everything the hub kept since the last one
//! (`SubscriberPolicy::desktop_catch_up`), decodes it as fast as it can, and
//! shows nothing until it reaches the present: the tile keeps the picture it
//! had. A computer too slow for that within [`LIMIT`] starts the ordinary
//! way instead, at the camera's next keyframe.

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use gstreamer::prelude::*;

/// Longest a view decodes out of sight before it starts the ordinary way.
/// Shorter than `decoder_health::STALL`.
pub(super) const LIMIT: Duration = Duration::from_secs(4);

/// Tiles that catch up at the same time: a page of 64 must not decode 64
/// backlogs at once. The others keep their last picture until their turn.
const TILES: usize = 8;
/// More for the cameras the user just switched, which never wait for a page.
const SWITCHED: usize = 4;
/// Longest a tile waits for its turn before it starts the ordinary way.
pub(super) const TURN: Duration = Duration::from_secs(1);

/// The places of the views that catch up at the same time.
#[derive(Clone, Default)]
pub struct Places(Arc<AtomicUsize>);

/// One of them, given back when dropped.
pub struct Place(Arc<AtomicUsize>);

impl Places {
    /// A place now, if one is free (`switched`: for a camera whose stream the
    /// user just changed).
    pub fn take(&self, switched: bool) -> Option<Place> {
        let limit = if switched { TILES + SWITCHED } else { TILES };
        let place = Place(Arc::clone(&self.0));
        // Counted first; dropping `place` takes it back when there was none.
        (self.0.fetch_add(1, Ordering::AcqRel) < limit).then_some(place)
    }

    #[cfg(test)]
    pub fn taken(&self) -> usize {
        self.0.load(Ordering::Acquire)
    }
}

impl Drop for Place {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

pub(super) struct CatchUp {
    /// The hub's time of the newest picture it held at the start.
    until_ns: u64,
    began: Instant,
    /// Reached: pictures are shown from now on.
    reached: Arc<AtomicBool>,
    /// Given back the moment it is reached, for the next tile.
    place: Arc<Mutex<Option<Place>>>,
}

impl CatchUp {
    pub fn new(until_ns: u64, place: Place) -> Self {
        Self {
            until_ns,
            began: Instant::now(),
            reached: Arc::default(),
            place: Arc::new(Mutex::new(Some(place))),
        }
    }

    pub fn reached(&self) -> bool {
        self.reached.load(Ordering::Acquire)
    }

    pub fn elapsed(&self) -> Duration {
        self.began.elapsed()
    }

    pub fn too_slow(&self, limit: Duration) -> bool {
        !self.reached() && self.elapsed() >= limit
    }

    /// Keep decoded pictures out of sight (off the ring, the plugins and the
    /// taps) until the present: past `until_ns`, with nothing left waiting in
    /// `input`. `first_ns` is the hub's time of the first unit, which the
    /// feed puts at 0 (or a picture or two after it, with B-frames). Install before the preview's own gate, on the same pad.
    pub fn hide_until_reached(
        &self,
        pad: &gstreamer::Pad,
        input: gstreamer_app::AppSrc,
        first_ns: u64,
    ) {
        let reached = Arc::clone(&self.reached);
        let place = Arc::clone(&self.place);
        let until = gstreamer::ClockTime::from_nseconds(self.until_ns.saturating_sub(first_ns));
        pad.add_probe(gstreamer::PadProbeType::BUFFER, move |_, info| {
            if reached.load(Ordering::Acquire) {
                return gstreamer::PadProbeReturn::Remove;
            }
            let Some(buffer) = info.buffer() else {
                return gstreamer::PadProbeReturn::Ok;
            };
            // A picture without a time cannot be judged: show it.
            let old = buffer.pts().is_some_and(|pts| pts < until);
            if old || input.current_level_bytes() > 0 {
                return gstreamer::PadProbeReturn::Handled;
            }
            reached.store(true, Ordering::Release);
            place.lock().unwrap_or_else(|p| p.into_inner()).take();
            gstreamer::PadProbeReturn::Remove
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_page_takes_turns_and_a_switched_camera_does_not_wait_for_it() {
        let places = Places::default();
        let page: Vec<_> = std::iter::from_fn(|| places.take(false)).collect();
        assert_eq!(page.len(), TILES);
        let switched: Vec<_> = std::iter::from_fn(|| places.take(true)).collect();
        assert_eq!(switched.len(), SWITCHED);
        drop(page);
        assert_eq!(places.taken(), SWITCHED);
        assert!(places.take(false).is_some(), "the next tile's turn");
    }
}
