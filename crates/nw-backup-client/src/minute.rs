//! Backed-up minutes sealed on the recorder: a camera's units in, sealed
//! parts out.
//!
//! [`MinuteSealer`] writes a camera's video and sound as fragmented MP4
//! ([`crate::fmp4`]) and seals the file while it grows ([`ObjectSealer`], the
//! NWSEAL2 format the portal opens). Only ciphertext leaves it, and an object
//! whose end never arrives still opens up to its last sealed chunk.
//!
//! # Objects
//!
//! An object is one MP4 file. A new one starts at the first video keyframe
//!
//! - at or after each UTC minute boundary, by the keyframe's `time_us`;
//! - after a unit flagged DISCONTINUITY, or a picture whose times went back;
//! - when the stream's parameter sets change (encoder settings or size);
//! - after [`MinuteSealer::set_key`] gave a different customer key,
//!   [`MinuteSealer::set_sound`] a different sound format, or
//!   [`MinuteSealer::set_object_prefix`] a different object prefix.
//!
//! [`MinuteSealer::abandon`] drops the open object without another part
//! (its pieces were given up); the next keyframe starts a new one.
//!
//! The previous object is finished just before that keyframe. A key change
//! therefore waits for the next keyframe: no picture is lost, and the
//! pictures until then are sealed to the key they were recorded under.
//! Pictures that arrive while no object is open (before the first keyframe,
//! after a discontinuity) cannot be decoded and are dropped.
//!
//! An object is named
//! `<object_prefix><YYYY-MM-DD>/<HHMMSS>Z-<epoch>-o<n>.mp4`
//! ([`sealed_object_key`]): the prefix the ingest gave the track, the UTC
//! date and second of its first keyframe's `time_us`, the track's epoch (16
//! hex digits) and the object's number in the epoch (from 0). The name is
//! bound into every sealed chunk.
//!
//! # Fragments and chunks
//!
//! A fragment ends at each keyframe, and before it would last more than
//! [`FRAGMENT_NS`] (at a steady picture rate it never does). At a fragment
//! end, a chunk that has held its first byte for [`FLUSH_AFTER_US`] or more
//! is padded with a `free` box to its full size and sealed, so a slow stream
//! does not keep footage unsealed for long: at most about two fragments' worth
//! waits (the open fragment, then until the next fragment end). A fast stream
//! fills its chunks before then and is never padded.
//!
//! [`MinuteSealer::finish`] ends an object properly: the last fragment, the
//! seek index (`mfra`) and the last chunk, sealed as last.
//! [`MinuteSealer::cut_short`] ends it without them: what was pushed, padded
//! to a whole chunk, so it opens as
//! [`OpenError::CutShort`](nw_backup_protocol::seal::OpenError::CutShort) with every byte
//! a valid MP4 box. Either way a [`SealedPart::Manifest`] follows.
//!
//! # One timeline for video and sound
//!
//! Video units carry the stream's own times (PTS and DTS, nanoseconds on the
//! camera connection's clock) and when they arrived (`time_us`, the
//! recorder's wall clock). Sound units carry only when they arrived. The
//! rule that puts both on one timeline:
//!
//! 1. The object's timeline is the video's own clock, from 0 at the object's
//!    first keyframe's PTS. A picture with only a PTS or only a DTS uses it
//!    for both. An object whose first keyframe has neither runs on arrival
//!    times instead (each picture at least 1 ms after the one before).
//! 2. Where that clock sits on the wall clock is `offset = min(time_us·1000 −
//!    (pts − first pts))` over the object's pictures so far. Network and
//!    encoder delay only ever make a unit late, so the least-delayed picture
//!    gives the best estimate; it improves as pictures arrive.
//! 3. A sound frame should start at `time_us·1000 − offset` on the timeline
//!    (its target). The object's first sound frame is placed at its target
//!    (none before the first picture); the next ones back to back, counting
//!    samples, as the MP4 writer expects and decoders play gaplessly.
//! 4. Arrival times jitter, so one late or early frame moves nothing. Once a
//!    [`SOUND_WINDOW_US`] of arrivals (`target − place` taken over placed
//!    frames):
//!    - if its smallest value in the window is over one sound frame, every
//!      frame of the window was late for its place (sound was lost, or the
//!      offset improved): a gap that long is left;
//!    - else, if its smallest value since the sound started or last left a
//!      gap is under minus half a frame, the sound sits later than its
//!      least-delayed frames (the first frame had arrived late): the nearest
//!      whole number of frames is dropped.
//!
//!    So after a window the sound sits within half a frame of its
//!    least-delayed frames, about one frame of the video at most, and jitter
//!    alone does not move it.
//! 5. A frame more than [`SOUND_JUMP_NS`] after its place starts the sound
//!    again at its target at once (sound back after an outage), as does a
//!    sound unit flagged DISCONTINUITY; one more than that early is dropped.
//!
//! This assumes sound and video reach the recorder with the same least delay.
//! Each sound frame goes to the object open when it arrives. A wall-clock
//! step inside an object can misplace that object's sound; the next object
//! measures again.
//!
//! Pure: no I/O. Randomness for the keys is passed in.
use nw_backup_protocol::{
    frame::{MediaKind, MediaUnit},
    messages::Codec,
    object_key::sealed_object_key,
    seal::{
        CustomerSealKey, ObjectSealer, SealError, DEFAULT_CHUNK_BYTES, HEADER_BYTES,
        MAX_CHUNK_BYTES,
    },
};
use serde::Serialize;

