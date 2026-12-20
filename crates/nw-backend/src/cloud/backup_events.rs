//! Event clips for Cloud Backup: which of a camera's units are sent when its
//! plan backs up only what happens ([`BackupMode::Events`]).
//!
//! [`EventGate`] is pure: units and the camera's motion and detection events
//! go in, [`Output`]s come out, and the capture (`backup.rs`) applies them to
//! the camera's sealed track. A continuous plan has no gate at all: its
//! units go to the track as before, nothing is buffered and no event is
//! followed.
//!
//! # A clip
//!
//! - **Between clips** the units are held in a pre-roll buffer and nothing is
//!   sent. The buffer always starts at a video keyframe and keeps the last
//!   keyframe at or before the pre-roll's start, so a clip can begin where
//!   the pre-roll does; older picture groups are dropped. It is also capped
//!   in bytes and units ([`PRE_ROLL_MAX_BYTES`], [`PRE_ROLL_MAX_UNITS`]): a
//!   stream too large or too fast for the cap keeps only its newest picture
//!   groups, and one picture group over the cap is dropped whole (the clip
//!   then starts at the next keyframe), so memory stays bounded whatever the
//!   camera sends.
//! - **An event starts** (or is first seen): the buffer is sent from the
//!   earliest keyframe in `[start − pre-roll, start]`. With none there, it is
//!   sent from the last keyframe before that window (a long picture group:
//!   the clip starts a little earlier), else from the first keyframe after
//!   it. Pictures before that keyframe are dropped, and so is sound from
//!   before its time. An empty buffer waits for the next keyframe.
//! - **While any event is open**, and until the post-roll after the last one
//!   ended, units are sent as they arrive. An event that starts before then
//!   continues the same clip: overlapping and back-to-back events make one
//!   clip.
//! - **After the post-roll** the clip goes on to the next keyframe (at most
//!   [`CLOSE_GRACE_US`] longer), so it ends at a picture group's boundary,
//!   and then [`Output::EndClip`] finishes the sealed object at once. The
//!   keyframe that ended it starts the pre-roll buffer, so a clip that
//!   follows within the pre-roll continues exactly where this one ended.
//! - **Time between clips** that was not sent is reported once the next clip
//!   starts, as [`Output::LeftOut`] (a protocol `Gap` that names no unit
//!   numbers: the ingest gives up nothing). Footage that follows on without
//!   a hole reports none.
//!
//! Times are the units' `time_us` and the events' times, both the
//! recorder's wall clock (µs since the Unix epoch).
use std::collections::{BTreeSet, VecDeque};

use nw_backup_protocol::frame::{flags, MediaKind, MediaUnit};
use nw_backup_protocol::ticket::{clamp_post_roll, clamp_pre_roll, BackupMode, CameraGrant};

/// The most a camera's pre-roll buffer holds, in bytes.
pub const PRE_ROLL_MAX_BYTES: usize = 32 * 1024 * 1024;
/// The most a camera's pre-roll buffer holds, in units (video and sound).
pub const PRE_ROLL_MAX_UNITS: usize = 20_000;
/// After its post-roll a clip goes on to the next keyframe, at most this
/// much longer (a camera whose keyframes stopped still ends its clips).
pub const CLOSE_GRACE_US: i64 = 10_000_000;
/// Open events followed per camera; more are not added (the clip goes on
/// while any is open).
const MAX_OPEN_EVENTS: usize = 256;
const US_PER_S: i64 = 1_000_000;

/// How a camera backed up as event clips is clipped.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ClipSettings {
    /// Kept before an event starts, µs.
    pub pre_roll_us: i64,
    /// Kept after the last open event ends, µs.
    pub post_roll_us: i64,
}

impl ClipSettings {
    /// The clipping a grant asks for; `None`: continuous (no gate).
    pub fn for_grant(grant: &CameraGrant) -> Option<Self> {
        match grant.mode {
            BackupMode::Continuous => None,
            BackupMode::Events => Some(Self::seconds(
                grant.pre_roll_seconds(),
                grant.post_roll_seconds(),
            )),
        }
    }

    /// Rolls in seconds, clamped to what a recorder keeps.
    pub fn seconds(pre_roll_s: u32, post_roll_s: u32) -> Self {
        Self {
            pre_roll_us: i64::from(clamp_pre_roll(Some(pre_roll_s))) * US_PER_S,
            post_roll_us: i64::from(clamp_post_roll(Some(post_roll_s))) * US_PER_S,
        }
    }

