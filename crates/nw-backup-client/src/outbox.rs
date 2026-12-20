//! One track's units from numbering until the ingest confirms them.
//!
//! Units wait in memory up to a budget; beyond it the oldest move to the
//! outage folder (append-only spill files, deleted once every unit in them is
//! confirmed or given up). Beyond the folder's budget, and once older than
//! the camera's backup window, the oldest are given up and reported as a gap.
//!
//! Sending: after a (re)connection, live sending starts at the next keyframe
//! pushed, so a picture group never splits between live and backlog; every
//! unconfirmed unit before it is the backlog, sent oldest first at a lower
//! priority. A live sender that falls too far behind jumps to the newest
//! keyframe and leaves what it skipped to the backlog.
//!
//! # Sealed tracks
//!
//! A sealed track's units are the pieces of sealed objects
//! ([`SealedPiece`]): an object's start, its chunks, then its manifest,
//! numbered one after another (the ingest finds an object's units by their
//! numbers). Every sealed unit counts as a keyframe here: the ingest puts
//! pieces together whatever order they arrive in. What is given up is given
//! up a whole object at a time (all of its units still held), and pieces of
//! an object given up are not kept afterwards. The outbox remembers which
//! objects have pieces an ingest confirmed, and which key and name each held
//! start was sealed under, for the rules a sealed track applies when it opens
//! ([`Outbox::undeliverable`]).
use nw_backup_protocol::{
    frame::{self, MediaKind, MediaUnit, SealedPiece},
    messages::GapReason,
    ranges::{SeqRange, SeqRanges},
};
use std::{
    collections::{BTreeMap, HashMap},
    fs::{self, File, OpenOptions},
    io::{self, Read, Seek, SeekFrom, Write},
    path::PathBuf,
};

/// Bytes 16..48 of a sealed object's header: the customer key it is sealed to.
const HEADER_KEY: std::ops::Range<usize> = 16..48;
/// Gaps waiting for their track to open again: the oldest go beyond this.
const MAX_GIVEN_UP: usize = 4096;

/// A spill file is closed for appending at this size.
const SPILL_FILE_BYTES: u64 = 64 * 1024 * 1024;
/// A live sender this far behind the newest unit jumps ahead.
pub const LIVE_LAG_US: i64 = 5_000_000;

#[derive(Debug, Clone)]
pub struct Budget {
    /// Units kept in memory before the oldest move to disk.
    pub memory_bytes: usize,
    /// The outage folder's share for this track; 0: no folder.
    pub disk_bytes: u64,
    /// Where this track's spill files go.
    pub dir: Option<PathBuf>,
}

/// Time left out on purpose, naming no units (a camera backed up as event
/// clips sends nothing between its clips): reported as a `Gap` without unit
/// numbers, so the ingest gives up nothing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LeftOut {
    pub from_time_us: i64,
    pub to_time_us: i64,
    pub reason: GapReason,
}

/// Units given up, merged into one report per reason and run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GivenUp {
    pub seqs: SeqRange,
    pub from_time_us: i64,
    pub to_time_us: i64,
    pub reason: GapReason,
}

#[derive(Debug)]
struct Entry {
    /// `data` is empty while the unit is on disk.
    unit: MediaUnit,
    spilled: Option<(u32, u64, u32)>,
    bytes: usize,
    sent: bool,
    /// When the keyframe that started this unit's picture group arrived.
    gop_us: i64,
    /// The sealed object this unit is a piece of (sealed tracks).
    object: Option<u32>,
}

/// One sealed object with pieces in an outbox, or still being sealed.
#[derive(Debug, Clone, PartialEq, Eq)]
struct ObjectState {
    /// The unit number of its start piece.
    first: u64,
    /// The newest unit number kept for it.
    last: u64,
    /// The customer key and the name its start piece names, when that piece
    /// was seen (not after a restart that found it confirmed).
    key: Option<[u8; 32]>,
    name: Option<String>,
    /// Its manifest was kept: no more pieces come.
    ended: bool,
    /// A unit of it an ingest confirmed (the first such one seen).
    confirmed: Option<u64>,
    /// Given up: later pieces are not kept.
    given_up: bool,
}

/// Why an object cannot go to the ingest a sealed track just opened on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Undeliverable {
    /// An earlier ingest confirmed some of it, and this one does not hold its
    /// start: it is somewhere else (a move), and the rest could not be put
    /// together with it here.
    HeldElsewhere,
    /// Its start is sealed to another customer key than the one the track
    /// opened with (the key was replaced meanwhile): the ingest refuses it.
    OtherKey,
    /// Its name is not under the track's object prefix: the ingest refuses it.
    OtherPrefix,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Counts {
    pub units: usize,
    pub memory_bytes: usize,
    pub disk_bytes: u64,
    /// Arrival time of the oldest unconfirmed unit.
    pub oldest_us: Option<i64>,
}

pub struct Outbox {
    pub epoch: u64,
    media: MediaKind,
    budget: Budget,
    next_seq: u64,
    entries: BTreeMap<u64, Entry>,
    memory: usize,
    disk: u64,
    /// Open spill files: number → (file, live units in it, size).
    files: HashMap<u32, (File, usize, u64)>,
    writing: Option<u32>,
    next_file: u32,
    given_up: Vec<GivenUp>,
    /// Time left out on purpose, not yet reported (no units).
    left_out: Vec<LeftOut>,
    /// While connected: the first live unit (a keyframe), once pushed.
    live_from: Option<u64>,
    connected: bool,
    gop_us: i64,
    /// Keep the spill files when dropped (a clean stop: sent after the restart).
    keep_files: bool,
    /// Sealed tracks: the objects with pieces here, or still open.
    objects: BTreeMap<u32, ObjectState>,
    /// Units found in the outage folder that are not of this track's kind
    /// (left out: a sealed track never sends anything but sealed pieces).
    foreign_units: usize,
}

/// A spill file's name.
fn spill_name(epoch: u64, number: u32) -> String {
    format!("{epoch:016x}-{number}.spill")
}

impl Outbox {
    pub fn new(media: MediaKind, epoch: u64, budget: Budget) -> Self {
        Self {
            epoch,
            media,
            budget,
            next_seq: 1,
            entries: BTreeMap::new(),
            memory: 0,
            disk: 0,
            files: HashMap::new(),
            writing: None,
            next_file: 0,
            given_up: Vec::new(),
            left_out: Vec::new(),
            live_from: None,
            connected: false,
            gop_us: i64::MIN,
            keep_files: false,
            objects: BTreeMap::new(),
            foreign_units: 0,
        }
    }

    /// Whether every unit of this track starts a run on its own: sound
    /// frames, and sealed pieces (the ingest orders those itself).
    fn every_unit_starts(&self) -> bool {
        matches!(self.media, MediaKind::Audio | MediaKind::Sealed)
    }