use crate::fmp4::{AudioConfig, Fmp4Writer, Mp4Error, VideoConfig, VideoSample, MIN_BOX_BYTES};

/// Objects start at the first keyframe of each UTC minute.
pub const MINUTE_US: i64 = 60_000_000;
/// The longest a fragment lasts at a steady picture rate.
pub const FRAGMENT_NS: u64 = 1_000_000_000;
/// At a fragment end, a chunk open this long is padded and sealed.
pub const FLUSH_AFTER_US: i64 = 500_000;
/// How often the sound's place is checked against its arrival times.
pub const SOUND_WINDOW_US: i64 = 1_000_000;
/// Sound this far from its place starts again at once (or, early, is dropped).
pub const SOUND_JUMP_NS: i128 = 500_000_000;

const NS_PER_SECOND: i128 = 1_000_000_000;
/// On arrival times, a picture that arrived with or before the previous one
/// goes this long after it.
const ARRIVAL_STEP_NS: u64 = 1_000_000;
/// The first picture's duration until a second one arrives (25 a second).
const FIRST_INTERVAL_NS: u64 = 40_000_000;

/// Fills a buffer with random bytes for a new object's keys.
pub type RandomSource = Box<dyn FnMut(&mut [u8]) -> Result<(), SealError> + Send>;

/// Random bytes from the operating system.
pub fn os_random() -> RandomSource {
    Box::new(|buf: &mut [u8]| getrandom::getrandom(buf).map_err(|_| SealError::NoRandomness))
}

/// What a [`MinuteSealer`] makes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MinuteSettings {
    /// Put before every object's name: where the ingest keeps the camera's
    /// footage (`TrackOpened::object_prefix`).
    pub object_prefix: String,
    /// The track's epoch, in every object's name.
    pub epoch: u64,
    /// The video's codec: H.264 or H.265.
    pub codec: Codec,
    /// Plaintext bytes per sealed chunk.
    pub chunk_bytes: u32,
}

impl MinuteSettings {
    /// Settings with the default chunk size.
    pub fn new(object_prefix: impl Into<String>, epoch: u64, codec: Codec) -> Self {
        Self {
            object_prefix: object_prefix.into(),
            epoch,
            codec,
            chunk_bytes: DEFAULT_CHUNK_BYTES,
        }
    }
}