    pub fn pre_roll_s(&self) -> u32 {
        u32::try_from(self.pre_roll_us / US_PER_S).unwrap_or(0)
    }

    pub fn post_roll_s(&self) -> u32 {
        u32::try_from(self.post_roll_us / US_PER_S).unwrap_or(0)
    }
}

/// What the capture does with its sealed track, in order.
#[derive(Debug, Clone, PartialEq)]
pub enum Output {
    /// Seal this unit.
    Unit(MediaUnit),
    /// A clip ended: finish the object being sealed now.
    EndClip,
    /// This time was not sent (between clips): report it.
    LeftOut { from_us: i64, to_us: i64 },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Phase {
    /// Between clips: units go to the pre-roll buffer.
    Idle,
    /// A clip started with nothing to start it from: waiting for a keyframe.
    Starting,
    /// Sending.
    Open,
}

/// One camera's event-clip gate (see the module docs).
#[derive(Debug)]
pub struct EventGate {
    settings: ClipSettings,
    phase: Phase,
    /// Events going on now (their ids).
    open: BTreeSet<i64>,
    /// When the post-roll after the last ended event ends.
    until_us: i64,
    /// The newest unit time seen.
    newest_us: i64,
    /// The time of the newest unit sent.
    last_sent_us: Option<i64>,
    /// Where footage stopped being sent: the start of the time a next clip
    /// reports as left out (`None`: nothing was sent before).
    gap_from_us: Option<i64>,
    /// Units held back since `gap_from_us` were dropped (a real hole).
    lost: bool,
    pre_roll: PreRoll,
}

impl EventGate {
    /// A gate for a camera whose backup starts as event clips, nothing sent
    /// before.
    pub fn new(settings: ClipSettings) -> Self {
        Self {
            settings,
            phase: Phase::Idle,
            open: BTreeSet::new(),
            until_us: i64::MIN,
            newest_us: i64::MIN,
            last_sent_us: None,
            gap_from_us: None,
            lost: false,
            pre_roll: PreRoll::default(),
        }
    }

    /// A gate taking over from continuous backup at `now_us`: the object
    /// being sealed is finished, and the time until the first clip is
    /// reported as left out.
    pub fn after_continuous(settings: ClipSettings, now_us: i64, out: &mut Vec<Output>) -> Self {
        let mut gate = Self::new(settings);
        gate.gap_from_us = Some(now_us);
        gate.last_sent_us = Some(now_us);
        out.push(Output::EndClip);
        gate
    }

    pub fn settings(&self) -> ClipSettings {
        self.settings
    }

    /// New rolls (a renewed ticket): they apply from the next unit and event.
    pub fn set_settings(&mut self, settings: ClipSettings) {
        self.settings = settings;
    }

    /// Whether a clip is going on (sending, or waiting for its keyframe).
    pub fn in_clip(&self) -> bool {
        self.phase != Phase::Idle
    }

    /// The events this gate takes as going on.
    pub fn open_events(&self) -> Vec<i64> {
        self.open.iter().copied().collect()
    }

    /// Bytes and units held in the pre-roll buffer.
    pub fn held(&self) -> (usize, usize) {
        (self.pre_roll.bytes, self.pre_roll.units.len())
    }

    /// An event of the camera started at `start_us`, or is seen going on
    /// (an update of one not seen starting).
    pub fn event_started(&mut self, id: i64, start_us: i64, out: &mut Vec<Output>) {
        if self.open.len() < MAX_OPEN_EVENTS {
            self.open.insert(id);
        }
        // Even an event not followed (too many open) gives its post-roll.
        self.until_us = self
            .until_us
            .max(start_us.saturating_add(self.settings.post_roll_us));
        if self.phase == Phase::Idle {
            self.begin(start_us, out);
        }
    }

    /// An event ended at `end_us`. One not seen starting (it started and
    /// ended between two looks) is a clip of its own if its post-roll is not
    /// over yet.
    pub fn event_ended(&mut self, id: i64, start_us: i64, end_us: i64, out: &mut Vec<Output>) {
        let end_us = end_us.max(start_us);
        let tail = end_us.saturating_add(self.settings.post_roll_us);
        if !self.open.remove(&id) {
            if self.newest_us != i64::MIN && tail < self.newest_us {
                return;
            }
            if self.phase == Phase::Idle {
                self.begin(start_us, out);
            }
        }
        self.until_us = self.until_us.max(tail);
    }