    /// A track a previous run left in the outage folder: every unit in its
    /// spill files, with its number, as backlog. A cut-off last frame (a
    /// crash while writing) is ignored. A sealed track keeps only sealed
    /// pieces ([`foreign_units`](Self::foreign_units) counts the rest).
    pub fn recover(media: MediaKind, epoch: u64, budget: Budget) -> io::Result<Self> {
        let mut outbox = Self::new(media, epoch, budget);
        let dir = outbox
            .budget
            .dir
            .clone()
            .ok_or_else(|| io::Error::other("no outage folder"))?;
        let mut numbers: Vec<u32> = fs::read_dir(&dir)?
            .filter_map(|entry| entry.ok()?.file_name().into_string().ok())
            .filter_map(|name| {
                let rest = name.strip_prefix(&format!("{epoch:016x}-"))?;
                rest.strip_suffix(".spill")?.parse().ok()
            })
            .collect();
        numbers.sort_unstable();
        // After a clean stop, only what was still unconfirmed (the files are
        // append-only); after a crash, everything (the ingest skips what it has).
        let kept: Option<SeqRanges> = fs::read(dir.join(kept_name(epoch)))
            .ok()
            .and_then(|bytes| serde_json::from_slice::<Vec<SeqRange>>(&bytes).ok())
            .map(|ranges| SeqRanges::from_wire(&ranges));
        for number in numbers {
            let path = dir.join(spill_name(epoch, number));
            let bytes = fs::read(&path)?;
            let file = OpenOptions::new().read(true).write(true).open(&path)?;
            let mut count = 0;
            let mut input = bytes.as_slice();
            loop {
                let offset = (bytes.len() - input.len()) as u64;
                let Ok(frame::Frame::Media(mut unit)) = frame::read_frame(&mut input) else {
                    break;
                };
                let len = (bytes.len() - input.len()) as u64 - offset;
                outbox.next_seq = outbox.next_seq.max(unit.seq + 1);
                if (media == MediaKind::Sealed) != (unit.media == MediaKind::Sealed) {
                    outbox.foreign_units += 1;
                    continue;
                }
                if unit.keyframe() || outbox.every_unit_starts() {
                    outbox.gop_us = unit.time_us;
                }
                let confirmed = kept.as_ref().is_some_and(|kept| !kept.contains(unit.seq));
                let object = if media == MediaKind::Sealed {
                    match SealedPiece::from_unit(&unit) {
                        Ok(piece) => Some(outbox.note_recovered(&piece, unit.seq, confirmed)),
                        Err(_) => {
                            outbox.foreign_units += 1;
                            continue;
                        }
                    }
                } else {
                    None
                };
                let size = unit.data.len();
                unit.data = Vec::new();
                if confirmed {
                    continue;
                }
                let gop_us = if outbox.gop_us == i64::MIN {
                    unit.time_us
                } else {
                    outbox.gop_us
                };
                outbox.entries.insert(
                    unit.seq,
                    Entry {
                        unit,
                        spilled: Some((number, offset, len as u32)),
                        bytes: size,
                        sent: false,
                        gop_us,
                        object,
                    },
                );
                outbox.disk += size as u64;
                count += 1;
            }
            outbox
                .files
                .insert(number, (file, count, bytes.len() as u64));
            outbox.next_file = outbox.next_file.max(number + 1);
        }
        // Objects with nothing left to send are done.
        let held: std::collections::HashSet<u32> =
            outbox.entries.values().filter_map(|e| e.object).collect();
        outbox.objects.retain(|object, _| held.contains(object));
        Ok(outbox)
    }

    /// Units found in the outage folder that were left out (not sealed
    /// pieces on a sealed track, or sealed pieces on another track).
    pub fn foreign_units(&self) -> usize {
        self.foreign_units
    }

    /// Records a recovered piece of a sealed object; returns its object.
    fn note_recovered(&mut self, piece: &SealedPiece, seq: u64, confirmed: bool) -> u32 {
        let number = piece.object();
        // Where the object's start is, from the piece's place in it (start,
        // then chunk i one after the other, then the manifest).
        let first = match piece {
            SealedPiece::Start { .. } => seq,
            SealedPiece::Chunk { index, .. } => seq.saturating_sub(1 + u64::from(*index)),
            SealedPiece::Manifest { manifest, .. } => seq.saturating_sub(1 + manifest.chunks),
        };
        let state = self.objects.entry(number).or_insert(ObjectState {
            first,
            last: seq,
            key: None,
            name: None,
            ended: false,
            // Its start was not found: confirmed (or nobody has it).
            confirmed: (!matches!(piece, SealedPiece::Start { .. })).then_some(first),
            given_up: false,
        });
        state.last = state.last.max(seq);
        if confirmed && state.confirmed.is_none() {
            state.confirmed = Some(seq);
        }
        match piece {
            SealedPiece::Start {
                object_key, header, ..
            } => {
                state.first = seq;
                state.key = header.get(HEADER_KEY).and_then(|k| k.try_into().ok());
                state.name = Some(object_key.clone());
            }
            SealedPiece::Manifest { .. } => state.ended = true,
            SealedPiece::Chunk { .. } => {}
        }
        number
    }

    /// A clean stop: move what is in memory to the outage folder and keep
    /// the files, so the next run sends them. Without a folder, nothing.
    pub fn persist(&mut self) {
        if self.budget.dir.is_none() || self.budget.disk_bytes == 0 {
            return;
        }
        let in_memory: Vec<u64> = self
            .entries
            .iter()
            .filter(|(_, e)| e.spilled.is_none())
            .map(|(&s, _)| s)
            .collect();
        for seq in in_memory {
            let Some(entry) = self.entries.get(&seq) else {
                continue;
            };
            if self.disk + entry.bytes as u64 > self.budget.disk_bytes {
                break;
            }
            if let Err(error) = self.spill(seq) {
                tracing::warn!(%error, "unconfirmed units could not be kept for the next start");
                break;
            }
        }
        self.keep_files = !self.entries.is_empty();
        if self.keep_files {
            let mut kept = SeqRanges::new();
            for &seq in self.entries.keys() {
                kept.insert(seq);
            }
            if let Some(dir) = &self.budget.dir {
                let wire: Vec<SeqRange> = kept.iter().map(|(a, b)| SeqRange(a, b)).collect();
                let written = serde_json::to_vec(&wire)
                    .map_err(io::Error::other)
                    .and_then(|json| fs::write(dir.join(kept_name(self.epoch)), json));
                if let Err(error) = written {
                    tracing::warn!(%error, "the outage folder's index could not be written");
                }
            }
        }
    }