/// One piece of sealed output, in the order it must be stored.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SealedPart {
    /// A new object: its full name and its first [`HEADER_BYTES`] bytes.
    Start {
        object: u32,
        object_key: String,
        header: [u8; HEADER_BYTES],
    },
    /// Sealed chunk `index` of an object; `last` ends the object.
    Chunk {
        object: u32,
        index: u64,
        last: bool,
        bytes: Vec<u8>,
    },
    /// What an ended object holds, in the clear (no footage).
    Manifest {
        object: u32,
        manifest: ObjectManifest,
    },
}

/// What an ended object holds.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ObjectManifest {
    pub object_key: String,
    /// Its first keyframe's arrival, µs since the Unix epoch.
    pub start_us: i64,
    /// `start_us` plus how long its pictures last.
    pub end_us: i64,
    /// Pictures in it.
    pub frames: u64,
    pub codec: Codec,
    pub width: u32,
    pub height: u32,
    /// Whether it holds sound.
    pub sound: bool,
    /// Sealed chunks, the last one included when `complete`.
    pub chunks: u64,
    /// Ended with its index and last chunk; false: cut short.
    pub complete: bool,
}

/// Units a sealer could not use.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Dropped {
    /// Pictures with no object to go in, or that no MP4 can hold.
    pub pictures: u64,
    /// Sound frames with no object or sound track to go in, or out of place.
    pub sound_frames: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum MinuteError {
    #[error("{0:?} video cannot be backed up as MP4")]
    UnsupportedCodec(Codec),
    /// A sealed unit was pushed: sealed units are what a sealer makes, not
    /// camera media.
    #[error("a sealed unit is not camera media")]
    NotCameraMedia,
    /// Nothing more is sealed into the object that was open; the next
    /// keyframe tries a new one.
    #[error("sealing failed: {0}")]
    Seal(#[from] SealError),
}

/// Turns one camera's units into sealed minutes (see the module docs).
///
/// Push units in the order they arrive, then take the parts out with
/// [`take_parts`](Self::take_parts); parts made before an error are kept.
pub struct MinuteSealer {
    settings: MinuteSettings,
    key: CustomerSealKey,
    sound: Option<AudioConfig>,
    random: RandomSource,
    next_object: u32,
    open: Option<OpenObject>,
    /// The next keyframe starts a new object (key or sound changed).
    renew: bool,
    parts: Vec<SealedPart>,
    dropped: Dropped,
}

impl std::fmt::Debug for MinuteSealer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MinuteSealer")
            .field("settings", &self.settings)
            .field("key", &self.key.fingerprint())
            .field("next_object", &self.next_object)
            .field("open", &self.open.as_ref().map(|open| open.number))
            .field("renew", &self.renew)
            .field("dropped", &self.dropped)
            .finish_non_exhaustive()
    }
}

impl MinuteSealer {
    /// A sealer for one video track; `sound` is the camera's AAC sound, if it
    /// is backed up.
    pub fn new(
        settings: MinuteSettings,
        key: CustomerSealKey,
        sound: Option<AudioConfig>,
        random: RandomSource,
    ) -> Result<Self, MinuteError> {
        if !matches!(settings.codec, Codec::H264 | Codec::H265) {
            return Err(MinuteError::UnsupportedCodec(settings.codec));
        }
        let smallest = u32::try_from(MIN_BOX_BYTES).unwrap_or(u32::MAX);
        if !(smallest..=MAX_CHUNK_BYTES).contains(&settings.chunk_bytes) {
            return Err(SealError::ChunkSize.into());
        }
        Ok(Self {
            settings,
            key,
            sound,
            random,
            next_object: 0,
            open: None,
            renew: false,
            parts: Vec::new(),
            dropped: Dropped::default(),
        })
    }

    /// The customer key to seal to. A different key starts a new object at
    /// the next keyframe; the same key from a renewed ticket changes nothing.
    pub fn set_key(&mut self, key: CustomerSealKey) {
        if key.public() != self.key.public() {
            self.renew |= self.open.is_some();
        }
        self.key = key;
    }

    /// The customer key new objects are sealed to.
    pub fn key(&self) -> &CustomerSealKey {
        &self.key
    }