    /// One unit of the camera (video or its sound), in arrival order.
    pub fn unit(&mut self, unit: MediaUnit, out: &mut Vec<Output>) {
        self.newest_us = self.newest_us.max(unit.time_us);
        match self.phase {
            Phase::Open => {
                if self.wants(unit.time_us) {
                    self.send(unit, out);
                } else if video_keyframe(&unit)
                    || unit.time_us > self.until_us.saturating_add(CLOSE_GRACE_US)
                {
                    self.close(out);
                    self.hold(unit);
                } else {
                    // Finishing the picture group.
                    self.send(unit, out);
                }
            }
            Phase::Starting => {
                if !self.wants(unit.time_us) {
                    // Over before a keyframe came: nothing was sent.
                    self.phase = Phase::Idle;
                    self.hold(unit);
                } else if video_keyframe(&unit) {
                    self.phase = Phase::Open;
                    let hole = self.report_left_out(unit.time_us, out);
                    self.send(discontinuity(unit, hole), out);
                } else {
                    // Nothing decodes before a keyframe.
                    self.lost = true;
                }
            }
            Phase::Idle => self.hold(unit),
        }
    }

    /// The capture made a new track (a new connection or codec): what is
    /// held was for the old one. The next unit it gives is a keyframe.
    pub fn new_track(&mut self) {
        if self.pre_roll.clear() > 0 {
            self.lost = true;
        }
    }

    /// The plan went back to continuous at `now_us`: what the pre-roll holds
    /// is sent (from its keyframe) and the gate ends; units go straight to
    /// the track again.
    pub fn into_continuous(mut self, now_us: i64, out: &mut Vec<Output>) {
        match self.phase {
            Phase::Open => {}
            Phase::Starting => {
                self.report_left_out(now_us, out);
            }
            Phase::Idle => {
                if !self.flush(i64::MIN, i64::MAX, out) {
                    self.report_left_out(now_us, out);
                }
            }
        }
    }

    /// Whether a unit at `time_us` belongs to the clip going on.
    fn wants(&self, time_us: i64) -> bool {
        !self.open.is_empty() || time_us <= self.until_us
    }

    /// A clip starts for an event at `start_us`.
    fn begin(&mut self, start_us: i64, out: &mut Vec<Output>) {
        let from = start_us.saturating_sub(self.settings.pre_roll_us);
        if self.flush(from, start_us, out) {
            self.phase = Phase::Open;
        } else {
            self.phase = Phase::Starting;
        }
    }

    /// Sends the pre-roll buffer from its keyframe for `[from, to]` (module
    /// docs); false when it holds none.
    fn flush(&mut self, from_us: i64, to_us: i64, out: &mut Vec<Output>) -> bool {
        let Some(start) = self.pre_roll.start_for(from_us, to_us) else {
            if self.pre_roll.clear() > 0 {
                self.lost = true;
            }
            return false;
        };
        let (dropped, units) = self.pre_roll.take_from(start);
        if dropped > 0 {
            self.lost = true;
        }
        let Some(first_us) = units.first().map(|unit| unit.time_us) else {
            return false;
        };
        let hole = self.report_left_out(first_us, out);
        let mut first = true;
        for unit in units {
            if first {
                first = false;
                self.send(discontinuity(unit, hole), out);
            } else if unit.media == MediaKind::Audio && unit.time_us < first_us {
                // Sound from before the clip's first picture.
            } else {
                self.send(unit, out);
            }
        }
        true
    }

    /// Reports the time not sent before a clip whose first unit is at
    /// `first_us`; true when there was a hole.
    fn report_left_out(&mut self, first_us: i64, out: &mut Vec<Output>) -> bool {
        let lost = std::mem::take(&mut self.lost);
        let Some(from_us) = self.gap_from_us.take() else {
            return false;
        };
        if lost && first_us > from_us {
            out.push(Output::LeftOut {
                from_us,
                to_us: first_us,
            });
            return true;
        }
        false
    }

    fn send(&mut self, unit: MediaUnit, out: &mut Vec<Output>) {
        self.last_sent_us = Some(
            self.last_sent_us
                .map_or(unit.time_us, |t| t.max(unit.time_us)),
        );
        out.push(Output::Unit(unit));
    }

    fn close(&mut self, out: &mut Vec<Output>) {
        out.push(Output::EndClip);
        self.phase = Phase::Idle;
        self.gap_from_us = self.last_sent_us;
        self.lost = false;
    }

