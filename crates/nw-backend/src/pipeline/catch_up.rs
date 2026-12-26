//! A desktop view that starts at the present after a stream switch (a camera
//! made full screen goes from its sub to its main stream).
//!
//! A decoder can only start at a keyframe, and cameras send one as seldom as
//! every 12 s. So the view takes everything the hub kept since the last one
//! (`SubscriberPolicy::desktop_switch`), decodes it as fast as it can, and
//! shows nothing until it reaches the present: the tile keeps the picture it
//! had. A computer too slow for that within [`LIMIT`] starts the ordinary
//! way instead, at the camera's next keyframe.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use gstreamer::prelude::*;

/// Longest a view decodes out of sight before it starts the ordinary way.
/// Shorter than `decoder_health::STALL`.
pub(super) const LIMIT: Duration = Duration::from_secs(4);

/// A place among the views that catch up at the same time
/// (`AppState::catch_up_place`), given back when dropped.
pub type Place = Arc<()>;

pub(super) struct CatchUp {
    /// The hub's time of the newest picture it held at the start.
    until_ns: u64,
    began: Instant,
    /// Reached: pictures are shown from now on.
    reached: Arc<AtomicBool>,
    _place: Place,
}

impl CatchUp {
    pub fn new(until_ns: u64, place: Place) -> Self {
        Self {
            until_ns,
            began: Instant::now(),
            reached: Arc::default(),
            _place: place,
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
            gstreamer::PadProbeReturn::Remove
        });
    }
}