    /// Where new objects are named (`TrackOpened::object_prefix`). A
    /// different prefix starts a new object at the next keyframe; the open
    /// one keeps the name it was sealed under. Object numbers go on.
    pub fn set_object_prefix(&mut self, object_prefix: &str) {
        if object_prefix != self.settings.object_prefix {
            self.renew |= self.open.is_some();
            object_prefix.clone_into(&mut self.settings.object_prefix);
        }
    }

    /// Drops the open object without another part: nothing more of it is
    /// sealed, not even a manifest (its pieces were given up, so nothing
    /// sent after them could be stored). Parts of it not taken yet are
    /// dropped too. The next keyframe starts a new object, numbered after it.
    pub fn abandon(&mut self) -> Option<u32> {
        let open = self.open.take()?;
        let number = open.number;
        self.renew = false;
        self.parts.retain(|part| {
            let object = match part {
                SealedPart::Start { object, .. }
                | SealedPart::Chunk { object, .. }
                | SealedPart::Manifest { object, .. } => *object,
            };
            object != number
        });
        Some(number)
    }

    /// The sound's format (or no sound). A change starts a new object at the
    /// next keyframe; sound in the new format is dropped until then.
    pub fn set_sound(&mut self, sound: Option<AudioConfig>) {
        if sound != self.sound {
            self.renew |= self.open.is_some();
        }
        self.sound = sound;
    }

    /// One unit of the track (video) or of the camera's sound (raw AAC).
    pub fn push(&mut self, unit: &MediaUnit) -> Result<(), MinuteError> {
        match unit.media {
            MediaKind::Video => self.push_picture(unit),
            MediaKind::Audio => {
                self.push_sound(unit);
                Ok(())
            }
            MediaKind::Sealed => Err(MinuteError::NotCameraMedia),
        }
    }

    /// Ends the open object properly: the last chunk, sealed as last.
    pub fn finish(&mut self) -> Result<(), MinuteError> {
        self.close(true)
    }

    /// Ends the open object without its index and last chunk: it opens as
    /// cut short, holding what was pushed but the newest picture.
    pub fn cut_short(&mut self) -> Result<(), MinuteError> {
        self.close(false)
    }

    /// The parts made since the last call.
    pub fn take_parts(&mut self) -> Vec<SealedPart> {
        std::mem::take(&mut self.parts)
    }

    pub fn dropped(&self) -> Dropped {
        self.dropped
    }

    /// The open object's number.
    pub fn open_object(&self) -> Option<u32> {
        self.open.as_ref().map(|open| open.number)
    }

    fn push_picture(&mut self, unit: &MediaUnit) -> Result<(), MinuteError> {
        let keyframe = unit.keyframe();
        let ends = self.open.as_ref().is_some_and(|open| {
            unit.discontinuity()
                || (keyframe && (self.renew || minute_of(unit.time_us) != open.minute))
        });
        if ends {
            self.close(true)?;
        }
        let Some(open) = self.open.as_mut() else {
            return self.start(unit);
        };
        let mut outcome = open.add_picture(unit);
        if matches!(outcome, Err(Refusal::Full)) {
            let ended = open.end_fragment(unit.time_us, &mut self.parts);
            self.check(ended)?;
            if let Some(open) = self.open.as_mut() {
                outcome = open.add_picture(unit);
            }
        }
        match outcome {
            Ok(false) => Ok(()),
            Ok(true) => {
                let ended = self.open.as_mut().map_or(Ok(()), |open| {
                    open.end_fragment(unit.time_us, &mut self.parts)
                });
                self.check(ended)
            }
            Err(Refusal::NewObject) => {
                self.close(true)?;
                self.start(unit)
            }
            Err(Refusal::Drop | Refusal::Full) => {
                self.dropped.pictures += 1;
                Ok(())
            }
        }
    }

    fn push_sound(&mut self, unit: &MediaUnit) {
        let placed = match self.open.as_mut() {
            Some(open) if open.sound.is_some() && open.sound == self.sound => open.add_sound(unit),
            _ => false,
        };
        if !placed {
            self.dropped.sound_frames += 1;
        }
    }