    /// Number and keep a unit; returns its number.
    ///
    /// On a sealed track the unit must be a sealed piece; it is not kept
    /// (and 0 is returned, no unit is numbered 0) when it is not one, or
    /// does not follow its object: a start for an object seen before, or a
    /// chunk or manifest of an object not started here, ended or given up.
    pub fn push(&mut self, unit: MediaUnit) -> u64 {
        if self.media != MediaKind::Sealed {
            return self.keep(unit, None);
        }
        let Ok(piece) = SealedPiece::from_unit(&unit) else {
            return 0;
        };
        let number = piece.object();
        let seq = self.next_seq;
        match (&piece, self.objects.get_mut(&number)) {
            (
                SealedPiece::Start {
                    object_key, header, ..
                },
                None,
            ) => {
                self.objects.insert(
                    number,
                    ObjectState {
                        first: seq,
                        last: seq,
                        key: header.get(HEADER_KEY).and_then(|k| k.try_into().ok()),
                        name: Some(object_key.clone()),
                        ended: false,
                        confirmed: None,
                        given_up: false,
                    },
                );
            }
            (SealedPiece::Chunk { .. } | SealedPiece::Manifest { .. }, Some(state))
                if !state.ended && !state.given_up =>
            {
                state.last = seq;
                state.ended = matches!(piece, SealedPiece::Manifest { .. });
            }
            _ => return 0,
        }
        let seq = self.keep(unit, Some(number));
        // Over the budget, the object may have been given up at once.
        if !self.entries.contains_key(&seq) {
            return 0;
        }
        seq
    }

    fn keep(&mut self, mut unit: MediaUnit, object: Option<u32>) -> u64 {
        let seq = self.next_seq;
        self.next_seq += 1;
        unit.seq = seq;
        unit.media = self.media;
        let keyframe = unit.keyframe() || self.every_unit_starts();
        if keyframe {
            self.gop_us = unit.time_us;
        }
        if self.connected && self.live_from.is_none() && keyframe {
            self.live_from = Some(seq);
        }
        let bytes = unit.data.len();
        self.memory += bytes;
        self.entries.insert(
            seq,
            Entry {
                gop_us: if self.gop_us == i64::MIN {
                    unit.time_us
                } else {
                    self.gop_us
                },
                unit,
                spilled: None,
                bytes,
                sent: false,
                object,
            },
        );
        self.enforce_budget();
        seq
    }

    /// The ingest holds `durable`: forget those units.
    pub fn confirmed(&mut self, durable: &SeqRanges) {
        let done: Vec<u64> = durable
            .iter()
            .flat_map(|(start, end)| {
                self.entries
                    .range(start..=end)
                    .map(|(&seq, _)| seq)
                    .collect::<Vec<_>>()
            })
            .collect();
        for seq in done {
            if let Some(object) = self.entries.get(&seq).and_then(|e| e.object) {
                if let Some(state) = self.objects.get_mut(&object) {
                    state.confirmed.get_or_insert(seq);
                }
            }
            self.forget(seq);
        }
        self.drop_done_objects();
    }

    /// Forget objects that are over (ended or given up) and have no units
    /// left here.
    fn drop_done_objects(&mut self) {
        if self.objects.is_empty() {
            return;
        }
        let held: std::collections::HashSet<u32> =
            self.entries.values().filter_map(|e| e.object).collect();
        self.objects
            .retain(|object, state| !(state.ended || state.given_up) || held.contains(object));
    }

    /// Sealed tracks: the objects that cannot go to the ingest the track
    /// just opened on, with why. `durable` is what that ingest holds of the
    /// track; `key` the customer key it opened the track with; `prefix` the
    /// object prefix it gave. An object is held elsewhere when an ingest
    /// confirmed a unit of it that this one does not hold (a move: its
    /// pieces could no longer be put together); one whose start is still
    /// here must be sealed to `key` and named under `prefix`, or the ingest
    /// refuses it (and the track with it) every time it is sent.
    pub fn undeliverable(
        &self,
        durable: &SeqRanges,
        key: &[u8; 32],
        prefix: &str,
    ) -> Vec<(u32, Undeliverable)> {
        let mut out = Vec::new();
        for (&number, state) in &self.objects {
            if state.given_up {
                continue;
            }
            let start_here = self.entries.contains_key(&state.first);
            let elsewhere = state.confirmed.is_some_and(|seq| !durable.contains(seq));
            let why = if elsewhere {
                Some(Undeliverable::HeldElsewhere)
            } else if !start_here {
                None
            } else if state.key.as_ref() != Some(key) {
                Some(Undeliverable::OtherKey)
            } else if !state.name.as_deref().is_some_and(|n| n.starts_with(prefix)) {
                Some(Undeliverable::OtherPrefix)
            } else {
                None
            };
            if let Some(why) = why {
                out.push((number, why));
            }
        }
        out
    }

    /// Sealed tracks: give up object `number`, every unit of it still here,
    /// as one gap; pieces of it pushed later are not kept.
    pub fn give_up_object(&mut self, number: u32, reason: GapReason) {
        let seqs: Vec<u64> = self
            .entries
            .iter()
            .filter(|(_, e)| e.object == Some(number))
            .map(|(&seq, _)| seq)
            .collect();
        if let Some(state) = self.objects.get_mut(&number) {
            state.given_up = true;
        }
        let (Some(&first), Some(&last)) = (seqs.first(), seqs.last()) else {
            self.drop_done_objects();
            return;
        };
        let from_time_us = self.entries.get(&first).map_or(0, |e| e.unit.time_us);
        let to_time_us = self.entries.get(&last).map_or(0, |e| e.unit.time_us);
        for seq in seqs {
            self.forget(seq);
        }
        self.report(GivenUp {
            seqs: SeqRange(first, last),
            from_time_us,
            to_time_us,
            reason,
        });
        self.drop_done_objects();
    }

    fn report(&mut self, gap: GivenUp) {
        match self.given_up.last_mut() {
            Some(last)
                if last.reason == gap.reason && last.seqs.1.saturating_add(1) == gap.seqs.0 =>
            {
                last.seqs.1 = gap.seqs.1;
                last.to_time_us = gap.to_time_us;
            }
            _ => self.given_up.push(gap),
        }
        if self.given_up.len() > MAX_GIVEN_UP {
            let excess = self.given_up.len() - MAX_GIVEN_UP;
            self.given_up.drain(..excess);
        }
    }

    /// Give up units that arrived before `oldest_us` (older than the window).
    pub fn expire(&mut self, oldest_us: i64) {
        let old: Vec<u64> = self
            .entries
            .iter()
            .take_while(|(_, e)| e.unit.time_us < oldest_us)
            .map(|(&seq, _)| seq)
            .collect();
        for seq in old {
            self.give_up(seq, GapReason::Expired);
        }
    }

    /// Gaps not yet reported.
    pub fn take_given_up(&mut self) -> Vec<GivenUp> {
        std::mem::take(&mut self.given_up)
    }