    /// Between clips: into the pre-roll buffer, trimmed to the pre-roll and
    /// its caps.
    fn hold(&mut self, unit: MediaUnit) {
        if !self.pre_roll.push(unit) {
            self.lost = true;
        }
        let horizon = self.newest_us.saturating_sub(self.settings.pre_roll_us);
        if self.pre_roll.trim(horizon) > 0 {
            self.lost = true;
        }
        if self.pre_roll.cap(PRE_ROLL_MAX_BYTES, PRE_ROLL_MAX_UNITS) > 0 {
            self.lost = true;
        }
    }
}

fn video_keyframe(unit: &MediaUnit) -> bool {
    unit.media == MediaKind::Video && unit.keyframe()
}

/// A clip's first unit after a hole says so (the sealer starts a new object).
fn discontinuity(mut unit: MediaUnit, hole: bool) -> MediaUnit {
    if hole && unit.media == MediaKind::Video {
        unit.flags |= flags::DISCONTINUITY;
    }
    unit
}

/// The units held between clips: always starting at a video keyframe.
#[derive(Debug, Default)]
struct PreRoll {
    units: VecDeque<MediaUnit>,
    /// Positions of the video keyframes (counted from the first unit ever
    /// held, see `front`).
    keyframes: VecDeque<u64>,
    /// The position of `units[0]`.
    front: u64,
    bytes: usize,
}

impl PreRoll {
    /// Holds `unit`; false when it is dropped (nothing before a keyframe is).
    fn push(&mut self, unit: MediaUnit) -> bool {
        let keyframe = video_keyframe(&unit);
        if self.units.is_empty() && !keyframe {
            return false;
        }
        if keyframe {
            self.keyframes
                .push_back(self.front + self.units.len() as u64);
        }
        self.bytes = self.bytes.saturating_add(unit.data.len());
        self.units.push_back(unit);
        true
    }

    fn time_at(&self, position: u64) -> Option<i64> {
        let index = usize::try_from(position.checked_sub(self.front)?).ok()?;
        self.units.get(index).map(|unit| unit.time_us)
    }

    /// Drops picture groups no longer needed for a pre-roll starting at
    /// `horizon_us`: those before the last keyframe at or before it.
    /// Returns the units dropped.
    fn trim(&mut self, horizon_us: i64) -> usize {
        let mut dropped = 0;
        while let Some(&second) = self.keyframes.get(1) {
            if self.time_at(second).is_none_or(|time| time > horizon_us) {
                break;
            }
            dropped += self.drop_before(second);
        }
        dropped
    }

    /// Drops the oldest picture groups while over a cap; the only one left
    /// over it goes too. Returns the units dropped.
    fn cap(&mut self, max_bytes: usize, max_units: usize) -> usize {
        let mut dropped = 0;
        while self.bytes > max_bytes || self.units.len() > max_units {
            match self.keyframes.get(1) {
                Some(&second) => dropped += self.drop_before(second),
                None => {
                    dropped += self.clear();
                    break;
                }
            }
        }
        dropped
    }

    fn drop_before(&mut self, position: u64) -> usize {
        let mut dropped = 0;
        while self.front < position {
            let Some(unit) = self.units.pop_front() else {
                break;
            };
            self.bytes = self.bytes.saturating_sub(unit.data.len());
            self.front += 1;
            dropped += 1;
        }
        while self.keyframes.front().is_some_and(|&k| k < self.front) {
            self.keyframes.pop_front();
        }
        dropped
    }

    fn clear(&mut self) -> usize {
        let dropped = self.units.len();
        self.front += dropped as u64;
        self.units.clear();
        self.keyframes.clear();
        self.bytes = 0;
        dropped
    }

    /// The keyframe a clip for `[from_us, to_us]` starts at (module docs).
    fn start_for(&self, from_us: i64, to_us: i64) -> Option<u64> {
        let mut before = None;
        let mut after = None;
        for &position in &self.keyframes {
            let Some(time) = self.time_at(position) else {
                continue;
            };
            if time < from_us {
                before = Some(position);
            } else if time <= to_us {
                return Some(position);
            } else if after.is_none() {
                after = Some(position);
            }
        }
        before.or(after)
    }

    /// Everything from `position` on, and how many units before it were
    /// dropped. The buffer is empty afterwards.
    fn take_from(&mut self, position: u64) -> (usize, Vec<MediaUnit>) {
        let dropped = self.drop_before(position);
        let units: Vec<MediaUnit> = self.units.drain(..).collect();
        self.front += units.len() as u64;
        self.keyframes.clear();
        self.bytes = 0;
        (dropped, units)
    }
}

#[cfg(test)]
mod tests;