    /// A new object at `unit`, if it is a usable keyframe.
    fn start(&mut self, unit: &MediaUnit) -> Result<(), MinuteError> {
        let Some(mut begun) = unit
            .keyframe()
            .then(|| Begun::new(self.settings.codec, self.sound.clone(), unit))
            .flatten()
        else {
            self.dropped.pictures += 1;
            return Ok(());
        };
        let number = self.next_object;
        let object_key = sealed_object_key(
            &self.settings.object_prefix,
            unit.time_us,
            self.settings.epoch,
            number,
        );
        let sealer = ObjectSealer::new(
            &self.key,
            &object_key,
            self.settings.chunk_bytes,
            &mut *self.random,
        )?;
        self.next_object = number.saturating_add(1);
        self.renew = false;
        self.parts.push(SealedPart::Start {
            object: number,
            object_key,
            header: *sealer.header(),
        });
        let head = std::mem::take(&mut begun.head);
        let mut open = OpenObject::new(number, sealer, begun, unit);
        let sealed = open.sealing.seal(&head, unit.time_us, &mut self.parts);
        self.open = Some(open);
        self.check(sealed)
    }

    fn close(&mut self, complete: bool) -> Result<(), MinuteError> {
        match self.open.take() {
            Some(open) => open
                .close(complete, &mut self.parts)
                .map_err(MinuteError::from),
            None => Ok(()),
        }
    }

    /// After a sealing error the open object is given up, cut short.
    fn check(&mut self, result: Result<(), SealError>) -> Result<(), MinuteError> {
        let Err(error) = result else {
            return Ok(());
        };
        if let Some(open) = self.open.take() {
            let manifest = open.manifest(false);
            self.parts.push(SealedPart::Manifest {
                object: open.number,
                manifest,
            });
        }
        Err(error.into())
    }
}

/// The UTC minute a wall-clock time is in.
fn minute_of(time_us: i64) -> i64 {
    time_us.div_euclid(MINUTE_US)
}

/// Where a picture's times come from in one object.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Clock {
    Stream,
    Arrival,
}

/// A picture's (PTS, DTS) on an object's clock.
fn picture_times(unit: &MediaUnit, clock: Clock) -> Option<(u64, u64)> {
    match clock {
        Clock::Stream => match (unit.pts_ns, unit.dts_ns) {
            (Some(pts), Some(dts)) => Some((pts, dts)),
            (Some(time), None) | (None, Some(time)) => Some((time, time)),
            (None, None) => None,
        },
        Clock::Arrival => {
            let ns = u64::try_from(unit.time_us).ok()?.checked_mul(1000)?;
            Some((ns, ns))
        }
    }
}

/// Why a picture did not go into the open object.
enum Refusal {
    /// It belongs in a new object (new parameter sets, times went back).
    NewObject,
    /// The fragment is full: write it, then try again.
    Full,
    /// No MP4 sample can be made of it.
    Drop,
}

/// An object's writer with its first keyframe in it, before any sealing.
struct Begun {
    writer: Fmp4Writer,
    head: Vec<u8>,
    clock: Clock,
    pts: u64,
    dts: u64,
    sound: Option<AudioConfig>,
}

impl Begun {
    fn new(codec: Codec, sound: Option<AudioConfig>, unit: &MediaUnit) -> Option<Self> {
        let clock = if unit.pts_ns.is_some() || unit.dts_ns.is_some() {
            Clock::Stream
        } else {
            Clock::Arrival
        };
        let (pts, dts) = picture_times(unit, clock)?;
        let config = VideoConfig::from_access_unit(codec, &unit.data).ok()?;
        let first = VideoSample {
            access_unit: &unit.data,
            dts_ns: dts,
            pts_ns: pts,
            keyframe: true,
        };
        let (writer, head) = Fmp4Writer::new(config, sound.clone(), &first).ok()?;
        Some(Self {
            writer,
            head,
            clock,
            pts,
            dts,
            sound,
        })
    }
}