    /// Note time left out on purpose (no units of it were numbered), to be
    /// reported with the gaps. Empty or backwards spans are nothing; the
    /// oldest go beyond [`MAX_GIVEN_UP`].
    pub fn left_out(&mut self, from_time_us: i64, to_time_us: i64, reason: GapReason) {
        if to_time_us <= from_time_us {
            return;
        }
        self.left_out.push(LeftOut {
            from_time_us,
            to_time_us,
            reason,
        });
        if self.left_out.len() > MAX_GIVEN_UP {
            let excess = self.left_out.len() - MAX_GIVEN_UP;
            self.left_out.drain(..excess);
        }
    }

    /// Time left out not yet reported.
    pub fn take_left_out(&mut self) -> Vec<LeftOut> {
        std::mem::take(&mut self.left_out)
    }

    /// A session started: live sending waits for the next keyframe.
    pub fn connected(&mut self) {
        self.connected = true;
        self.live_from = None;
        for entry in self.entries.values_mut() {
            entry.sent = false;
        }
    }

    /// The session ended: everything unconfirmed is sent again next time.
    pub fn disconnected(&mut self) {
        self.connected = false;
        self.live_from = None;
        for entry in self.entries.values_mut() {
            entry.sent = false;
        }
    }

    /// The next live unit after `after` (unsent), jumping to the newest
    /// keyframe when the live sender is over [`LIVE_LAG_US`] behind.
    pub fn next_live(&mut self, after: Option<u64>) -> io::Result<Option<(MediaUnit, i64)>> {
        let Some(live_from) = self.live_from else {
            return Ok(None);
        };
        let newest = self.entries.values().next_back().map(|e| e.unit.time_us);
        let start = after.map_or(live_from, |a| (a + 1).max(live_from));
        let next = self
            .entries
            .range(start..)
            .find(|(_, e)| !e.sent)
            .map(|(&seq, e)| (seq, e.unit.time_us));
        let Some((mut seq, time_us)) = next else {
            return Ok(None);
        };
        if newest.is_some_and(|newest| newest - time_us > LIVE_LAG_US) {
            let jump = self
                .entries
                .range(seq..)
                .rev()
                .find(|(_, e)| !e.sent && (e.unit.keyframe() || self.every_unit_starts()))
                .map(|(&s, _)| s);
            if let Some(jump) = jump {
                if jump > seq {
                    self.live_from = Some(jump);
                    seq = jump;
                }
            }
        }
        self.load(seq)
    }

    /// The oldest unsent unit before live sending's start.
    pub fn next_backlog(&mut self) -> io::Result<Option<(MediaUnit, i64)>> {
        let limit = self.live_from.unwrap_or(u64::MAX);
        let seq = self
            .entries
            .range(..limit)
            .find(|(_, e)| !e.sent)
            .map(|(&seq, _)| seq);
        match seq {
            Some(seq) => self.load(seq),
            None => Ok(None),
        }
    }

    pub fn mark_sent(&mut self, seq: u64) {
        if let Some(entry) = self.entries.get_mut(&seq) {
            entry.sent = true;
        }
    }

    pub fn counts(&self) -> Counts {
        Counts {
            units: self.entries.len(),
            memory_bytes: self.memory,
            disk_bytes: self.disk,
            oldest_us: self.entries.values().next().map(|e| e.unit.time_us),
        }
    }

    /// The unit (read back from disk when spilled) and its group's start.
    fn load(&mut self, seq: u64) -> io::Result<Option<(MediaUnit, i64)>> {
        let Some(entry) = self.entries.get(&seq) else {
            return Ok(None);
        };
        let gop_us = entry.gop_us;
        let Some((file, offset, len)) = entry.spilled else {
            return Ok(Some((entry.unit.clone(), gop_us)));
        };
        let mut unit = entry.unit.clone();
        let (handle, _, _) = self
            .files
            .get_mut(&file)
            .ok_or_else(|| io::Error::other("spill file missing"))?;
        handle.seek(SeekFrom::Start(offset))?;
        let mut bytes = vec![0u8; len as usize];
        handle.read_exact(&mut bytes)?;
        match frame::read_frame(&mut bytes.as_slice())? {
            frame::Frame::Media(read) if read.seq == seq => unit.data = read.data,
            _ => return Err(io::Error::other("spill file does not match its index")),
        }
        Ok(Some((unit, gop_us)))
    }

    fn enforce_budget(&mut self) {
        while self.memory > self.budget.memory_bytes {
            let oldest = self
                .entries
                .iter()
                .find(|(_, e)| e.spilled.is_none())
                .map(|(&s, _)| s);
            let Some(seq) = oldest else { break };
            if self.budget.disk_bytes == 0 || self.budget.dir.is_none() {
                self.give_up(seq, GapReason::OutageFull);
                continue;
            }
            while self
                .entries
                .get(&seq)
                .is_some_and(|entry| self.disk + entry.bytes as u64 > self.budget.disk_bytes)
            {
                let Some(&first) = self.entries.keys().next() else {
                    break;
                };
                self.give_up(first, GapReason::OutageFull);
                if first == seq {
                    break;
                }
            }
            if !self.entries.contains_key(&seq) {
                continue;
            }
            if let Err(error) = self.spill(seq) {
                tracing::warn!(%error, "the outage folder could not be written: units given up");
                self.give_up(seq, GapReason::OutageFull);
            }
        }
    }

    fn spill(&mut self, seq: u64) -> io::Result<()> {
        let dir = self
            .budget
            .dir
            .clone()
            .ok_or_else(|| io::Error::other("no outage folder"))?;
        let number = match self.writing {
            Some(n) if self.files.get(&n).is_some_and(|f| f.2 < SPILL_FILE_BYTES) => n,
            _ => {
                fs::create_dir_all(&dir)?;
                let n = self.next_file;
                self.next_file += 1;
                let path = dir.join(spill_name(self.epoch, n));
                let file = OpenOptions::new()
                    .create(true)
                    .truncate(true)
                    .read(true)
                    .write(true)
                    .open(path)?;
                self.files.insert(n, (file, 0, 0));
                self.writing = Some(n);
                n
            }
        };
        let entry = self
            .entries
            .get_mut(&seq)
            .ok_or_else(|| io::Error::other("no such unit"))?;
        let mut bytes = Vec::with_capacity(entry.bytes + 64);
        frame::encode_media(&mut bytes, &entry.unit)?;
        let (file, count, size) = self
            .files
            .get_mut(&number)
            .ok_or_else(|| io::Error::other("spill file missing"))?;
        let offset = *size;
        file.seek(SeekFrom::Start(offset))?;
        file.write_all(&bytes)?;
        *size += bytes.len() as u64;
        *count += 1;
        entry.spilled = Some((number, offset, bytes.len() as u32));
        entry.unit.data = Vec::new();
        self.memory -= entry.bytes;
        self.disk += entry.bytes as u64;
        Ok(())
    }