/// An object's sealer and its open chunk.
#[derive(Debug)]
struct Sealing {
    number: u32,
    sealer: ObjectSealer,
    chunks: u64,
    /// When the open chunk got its first byte (`time_us`).
    chunk_since_us: Option<i64>,
}

impl Sealing {
    fn seal(
        &mut self,
        bytes: &[u8],
        now_us: i64,
        parts: &mut Vec<SealedPart>,
    ) -> Result<(), SealError> {
        if bytes.is_empty() {
            return Ok(());
        }
        let chunks = self.sealer.push(bytes)?;
        if !chunks.is_empty() {
            self.chunk_since_us = None;
        }
        for chunk in chunks {
            self.chunks += 1;
            parts.push(SealedPart::Chunk {
                object: self.number,
                index: chunk.index,
                last: chunk.last,
                bytes: chunk.bytes,
            });
        }
        if self.sealer.pending_len() > 0 && self.chunk_since_us.is_none() {
            self.chunk_since_us = Some(now_us);
        }
        Ok(())
    }
}

#[derive(Debug)]
struct OpenObject {
    number: u32,
    writer: Fmp4Writer,
    sealing: Sealing,
    sound: Option<AudioConfig>,
    clock: Clock,
    start_us: i64,
    minute: i64,
    first_pts: u64,
    /// The timeline's 0 on the wall clock, ns (rule 2 of the module docs).
    offset_ns: i128,
    last_dts: u64,
    last_interval: u64,
    fragment_first_dts: u64,
    /// The newest picture's PTS from `first_pts` (the writer holds it back
    /// until the next one).
    held_pts: i128,
    /// Where the pictures before the newest end, from `first_pts`.
    written_end: i128,
    pictures: u64,
    sound_frames: u64,
    sound_clock: Option<SoundClock>,
}

impl OpenObject {
    fn new(number: u32, sealer: ObjectSealer, begun: Begun, unit: &MediaUnit) -> Self {
        Self {
            number,
            writer: begun.writer,
            sealing: Sealing {
                number,
                sealer,
                chunks: 0,
                chunk_since_us: None,
            },
            sound: begun.sound,
            clock: begun.clock,
            start_us: unit.time_us,
            minute: minute_of(unit.time_us),
            first_pts: begun.pts,
            offset_ns: i128::from(unit.time_us) * 1000,
            last_dts: begun.dts,
            last_interval: FIRST_INTERVAL_NS,
            fragment_first_dts: begun.dts,
            held_pts: 0,
            written_end: 0,
            pictures: 1,
            sound_frames: 0,
            sound_clock: None,
        }
    }

    /// Adds a picture; true when a fragment should end after it.
    fn add_picture(&mut self, unit: &MediaUnit) -> Result<bool, Refusal> {
        let (mut pts, mut dts) = picture_times(unit, self.clock).ok_or(Refusal::NewObject)?;
        if self.clock == Clock::Arrival && dts <= self.last_dts {
            dts = self.last_dts.saturating_add(ARRIVAL_STEP_NS);
            pts = dts;
        }
        let keyframe = unit.keyframe();
        let pushed = self.writer.push_video(&VideoSample {
            access_unit: &unit.data,
            dts_ns: dts,
            pts_ns: pts,
            keyframe,
        });
        match pushed {
            Ok(()) => {}
            Err(
                Mp4Error::ParameterSetsChanged | Mp4Error::TimeWentBack | Mp4Error::TimeOutOfRange,
            ) => return Err(Refusal::NewObject),
            Err(Mp4Error::FragmentFull) => return Err(Refusal::Full),
            Err(_) => return Err(Refusal::Drop),
        }
        // The writer took it, so `dts` went forward.
        let interval = dts.saturating_sub(self.last_dts);
        let pts_from_start = i128::from(pts) - i128::from(self.first_pts);
        self.written_end = self.written_end.max(self.held_pts + i128::from(interval));
        self.held_pts = pts_from_start;
        self.last_dts = dts;
        self.last_interval = interval;
        self.pictures += 1;
        let arrived = i128::from(unit.time_us) * 1000;
        self.offset_ns = self.offset_ns.min(arrived - pts_from_start);
        let span = dts.saturating_sub(self.fragment_first_dts);
        Ok(keyframe || span.saturating_add(interval) > FRAGMENT_NS)
    }