    /// Give up a unit; on a sealed track, its whole object.
    fn give_up(&mut self, seq: u64, reason: GapReason) {
        let Some(entry) = self.entries.get(&seq) else {
            return;
        };
        if let Some(object) = entry.object {
            self.give_up_object(object, reason);
            return;
        }
        let time_us = entry.unit.time_us;
        self.forget(seq);
        self.report(GivenUp {
            seqs: SeqRange(seq, seq),
            from_time_us: time_us,
            to_time_us: time_us,
            reason,
        });
    }

    fn forget(&mut self, seq: u64) {
        let Some(entry) = self.entries.remove(&seq) else {
            return;
        };
        match entry.spilled {
            None => self.memory -= entry.bytes,
            Some((number, _, _)) => {
                self.disk -= entry.bytes as u64;
                let empty = self.files.get_mut(&number).is_some_and(|(_, count, _)| {
                    *count -= 1;
                    *count == 0
                });
                if empty && self.writing != Some(number) {
                    self.files.remove(&number);
                    if let Some(dir) = &self.budget.dir {
                        let _ = fs::remove_file(
                            dir.join(format!("{:016x}-{number}.spill", self.epoch)),
                        );
                    }
                }
            }
        }
    }

    /// Remove this track's spill files (the track is gone).
    pub fn discard(&mut self) {
        self.entries.clear();
        self.objects.clear();
        self.files.clear();
        if let Some(dir) = &self.budget.dir {
            for number in 0..self.next_file {
                let _ = fs::remove_file(dir.join(spill_name(self.epoch, number)));
            }
            let _ = fs::remove_file(dir.join(description_name(self.epoch)));
            let _ = fs::remove_file(dir.join(kept_name(self.epoch)));
        }
        self.memory = 0;
        self.disk = 0;
        self.keep_files = false;
    }
}

/// What a clean stop left unconfirmed.
fn kept_name(epoch: u64) -> String {
    format!("{epoch:016x}.kept.json")
}

/// What a track's outage files held when they were deleted unsent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Deleted {
    /// Units that were still to be sent.
    pub units: usize,
    /// Their unit numbers and arrival times (none: no unit was found).
    pub seqs: Option<SeqRange>,
    pub from_time_us: i64,
    pub to_time_us: i64,
}

/// Deletes every outage file of track `epoch` in `dir` (spill files, the
/// clean stop's index, the description) without sending any of it, and says
/// what was still to be sent. Only frame headers are read, never a payload.
pub fn delete_track_files(dir: &std::path::Path, epoch: u64) -> Deleted {
    let kept: Option<SeqRanges> = fs::read(dir.join(kept_name(epoch)))
        .ok()
        .and_then(|bytes| serde_json::from_slice::<Vec<SeqRange>>(&bytes).ok())
        .map(|ranges| SeqRanges::from_wire(&ranges));
    let prefix = format!("{epoch:016x}-");
    let spills: Vec<PathBuf> = fs::read_dir(dir)
        .map(|entries| {
            entries
                .filter_map(|entry| {
                    let entry = entry.ok()?;
                    let name = entry.file_name().into_string().ok()?;
                    let number = name.strip_prefix(&prefix)?.strip_suffix(".spill")?;
                    number.parse::<u32>().ok()?;
                    Some(entry.path())
                })
                .collect()
        })
        .unwrap_or_default();
    let mut deleted = Deleted {
        units: 0,
        seqs: None,
        from_time_us: i64::MAX,
        to_time_us: i64::MIN,
    };
    for path in &spills {
        for (seq, time_us) in unit_headers(path) {
            if kept.as_ref().is_some_and(|kept| !kept.contains(seq)) {
                continue;
            }
            deleted.units += 1;
            deleted.seqs = Some(match deleted.seqs {
                None => SeqRange(seq, seq),
                Some(SeqRange(a, b)) => SeqRange(a.min(seq), b.max(seq)),
            });
            deleted.from_time_us = deleted.from_time_us.min(time_us);
            deleted.to_time_us = deleted.to_time_us.max(time_us);
        }
        let _ = fs::remove_file(path);
    }
    let _ = fs::remove_file(dir.join(kept_name(epoch)));
    let _ = fs::remove_file(dir.join(description_name(epoch)));
    if deleted.units == 0 {
        deleted.from_time_us = 0;
        deleted.to_time_us = 0;
    }
    deleted
}

/// Unit number and arrival time of each whole media unit in a spill file,
/// from the frame headers (layout in `nw_backup_protocol::frame`: kind, then
/// version, media, flags, track, seq, time_us, …). Stops at a cut-off frame.
fn unit_headers(path: &std::path::Path) -> Vec<(u64, i64)> {
    const HEAD: usize = 1 + 24;
    let mut out = Vec::new();
    let Ok(file) = File::open(path) else {
        return out;
    };
    let size = file.metadata().map_or(0, |m| m.len());
    let mut input = io::BufReader::new(file);
    let mut at: u64 = 0;
    loop {
        let mut prefix = [0u8; frame::PREFIX_BYTES];
        if input.read_exact(&mut prefix).is_err() {
            break;
        }
        let Ok(length) = frame::body_length(prefix) else {
            break;
        };
        at = at.saturating_add((frame::PREFIX_BYTES + length) as u64);
        if at > size || length < HEAD {
            break;
        }
        let mut head = [0u8; HEAD];
        if input.read_exact(&mut head).is_err() {
            break;
        }
        let rest = i64::try_from(length - HEAD).unwrap_or(i64::MAX);
        if input.seek_relative(rest).is_err() {
            break;
        }
        // Kind 2 is a media unit; a spill file holds nothing else.
        let (Some(2), Some(seq), Some(time)) = (
            head.first().copied(),
            head.get(9..17).and_then(|b| <[u8; 8]>::try_from(b).ok()),
            head.get(17..25).and_then(|b| <[u8; 8]>::try_from(b).ok()),
        ) else {
            continue;
        };
        out.push((u64::from_le_bytes(seq), i64::from_le_bytes(time)));
    }
    out
}

/// The file describing a track whose units are in the outage folder.
pub fn description_name(epoch: u64) -> String {
    format!("{epoch:016x}.track.json")
}

impl Drop for Outbox {
    fn drop(&mut self) {
        if !self.keep_files {
            self.discard();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nw_backup_protocol::frame::flags;

    fn unit(time_us: i64, keyframe: bool, bytes: usize) -> MediaUnit {
        MediaUnit {
            media: MediaKind::Video,
            flags: if keyframe { flags::KEYFRAME } else { 0 },
            track: 1,
            seq: 0,
            time_us,
            pts_ns: Some(time_us as u64 * 1000),
            dts_ns: None,
            data: vec![7; bytes],
        }
    }

    fn memory_only(bytes: usize) -> Budget {
        Budget {
            memory_bytes: bytes,
            disk_bytes: 0,
            dir: None,
        }
    }

    /// 1 s of 10 fps from `start_us`, a keyframe first.
    fn second(outbox: &mut Outbox, start_us: i64, bytes: usize) {
        for i in 0..10 {
            outbox.push(unit(start_us + i * 100_000, i == 0, bytes));
        }
    }

    #[test]
    fn confirmed_units_are_forgotten() {
        let mut outbox = Outbox::new(MediaKind::Video, 1, memory_only(1 << 20));
        second(&mut outbox, 0, 100);
        assert_eq!(outbox.counts().units, 10);
        outbox.confirmed(&SeqRanges::from_wire(&[SeqRange(1, 4), SeqRange(9, 20)]));
        assert_eq!(
            outbox.counts(),
            Counts {
                units: 4,
                memory_bytes: 400,
                disk_bytes: 0,
                oldest_us: Some(400_000)
            }
        );
    }

    #[test]
    fn live_starts_at_a_keyframe_and_the_rest_is_backlog() {
        let mut outbox = Outbox::new(MediaKind::Video, 1, memory_only(1 << 20));
        second(&mut outbox, 0, 100); // 1–10: before the connection
        outbox.connected();
        outbox.push(unit(1_000_000, false, 100)); // 11: mid-group, still backlog
        assert!(
            outbox.next_live(None).unwrap().is_none(),
            "waits for a keyframe"
        );
        second(&mut outbox, 1_100_000, 100); // 12–21, keyframe at 12
        let (first, gop) = outbox.next_live(None).unwrap().unwrap();
        assert_eq!((first.seq, gop), (12, 1_100_000));
        outbox.mark_sent(12);
        assert_eq!(outbox.next_live(Some(12)).unwrap().unwrap().0.seq, 13);
        // The backlog is 1–11, oldest first; 11 belongs to the group from 0.
        let (backlog, gop) = outbox.next_backlog().unwrap().unwrap();
        assert_eq!((backlog.seq, gop), (1, 0));
        for seq in 1..=10 {
            outbox.mark_sent(seq);
        }
        let (last, gop) = outbox.next_backlog().unwrap().unwrap();
        assert_eq!((last.seq, gop), (11, 0));
        outbox.mark_sent(11);
        assert!(outbox.next_backlog().unwrap().is_none());
        // A lost connection sends everything unconfirmed again.
        outbox.disconnected();
        outbox.connected();
        assert_eq!(outbox.next_backlog().unwrap().unwrap().0.seq, 1);
    }

    #[test]
    fn a_live_sender_far_behind_jumps_to_the_newest_keyframe() {
        let mut outbox = Outbox::new(MediaKind::Video, 1, memory_only(1 << 20));
        outbox.connected();
        for s in 0..8 {
            second(&mut outbox, s * 1_000_000, 100);
        }
        // Nothing sent yet and 7 s behind: live jumps to the keyframe at 7 s.
        let (next, _) = outbox.next_live(None).unwrap().unwrap();
        assert_eq!((next.seq, next.time_us), (71, 7_000_000));
        // What it skipped is the backlog now.
        assert_eq!(outbox.next_backlog().unwrap().unwrap().0.seq, 1);
    }

    #[test]
    fn over_the_memory_budget_units_go_to_disk_and_come_back() {
        let dir = tempfile::tempdir().unwrap();
        let budget = Budget {
            memory_bytes: 2_500,
            disk_bytes: 1 << 20,
            dir: Some(dir.path().to_owned()),
        };
        let mut outbox = Outbox::new(MediaKind::Video, 0xab, budget);
        second(&mut outbox, 0, 1000);
        let counts = outbox.counts();
        assert_eq!(
            (counts.units, counts.memory_bytes, counts.disk_bytes),
            (10, 2000, 8000)
        );
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
        outbox.connected();
        let (back, _) = outbox.next_backlog().unwrap().unwrap();
        assert_eq!(
            (back.seq, back.data.len()),
            (1, 1000),
            "read back from disk"
        );
        assert!(back.data.iter().all(|&b| b == 7));
        // Confirming everything on disk deletes the file once it is not the one written.
        outbox.confirmed(&SeqRanges::from_wire(&[SeqRange(1, 10)]));
        assert_eq!(outbox.counts(), Counts::default());
        drop(outbox);
        assert_eq!(
            fs::read_dir(dir.path()).unwrap().count(),
            0,
            "dropped tracks leave no files"
        );
    }

    #[test]
    fn a_full_folder_gives_up_the_oldest() {
        let dir = tempfile::tempdir().unwrap();
        let budget = Budget {
            memory_bytes: 1_000,
            disk_bytes: 3_000,
            dir: Some(dir.path().to_owned()),
        };
        let mut outbox = Outbox::new(MediaKind::Video, 1, budget);
        second(&mut outbox, 0, 1000);
        let counts = outbox.counts();
        assert_eq!(
            (counts.units, counts.disk_bytes),
            (4, 3000),
            "3 on disk, 1 in memory"
        );
        assert_eq!(outbox.counts().oldest_us, Some(600_000));
        assert_eq!(
            outbox.take_given_up(),
            [GivenUp {
                seqs: SeqRange(1, 6),
                from_time_us: 0,
                to_time_us: 500_000,
                reason: GapReason::OutageFull
            }]
        );
        // No folder at all: over memory is given up at once.
        let mut bare = Outbox::new(MediaKind::Video, 2, memory_only(1_500));
        second(&mut bare, 0, 1000);
        assert_eq!(bare.counts().units, 1);
    }

    #[test]
    fn a_clean_stop_keeps_units_for_the_next_run() {
        let dir = tempfile::tempdir().unwrap();
        let budget = Budget {
            memory_bytes: 2_500,
            disk_bytes: 1 << 20,
            dir: Some(dir.path().to_owned()),
        };
        let mut outbox = Outbox::new(MediaKind::Video, 0x77, budget.clone());
        second(&mut outbox, 0, 1000); // 1–10; 1–8 on disk, 9–10 in memory
        outbox.confirmed(&SeqRanges::from_wire(&[SeqRange(1, 2)]));
        outbox.persist();
        drop(outbox);
        // The next run finds 3–10, numbered as before, all backlog.
        let mut back = Outbox::recover(MediaKind::Video, 0x77, budget).unwrap();
        assert_eq!(back.counts().units, 8);
        assert_eq!(back.counts().memory_bytes, 0);
        back.connected();
        let (first, gop) = back.next_backlog().unwrap().unwrap();
        assert_eq!((first.seq, first.data.len(), gop), (3, 1000, 0));
        assert!(back.next_live(None).unwrap().is_none());
        // New units continue the numbering.
        assert_eq!(back.push(unit(1_000_000, true, 10)), 11);
        back.confirmed(&SeqRanges::from_wire(&[SeqRange(1, 11)]));
        assert_eq!(back.counts().units, 0);
        drop(back);
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 0);
    }

    #[test]
    fn time_left_out_is_reported_apart_from_units_given_up() {
        let mut outbox = Outbox::new(MediaKind::Video, 1, memory_only(1 << 20));
        outbox.left_out(1_000, 5_000, GapReason::BetweenEvents);
        outbox.left_out(9_000, 9_000, GapReason::BetweenEvents);
        outbox.left_out(9_000, 8_000, GapReason::BetweenEvents);
        assert!(outbox.take_given_up().is_empty(), "no units were given up");
        assert_eq!(
            outbox.take_left_out(),
            vec![LeftOut {
                from_time_us: 1_000,
                to_time_us: 5_000,
                reason: GapReason::BetweenEvents
            }],
            "empty and backwards spans are nothing"
        );
        assert!(outbox.take_left_out().is_empty(), "reported once");
        // Waiting for a track that does not open: bounded.
        for i in 0..(MAX_GIVEN_UP as i64 + 10) {
            outbox.left_out(i * 10, i * 10 + 5, GapReason::BetweenEvents);
        }
        let kept = outbox.take_left_out();
        assert_eq!(kept.len(), MAX_GIVEN_UP);
        assert_eq!(kept[0].from_time_us, 100, "the oldest went");
        assert_eq!(outbox.counts().units, 0);
    }

    #[test]
    fn units_older_than_the_window_are_given_up() {
        let mut outbox = Outbox::new(MediaKind::Video, 1, memory_only(1 << 20));
        second(&mut outbox, 0, 10);
        second(&mut outbox, 1_000_000, 10);
        outbox.expire(1_000_000);
        assert_eq!(outbox.counts().units, 10);
        let gaps = outbox.take_given_up();
        assert_eq!(gaps.len(), 1);
        assert_eq!(
            (gaps[0].seqs, gaps[0].reason),
            (SeqRange(1, 10), GapReason::Expired)
        );
        assert!(outbox.take_given_up().is_empty());
    }

    // ------------------------------------------------------------------
    // Sealed tracks
    // ------------------------------------------------------------------

    use nw_backup_protocol::{
        messages::{Codec, SealedManifest},
        seal::{DEFAULT_CHUNK_BYTES, HEADER_BYTES, MAGIC, TAG_BYTES},
    };

    const KEY_A: [u8; 32] = [0xaa; 32];
    const KEY_B: [u8; 32] = [0xbb; 32];
    const PREFIX: &str = "backup/o/c/";

    fn start(object: u32, key: [u8; 32], time_us: i64) -> MediaUnit {
        let mut header = [0u8; HEADER_BYTES];
        header[..8].copy_from_slice(MAGIC);
        header[8..12].copy_from_slice(&DEFAULT_CHUNK_BYTES.to_le_bytes());
        header[HEADER_KEY].copy_from_slice(&key);
        SealedPiece::Start {
            object,
            object_key: format!("{PREFIX}2026-12-19/000000Z-0000000000000001-o{object}.mp4"),
            header,
        }
        .to_unit(1, 0, time_us)
        .unwrap()
    }

    fn chunk(object: u32, index: u32, last: bool, bytes: usize, time_us: i64) -> MediaUnit {
        SealedPiece::Chunk {
            object,
            index,
            last,
            // A sealed chunk is never shorter than its AES-GCM tag.
            ciphertext: vec![9; bytes.max(TAG_BYTES)],
        }
        .to_unit(1, 0, time_us)
        .unwrap()
    }

    fn manifest(object: u32, chunks: u64, time_us: i64) -> MediaUnit {
        SealedPiece::Manifest {
            object,
            manifest: SealedManifest {
                start_us: 0,
                end_us: 1,
                frames: 1,
                codec: Codec::H264,
                width: 1,
                height: 1,
                sound: false,
                chunks,
                complete: true,
            },
        }
        .to_unit(1, 0, time_us)
        .unwrap()
    }

    /// Object `object`: its start, `chunks` chunks of `bytes`, its manifest,
    /// pushed a millisecond apart from `time_us`. Returns their numbers.
    fn whole(
        outbox: &mut Outbox,
        object: u32,
        key: [u8; 32],
        chunks: u32,
        bytes: usize,
        time_us: i64,
    ) -> Vec<u64> {
        let mut seqs = vec![outbox.push(start(object, key, time_us))];
        for index in 0..chunks {
            let at = time_us + 1000 * i64::from(index + 1);
            seqs.push(outbox.push(chunk(object, index, index + 1 == chunks, bytes, at)));
        }
        seqs.push(outbox.push(manifest(
            object,
            u64::from(chunks),
            time_us + 1000 * i64::from(chunks + 1),
        )));
        seqs
    }

    #[test]
    fn a_sealed_track_keeps_only_pieces_that_follow_their_object() {
        let mut outbox = Outbox::new(MediaKind::Sealed, 1, memory_only(1 << 20));
        assert_eq!(whole(&mut outbox, 0, KEY_A, 2, 10, 0), [1, 2, 3, 4]);
        // Not a sealed piece; a chunk of an object never started; a second
        // start of object 0; a chunk after its manifest: none kept.
        assert_eq!(outbox.push(unit(0, true, 10)), 0);
        assert_eq!(outbox.push(chunk(7, 0, false, 10, 0)), 0);
        assert_eq!(outbox.push(start(0, KEY_A, 0)), 0);
        assert_eq!(outbox.push(chunk(0, 2, false, 10, 0)), 0);
        assert_eq!(outbox.counts().units, 4);
        // Every sealed unit may start a run: live begins at once.
        outbox.connected();
        assert_eq!(whole(&mut outbox, 1, KEY_A, 1, 10, 0), [5, 6, 7]);
        assert_eq!(outbox.next_live(None).unwrap().unwrap().0.seq, 5);
        assert_eq!(outbox.next_backlog().unwrap().unwrap().0.seq, 1);
    }

    #[test]
    fn a_full_outbox_gives_up_whole_objects_and_not_their_later_pieces() {
        // Room for about one object in memory, no folder.
        let mut outbox = Outbox::new(MediaKind::Sealed, 1, memory_only(5_000));
        let first = whole(&mut outbox, 0, KEY_A, 3, 1000, 0);
        assert_eq!(first, [1, 2, 3, 4, 5]);
        assert!(outbox.take_given_up().is_empty());
        // Object 1's pieces push object 0 out, whole.
        assert_eq!(outbox.push(start(1, KEY_A, 10_000)), 6);
        assert_eq!(outbox.push(chunk(1, 0, false, 1000, 11_000)), 7);
        assert_eq!(outbox.push(chunk(1, 1, false, 1000, 12_000)), 8);
        let gaps = outbox.take_given_up();
        assert_eq!(
            gaps,
            [GivenUp {
                seqs: SeqRange(1, 5),
                from_time_us: 0,
                to_time_us: 4000,
                reason: GapReason::OutageFull
            }]
        );
        // Object 1 alone outgrows the memory: given up whole, and what
        // follows of it is not kept (the sealer starts a new object).
        assert_eq!(outbox.push(chunk(1, 2, false, 4000, 13_000)), 0);
        assert_eq!(outbox.counts().units, 0);
        let gaps = outbox.take_given_up();
        assert_eq!(gaps.len(), 1);
        assert_eq!(gaps[0].seqs, SeqRange(6, 9));
        assert_eq!(outbox.push(chunk(1, 3, true, 10, 14_000)), 0);
        assert_eq!(outbox.push(manifest(1, 4, 15_000)), 0);
        // Numbering goes on after what was given up (refused pieces take
        // no number).
        assert_eq!(outbox.push(start(2, KEY_A, 16_000)), 10);
    }

    #[test]
    fn an_expired_sealed_unit_takes_its_whole_object_with_it() {
        let mut outbox = Outbox::new(MediaKind::Sealed, 1, memory_only(1 << 20));
        whole(&mut outbox, 0, KEY_A, 3, 10, 0);
        whole(&mut outbox, 1, KEY_A, 3, 10, 1_000_000);
        // Only object 0's start is older than the window.
        outbox.expire(500);
        let gaps = outbox.take_given_up();
        assert_eq!(gaps.len(), 1);
        assert_eq!(
            (gaps[0].seqs, gaps[0].reason),
            (SeqRange(1, 5), GapReason::Expired)
        );
        assert_eq!(outbox.counts().units, 5);
    }

    #[test]
    fn objects_that_cannot_go_to_the_ingest_a_track_opened_on_are_named() {
        let mut outbox = Outbox::new(MediaKind::Sealed, 1, memory_only(1 << 20));
        whole(&mut outbox, 0, KEY_A, 2, 10, 0); // 1–4
        whole(&mut outbox, 1, KEY_B, 2, 10, 0); // 5–8
        outbox.push(start(2, KEY_A, 0)); // 9, still open
        outbox.push(chunk(2, 0, false, 10, 0)); // 10
                                                // Held by the ingest that confirmed them.
        let held = SeqRanges::from_wire(&[SeqRange(9, 9)]);
        outbox.confirmed(&held);
        assert_eq!(
            outbox.undeliverable(&held, &KEY_A, PREFIX),
            [(1, Undeliverable::OtherKey)]
        );
        assert_eq!(
            outbox.undeliverable(&held, &KEY_A, "backup/elsewhere/"),
            [
                (0, Undeliverable::OtherPrefix),
                (1, Undeliverable::OtherKey)
            ]
        );
        // Another ingest that does not hold object 2's start: moved.
        assert_eq!(
            outbox.undeliverable(&SeqRanges::new(), &KEY_B, PREFIX),
            [
                (0, Undeliverable::OtherKey),
                (2, Undeliverable::HeldElsewhere)
            ]
        );
        outbox.give_up_object(2, GapReason::Unknown);
        assert_eq!(outbox.take_given_up()[0].seqs, SeqRange(10, 10));
        assert_eq!(outbox.push(chunk(2, 1, false, 10, 0)), 0, "given up");
        assert!(outbox
            .undeliverable(&SeqRanges::new(), &KEY_A, PREFIX)
            .iter()
            .all(|(object, _)| *object != 2));
        // Gaps of objects one after another merge.
        outbox.give_up_object(0, GapReason::Unknown);
        outbox.give_up_object(1, GapReason::Unknown);
        assert_eq!(outbox.take_given_up()[0].seqs, SeqRange(1, 8));
        assert_eq!(outbox.counts().units, 0);
    }

    #[test]
    fn a_sealed_track_comes_back_after_a_restart_with_its_objects() {
        let dir = tempfile::tempdir().unwrap();
        let budget = Budget {
            memory_bytes: 1 << 20,
            disk_bytes: 1 << 20,
            dir: Some(dir.path().to_owned()),
        };
        let mut outbox = Outbox::new(MediaKind::Sealed, 0x5e, budget.clone());
        whole(&mut outbox, 0, KEY_A, 2, 100, 0); // 1–4
        outbox.push(start(1, KEY_A, 10)); // 5
        outbox.push(chunk(1, 0, false, 100, 11)); // 6
        outbox.confirmed(&SeqRanges::from_wire(&[SeqRange(1, 5)]));
        outbox.persist();
        drop(outbox);
        let mut back = Outbox::recover(MediaKind::Sealed, 0x5e, budget.clone()).unwrap();
        assert_eq!(back.counts().units, 1);
        assert_eq!(back.foreign_units(), 0);
        // Object 1's start was confirmed: an ingest without it is elsewhere.
        assert_eq!(
            back.undeliverable(&SeqRanges::new(), &KEY_A, PREFIX),
            [(1, Undeliverable::HeldElsewhere)]
        );
        assert!(back
            .undeliverable(&SeqRanges::from_wire(&[SeqRange(1, 5)]), &KEY_A, PREFIX)
            .is_empty());
        // Its pieces go on, numbered after.
        assert_eq!(back.push(chunk(1, 1, true, 10, 12)), 7);
        assert_eq!(back.push(manifest(1, 2, 13)), 8);
        back.persist();
        drop(back);

        // The same files read as a plain track keep nothing sealed (6–8
        // were written; 1–5 had been confirmed before reaching the disk).
        let plain = Outbox::recover(MediaKind::Video, 0x5e, budget).unwrap();
        assert_eq!(plain.counts().units, 0);
        assert_eq!(plain.foreign_units(), 3);
    }

    #[test]
    fn an_earlier_versions_outage_files_are_deleted_unread_with_what_they_held() {
        let dir = tempfile::tempdir().unwrap();
        let budget = Budget {
            memory_bytes: 2_500,
            disk_bytes: 1 << 20,
            dir: Some(dir.path().to_owned()),
        };
        let mut outbox = Outbox::new(MediaKind::Video, 0x77, budget);
        second(&mut outbox, 5_000_000, 1000); // 1–10, 1–8 on disk
        outbox.confirmed(&SeqRanges::from_wire(&[SeqRange(1, 2)]));
        outbox.persist();
        drop(outbox);
        fs::write(dir.path().join(description_name(0x77)), b"{}").unwrap();
        fs::write(dir.path().join("notes.txt"), b"keep").unwrap();
        let deleted = delete_track_files(dir.path(), 0x77);
        assert_eq!(
            deleted,
            Deleted {
                units: 8,
                seqs: Some(SeqRange(3, 10)),
                from_time_us: 5_200_000,
                to_time_us: 5_900_000,
            }
        );
        let left: Vec<String> = fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(left, ["notes.txt"]);
        // Nothing there: nothing deleted.
        assert_eq!(delete_track_files(dir.path(), 0x78).units, 0);
    }
}