    /// Writes the fragment before the newest picture, sealing what fills a
    /// chunk, and pads and seals a chunk open too long.
    fn end_fragment(&mut self, now_us: i64, parts: &mut Vec<SealedPart>) -> Result<(), SealError> {
        let fragment = self.writer.fragment();
        self.sealing.seal(&fragment, now_us, parts)?;
        let stale = self
            .sealing
            .chunk_since_us
            .is_some_and(|since| now_us.saturating_sub(since) >= FLUSH_AFTER_US);
        if stale {
            let chunk_bytes = u64::from(self.sealing.sealer.chunk_bytes());
            let padding = self.writer.pad_to_multiple(chunk_bytes);
            self.sealing.seal(&padding, now_us, parts)?;
        }
        self.fragment_first_dts = self.last_dts;
        Ok(())
    }

    /// Places a sound frame (rules 3 to 5 of the module docs); false when it
    /// was dropped.
    fn add_sound(&mut self, unit: &MediaUnit) -> bool {
        let Some(config) = &self.sound else {
            return false;
        };
        let target = i128::from(unit.time_us) * 1000 - self.offset_ns;
        let place = if let Some(clock) = self.sound_clock.as_mut() {
            if unit.discontinuity() {
                clock.restart(target, unit.time_us);
                Some(clock.take_place())
            } else {
                clock.place(target, unit.time_us)
            }
        } else if target >= 0 {
            let mut clock = SoundClock::new(config, target, unit.time_us);
            let place = clock.take_place();
            self.sound_clock = Some(clock);
            Some(place)
        } else {
            None
        };
        let time = place
            .filter(|place| *place >= 0)
            .and_then(|place| u64::try_from(i128::from(self.first_pts) + place).ok());
        let Some(time) = time else {
            return false;
        };
        let pushed = self.writer.push_audio(&unit.data, time).is_ok();
        if pushed {
            self.sound_frames += 1;
        }
        pushed
    }

    fn manifest(&self, complete: bool) -> ObjectManifest {
        let config = self.writer.video_config();
        let (frames, end) = if complete {
            let held_end = self.held_pts + i128::from(self.last_interval);
            (self.pictures, self.written_end.max(held_end))
        } else {
            (self.pictures.saturating_sub(1), self.written_end)
        };
        let end_us = i64::try_from(end / 1000).unwrap_or(0).max(0);
        ObjectManifest {
            object_key: self.sealing.sealer.object_key().to_owned(),
            start_us: self.start_us,
            end_us: self.start_us.saturating_add(end_us),
            frames,
            codec: config.codec(),
            width: config.width(),
            height: config.height(),
            sound: self.sound_frames > 0,
            chunks: self.sealing.chunks,
            complete,
        }
    }

    /// Ends the object: properly, or cut short.
    fn close(self, complete: bool, parts: &mut Vec<SealedPart>) -> Result<(), SealError> {
        let mut manifest = self.manifest(complete);
        let OpenObject {
            number,
            mut writer,
            mut sealing,
            ..
        } = self;
        let result = if complete {
            let tail = writer.finish();
            sealing.seal(&tail, 0, parts).and_then(|()| {
                let last = sealing.sealer.finish()?;
                sealing.chunks += 1;
                parts.push(SealedPart::Chunk {
                    object: number,
                    index: last.index,
                    last: last.last,
                    bytes: last.bytes,
                });
                Ok(())
            })
        } else {
            let fragment = writer.fragment();
            let chunk_bytes = u64::from(sealing.sealer.chunk_bytes());
            sealing.seal(&fragment, 0, parts).and_then(|()| {
                let padding = writer.pad_to_multiple(chunk_bytes);
                sealing.seal(&padding, 0, parts)
            })
        };
        manifest.chunks = sealing.chunks;
        manifest.complete = complete && result.is_ok();
        parts.push(SealedPart::Manifest {
            object: number,
            manifest,
        });
        result
    }
}

/// Where an object's sound frames go (rules 3 to 5 of the module docs).
#[derive(Debug, Clone)]
struct SoundClock {
    rate: u32,
    frame_samples: u32,
    /// The timeline's ns where sample 0 is.
    anchor_ns: i128,
    /// Samples from the anchor to where the next frame goes.
    next_sample: u64,
    window_start_us: i64,
    /// The smallest `target − place` of the window's placed frames.
    window_least_ns: Option<i128>,
    /// The smallest `target − place` since the sound started or last left a
    /// gap, as if every frame were where frames go now.
    least_ns: Option<i128>,
    /// Frames still to drop.
    drops: u64,
}

impl SoundClock {
    fn new(config: &AudioConfig, target_ns: i128, arrived_us: i64) -> Self {
        Self {
            rate: config.sample_rate(),
            frame_samples: config.frame_samples(),
            anchor_ns: target_ns,
            next_sample: 0,
            window_start_us: arrived_us,
            window_least_ns: None,
            least_ns: None,
            drops: 0,
        }
    }

    fn restart(&mut self, target_ns: i128, arrived_us: i64) {
        self.anchor_ns = target_ns;
        self.next_sample = 0;
        self.window_start_us = arrived_us;
        self.window_least_ns = None;
        self.least_ns = None;
        self.drops = 0;
    }

    /// `samples` as nanoseconds.
    fn samples_ns(&self, samples: u64) -> i128 {
        i128::from(samples) * NS_PER_SECOND / i128::from(self.rate.max(1))
    }

    fn next_place(&self) -> i128 {
        self.anchor_ns + self.samples_ns(self.next_sample)
    }

    fn frame_ns(&self) -> i128 {
        self.samples_ns(u64::from(self.frame_samples))
    }

    /// The next place, taken by a frame.
    fn take_place(&mut self) -> i128 {
        let place = self.next_place();
        self.next_sample = self
            .next_sample
            .saturating_add(u64::from(self.frame_samples));
        place
    }

    /// Where a frame due at `target_ns` goes, or `None` to drop it.
    fn place(&mut self, target_ns: i128, arrived_us: i64) -> Option<i128> {
        let frame = self.frame_ns().max(1);
        if arrived_us.saturating_sub(self.window_start_us) >= SOUND_WINDOW_US {
            if let Some(late) = self.window_least_ns.take().filter(|late| *late > frame) {
                // The whole window came late: leave a gap.
                let samples = (late * i128::from(self.rate) + NS_PER_SECOND / 2) / NS_PER_SECOND;
                let samples = u64::try_from(samples).unwrap_or(0);
                self.next_sample = self.next_sample.saturating_add(samples);
                self.least_ns = Some(late - self.samples_ns(samples));
                self.drops = 0;
            } else if let Some(early) = self.least_ns.filter(|early| *early < -frame / 2) {
                // Placed late since the start: drop the nearest whole
                // number of frames.
                let drops = (frame / 2 - early) / frame;
                self.drops = u64::try_from(drops).unwrap_or(0);
                self.least_ns = Some(early + drops * frame);
            }
            self.window_start_us = arrived_us;
        }
        let drift = target_ns - self.next_place();
        if drift > SOUND_JUMP_NS {
            self.restart(target_ns, arrived_us);
            return Some(self.take_place());
        }
        if drift < -SOUND_JUMP_NS {
            return None;
        }
        if self.drops > 0 {
            self.drops -= 1;
            return None;
        }
        self.window_least_ns = Some(self.window_least_ns.map_or(drift, |least| least.min(drift)));
        self.least_ns = Some(self.least_ns.map_or(drift, |least| least.min(drift)));
        Some(self.take_place())
    }
}

#[cfg(test)]
mod tests;
