//! Sealed tracks: a camera's footage encrypted on the recorder before it is
//! sent (protocol 2).
//!
//! A [`SealedTrack`] takes the camera's units as they arrive (Annex-B video,
//! raw AAC sound) and seals them with a [`MinuteSealer`]: fragmented MP4 in
//! NWSEAL2 objects, to the customer's key. Only the sealed pieces (an
//! object's start, its chunks, its manifest) are numbered and kept in the
//! outbox; the ingest stores them without being able to open them. There is
//! no other way out: nothing is sent unsealed, ever.
//!
//! # The key, and failing closed
//!
//! The only key sealed to is a [`CustomerSealKey`], taken from the ticket
//! ([`TicketKeys`] with [`Config::seal_keys`](crate::Config): on a recorder,
//! only the key an owner approved). The ingest checks
//! every object's start against the key in the ticket the track was opened
//! with, and keeps that key until the track opens again. So:
//!
//! - while the track is open, objects are sealed to the key it opened with;
//! - otherwise to the key in the newest ticket;
//! - with no usable key in the newest ticket (missing, malformed, a
//!   low-order point, or not accepted), nothing is sealed or kept: the open
//!   object is finished, the track is not opened, and the camera's problem
//!   is [`NO_KEY`];
//! - when the key changes, the open object ends at the next keyframe and the
//!   next one is sealed to the new key (logged, and shown as the track's
//!   notice). A renewed ticket with another key for an open track makes the
//!   session connect again, so the track opens with the new key.
//!
//! # When a track opens
//!
//! The ingest names where the objects go (`TrackOpened::object_prefix`,
//! checked here). Objects that cannot go to that ingest are given up whole,
//! as a gap ([`Outbox::undeliverable`]):
//!
//! - **held elsewhere (a move):** an earlier ingest confirmed part of the
//!   object and this one does not hold it. The rest could never be put
//!   together with it here; the earlier ingest finishes what it has as cut
//!   short. If it is the object being sealed, it ends there and a new object
//!   starts from the current picture group, which the track keeps unsealed
//!   in memory for this;
//! - **sealed to a replaced key:** objects sealed while the track was not
//!   open (an outage) to a key the customer has since replaced. The ingest
//!   would refuse them, and the track with them, every time they are sent,
//!   holding up the camera's backup for good; and the customer replaced the
//!   key, so they cannot be opened with the new one. They are given up;
//! - **named under another prefix:** the same, for a changed object prefix.

use std::sync::{atomic::Ordering, Arc};

use nw_backup_protocol::{
    frame::{MediaKind, MediaUnit, SealedPiece},
    messages::{
        Codec, GapReason, SealedFormat, SealedManifest, SealedScheme, TrackFormat, TrackKind,
        TrackOpened, TrackRefusal,
    },
    ranges::SeqRanges,
    seal::{
        CustomerSealKey, KeySource, SealKeyError, SealKeyPolicy, TicketKeys, DEFAULT_CHUNK_BYTES,
    },
    ticket::Ticket,
};

use crate::{
    fmp4::AudioConfig,
    lock,
    minute::{os_random, MinuteSealer, MinuteSettings, SealedPart},
    now_us,
    outbox::{Outbox, Undeliverable},
    Shared, TrackState,
};

/// A camera's problem while its ticket has no usable key for it.
pub const NO_KEY: &str = "No valid Cloud Backup key for this camera: set it up in the portal";
/// The ticket names a key no owner approved on this recorder.
pub const NOT_APPROVED: &str =
    "Waiting for an owner to approve the backup key for this recorder: Cloud Backup in NeuroWatch Cloud";
/// Why nothing is backed up while the backup server does not take sealed
/// tracks (it does not speak protocol 2).
pub const NEEDS_UPDATE: &str = "The backup server needs an update.";
/// A track opened without a usable object prefix.
pub(crate) const BAD_PREFIX: &str =
    "The backup server named no usable place for this camera's footage.";

/// The current picture group is kept unsealed for a new object to start
/// from, up to this many bytes and this long; a longer group is not kept.
const GOP_MAX_BYTES: usize = 16 * 1024 * 1024;
const GOP_MAX_US: i64 = 20_000_000;
/// Longest object prefix taken from an ingest (the object key must fit in
/// a sealed piece, `frame::MAX_OBJECT_KEY_BYTES`).
const MAX_PREFIX_BYTES: usize = 512;

/// What a sealed track declares when it opens: the ingest cannot read it
/// from the objects.
#[derive(Debug, Clone, PartialEq)]
pub struct SealedTrackSpec {
    /// The video's codec: H.264 or H.265.
    pub codec: Codec,
    pub width: u32,
    pub height: u32,
    /// Pictures a second, as the recorder measures them.
    pub fps: f64,
    /// Whether the objects carry the camera's sound (the plan must allow it).
    pub sound: bool,
    /// Plaintext bytes per sealed chunk.
    pub chunk_bytes: u32,
}

impl SealedTrackSpec {
    /// A spec with the default chunk size.
    pub fn new(codec: Codec, width: u32, height: u32, fps: f64, sound: bool) -> Self {
        Self {
            codec,
            width,
            height,
            fps,
            sound,
            chunk_bytes: DEFAULT_CHUNK_BYTES,
        }
    }

    /// The format `OpenTrack` declares.
    pub fn format(&self) -> TrackFormat {
        TrackFormat {
            codec: self.codec,
            width: Some(self.width),
            height: Some(self.height),
            sample_rate: None,
            channels: None,
            codec_data: None,
            sealed: Some(SealedFormat {
                scheme: SealedScheme::Nwseal2Fmp4,
                chunk_bytes: self.chunk_bytes,
                fps: declared_fps(self.fps),
                sound: self.sound,
            }),
        }
    }
}

/// A frame rate the ingest accepts as a declaration (finite, above 0).
fn declared_fps(fps: f64) -> f64 {
    if fps.is_finite() && fps > 0.0 {
        fps
    } else {
        1.0
    }
}

/// Whether an ingest's object prefix can name objects: relative, ending in
/// `/`, of the characters object keys use, no empty, `.` or `..` part.
pub(crate) fn usable_prefix(prefix: &str) -> bool {
    let parts: Vec<&str> = prefix.split('/').collect();
    let (Some((last, folders)), true) = (
        parts.split_last(),
        (1..=MAX_PREFIX_BYTES).contains(&prefix.len()),
    ) else {
        return false;
    };
    last.is_empty()
        && !folders.is_empty()
        && folders
            .iter()
            .all(|part| !part.is_empty() && *part != "." && *part != "..")
        && prefix
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"/._-~".contains(&b))
}

/// The key a ticket names for a camera, if this recorder accepts it.
pub(crate) fn key_in(
    ticket: &Ticket,
    camera_id: &str,
    policy: SealKeyPolicy,
) -> Result<CustomerSealKey, SealKeyError> {
    TicketKeys { ticket, policy }.key_for(camera_id)
}

/// Why a camera's ticket gives no key to seal to, in plain words.
pub(crate) fn why_no_key(error: &SealKeyError) -> &'static str {
    match error {
        SealKeyError::NotApproved => NOT_APPROVED,
        _ => NO_KEY,
    }
}

fn key_changed(old: &CustomerSealKey, new: &CustomerSealKey) -> String {
    format!(
        "Backup key changed ({} -> {}).",
        old.fingerprint(),
        new.fingerprint()
    )
}

/// One live sealed track's sealing (see the module docs).
pub(crate) struct SealState {
    camera_id: String,
    epoch: u64,
    spec: SealedTrackSpec,
    /// Where objects are named, from the newest `TrackOpened` (or the last
    /// one this camera had).
    prefix: Option<String>,
    /// The key in the newest ticket (`None`: no ticket read yet).
    latest: Option<Result<CustomerSealKey, SealKeyError>>,
    /// The key the track is open with in the current session.
    open_key: Option<CustomerSealKey>,
    sealer: Option<MinuteSealer>,
    /// The sealer could not be made (said once).
    unusable: bool,
    sound: Option<AudioConfig>,
    /// The current picture group, unsealed: a keyframe and what followed.
    gop: Vec<MediaUnit>,
    gop_bytes: usize,
    /// The group outgrew what is kept: nothing kept until the next keyframe.
    gop_dropped: bool,
    /// Shown with the track (a key change).
    notice: Option<String>,
    /// Ended (the backup stopped, or the track went): nothing more is sealed.
    stopped: bool,
}

impl SealState {
    pub(crate) fn new(
        camera_id: &str,
        epoch: u64,
        spec: SealedTrackSpec,
        prefix: Option<String>,
        latest: Option<Result<CustomerSealKey, SealKeyError>>,
    ) -> Self {
        Self {
            camera_id: camera_id.to_owned(),
            epoch,
            spec,
            prefix,
            latest,
            open_key: None,
            sealer: None,
            unusable: false,
            sound: None,
            gop: Vec::new(),
            gop_bytes: 0,
            gop_dropped: false,
            notice: None,
            stopped: false,
        }
    }

    /// The key to seal to now, if any (module docs).
    fn key(&self) -> Option<&CustomerSealKey> {
        match (&self.latest, &self.open_key) {
            (Some(Err(_)), _) | (None, None) => None,
            (_, Some(open)) => Some(open),
            (Some(Ok(latest)), None) => Some(latest),
        }
    }

    /// [`NO_KEY`] or [`NOT_APPROVED`] while the newest ticket has no usable key.
    pub(crate) fn problem(&self) -> Option<&'static str> {
        match &self.latest {
            Some(Err(error)) => Some(why_no_key(error)),
            _ => None,
        }
    }

    pub(crate) fn notice(&self) -> Option<String> {
        self.notice.clone()
    }

    /// The key in the newest ticket.
    pub(crate) fn set_latest(&mut self, key: Result<CustomerSealKey, SealKeyError>) {
        match (&self.latest, &key) {
            (Some(Ok(old)), Ok(new)) if old.public() == new.public() => {}
            (Some(Err(old)), Err(new)) if old == new => {}
            (_, Err(error)) => {
                tracing::warn!(camera = %self.camera_id, %error, "cloud backup: no valid backup key for this camera; nothing of it is backed up");
            }
            (_, Ok(new)) => {
                tracing::info!(camera = %self.camera_id, key = %new.fingerprint(), "cloud backup: backup key for this camera");
            }
        }
        self.latest = Some(key);
    }

    pub(crate) fn set_prefix(&mut self, prefix: &str) {
        if self.prefix.as_deref() != Some(prefix) {
            self.prefix = Some(prefix.to_owned());
        }
    }

    pub(crate) fn set_sound(&mut self, sound: Option<AudioConfig>) {
        let sound = sound.filter(|_| self.spec.sound);
        if sound != self.sound {
            self.sound = sound.clone();
            if let Some(sealer) = self.sealer.as_mut() {
                sealer.set_sound(sound);
            }
        }
    }

    pub(crate) fn spec_mut(&mut self) -> &mut SealedTrackSpec {
        &mut self.spec
    }

    /// The session ended: until the track opens again, the newest ticket's key.
    pub(crate) fn disconnected(&mut self) {
        self.open_key = None;
    }

    /// One camera unit; returns the newest unit number kept (0: none).
    pub(crate) fn push(&mut self, unit: MediaUnit, track: u32, outbox: &mut Outbox) -> u64 {
        if self.stopped {
            return 0;
        }
        match unit.media {
            MediaKind::Video => self.remember_picture(&unit),
            MediaKind::Audio if self.spec.sound => self.remember_sound(&unit),
            MediaKind::Audio | MediaKind::Sealed => return 0,
        }
        if self.key().is_none() {
            // Fail closed: end what is open, seal nothing more.
            return self.finish(track, outbox);
        }
        if self.prefix.is_none() {
            // Nothing can be named before an ingest says where: the picture
            // group waits.
            return 0;
        }
        if self.sealer.is_none() && !self.make_sealer() {
            return 0;
        }
        if self
            .sealer
            .as_ref()
            .is_some_and(|sealer| sealer.open_object().is_none())
        {
            // No object open (the first unit, or a key back after none):
            // start from the current picture group, which holds this unit.
            return self.replay(track, outbox);
        }
        let (kept, dropped) = self.seal_one(&unit, track, outbox);
        if dropped {
            // The open object was given up as it grew (the outage folder is
            // full): start again from the picture group.
            return self.replay(track, outbox).max(kept);
        }
        kept
    }

    fn remember_picture(&mut self, unit: &MediaUnit) {
        if unit.keyframe() {
            self.gop.clear();
            self.gop_bytes = 0;
            self.gop_dropped = false;
        } else if unit.discontinuity() {
            self.gop.clear();
            self.gop_bytes = 0;
            self.gop_dropped = true;
            return;
        }
        self.remember(unit);
    }

    fn remember_sound(&mut self, unit: &MediaUnit) {
        if !self.gop.is_empty() {
            self.remember(unit);
        }
    }

    fn remember(&mut self, unit: &MediaUnit) {
        if self.gop_dropped {
            return;
        }
        let first_us = self.gop.first().map_or(unit.time_us, |u| u.time_us);
        self.gop_bytes = self.gop_bytes.saturating_add(unit.data.len());
        if self.gop_bytes > GOP_MAX_BYTES || unit.time_us.saturating_sub(first_us) > GOP_MAX_US {
            self.gop.clear();
            self.gop_bytes = 0;
            self.gop_dropped = true;
            return;
        }
        self.gop.push(unit.clone());
    }

    fn make_sealer(&mut self) -> bool {
        let (Some(key), Some(prefix)) = (self.key().cloned(), self.prefix.clone()) else {
            return false;
        };
        let mut settings = MinuteSettings::new(prefix, self.epoch, self.spec.codec);
        settings.chunk_bytes = self.spec.chunk_bytes;
        match MinuteSealer::new(settings, key, self.sound.clone(), os_random()) {
            Ok(sealer) => {
                self.sealer = Some(sealer);
                true
            }
            Err(error) => {
                if !self.unusable {
                    tracing::warn!(camera = %self.camera_id, %error, "cloud backup: this camera's footage cannot be sealed");
                }
                self.unusable = true;
                false
            }
        }
    }

    /// Seals one unit into the open object; returns the newest unit number
    /// kept, and whether the open object was given up (then abandoned).
    fn seal_one(&mut self, unit: &MediaUnit, track: u32, outbox: &mut Outbox) -> (u64, bool) {
        let key = self.key().cloned();
        let prefix = self.prefix.clone();
        let Some(sealer) = self.sealer.as_mut() else {
            return (0, false);
        };
        if let Some(key) = key {
            if sealer.key().public() != key.public() {
                let notice = key_changed(sealer.key(), &key);
                tracing::info!(camera = %self.camera_id, "cloud backup: {notice}");
                self.notice = Some(notice);
                sealer.set_key(key);
            }
        }
        if let Some(prefix) = prefix {
            sealer.set_object_prefix(&prefix);
        }
        if let Err(error) = sealer.push(unit) {
            tracing::debug!(camera = %self.camera_id, %error, "cloud backup: an object was cut short");
        }
        let parts = sealer.take_parts();
        let open = sealer.open_object();
        let (kept, dropped) = store(parts, unit.time_us, track, outbox, open);
        if dropped {
            sealer.abandon();
        }
        (kept, dropped)
    }

    /// A new object from the current picture group (the open one, if any,
    /// is abandoned first).
    fn replay(&mut self, track: u32, outbox: &mut Outbox) -> u64 {
        if let Some(sealer) = self.sealer.as_mut() {
            sealer.abandon();
        }
        let units = self.gop.clone();
        let mut newest = 0;
        for unit in &units {
            let (kept, dropped) = self.seal_one(unit, track, outbox);
            newest = newest.max(kept);
            if dropped {
                // Not even the picture group fits: the rest of it is not
                // kept, and the next keyframe starts again (rather than
                // every later picture sealing the whole group once more).
                self.gop.clear();
                self.gop_bytes = 0;
                self.gop_dropped = true;
                break;
            }
        }
        newest
    }

    /// Ends the open object properly; returns the newest unit number kept.
    fn finish(&mut self, track: u32, outbox: &mut Outbox) -> u64 {
        let Some(sealer) = self.sealer.as_mut() else {
            return 0;
        };
        if sealer.open_object().is_none() {
            return 0;
        }
        if let Err(error) = sealer.finish() {
            tracing::debug!(camera = %self.camera_id, %error, "cloud backup: an object was cut short");
        }
        let parts = sealer.take_parts();
        store(parts, now_us(), track, outbox, None).0
    }

    /// An event clip ended: the open object is finished now (its last chunk
    /// and manifest sent, not held until the next clip), and the next object
    /// starts at the next keyframe. The current picture group is not kept:
    /// the next clip brings its own.
    pub(crate) fn end_clip(&mut self, track: u32, outbox: &mut Outbox) -> u64 {
        if self.stopped {
            return 0;
        }
        let kept = self.finish(track, outbox);
        self.gop.clear();
        self.gop_bytes = 0;
        self.gop_dropped = true;
        kept
    }

    /// The backup stops or the track goes: the open object is finished, and
    /// nothing more is sealed.
    pub(crate) fn stop(&mut self, track: u32, outbox: &mut Outbox) -> u64 {
        // Sealed to the key it started under (a key lost meanwhile already
        // finished it).
        let kept = self.finish(track, outbox);
        self.stopped = true;
        self.gop.clear();
        kept
    }

    /// The track opened in a session with `key`, its objects named under
    /// `prefix`: if the open object was given up, a new one starts from the
    /// picture group, sealed to `key`.
    fn opened(
        &mut self,
        key: CustomerSealKey,
        prefix: &str,
        given_up: &[u32],
        track: u32,
        outbox: &mut Outbox,
    ) -> u64 {
        self.open_key = Some(key);
        self.set_prefix(prefix);
        let restart = self
            .sealer
            .as_ref()
            .and_then(MinuteSealer::open_object)
            .is_some_and(|open| given_up.contains(&open));
        if restart && !self.stopped && self.key().is_some() {
            return self.replay(track, outbox);
        }
        0
    }
}

/// Keeps a sealer's parts as units of `track` (the start at the time of
/// the keyframe it names, the rest at `time_us`). Returns the newest unit
/// number kept, and whether a piece of `open` (the object being sealed) was
/// not kept: it was given up.
fn store(
    parts: Vec<SealedPart>,
    time_us: i64,
    track: u32,
    outbox: &mut Outbox,
    open: Option<u32>,
) -> (u64, bool) {
    let mut newest = 0;
    let mut dropped = false;
    for part in parts {
        let object = part_object(&part);
        let seq = piece_of(part)
            .and_then(|piece| piece.to_unit(track, 0, time_us).ok())
            .map_or(0, |unit| outbox.push(unit));
        if seq == 0 {
            dropped |= open == Some(object);
        }
        newest = newest.max(seq);
    }
    (newest, dropped)
}

fn part_object(part: &SealedPart) -> u32 {
    match part {
        SealedPart::Start { object, .. }
        | SealedPart::Chunk { object, .. }
        | SealedPart::Manifest { object, .. } => *object,
    }
}

/// A sealer's part as the protocol carries it.
fn piece_of(part: SealedPart) -> Option<SealedPiece> {
    Some(match part {
        SealedPart::Start {
            object,
            object_key,
            header,
        } => SealedPiece::Start {
            object,
            object_key,
            header,
        },
        SealedPart::Chunk {
            object,
            index,
            last,
            bytes,
        } => SealedPiece::Chunk {
            object,
            index: u32::try_from(index).ok()?,
            last,
            ciphertext: bytes,
        },
        SealedPart::Manifest { object, manifest } => SealedPiece::Manifest {
            object,
            manifest: SealedManifest {
                start_us: manifest.start_us,
                end_us: manifest.end_us,
                frames: manifest.frames,
                codec: manifest.codec,
                width: manifest.width,
                height: manifest.height,
                sound: manifest.sound,
                chunks: manifest.chunks,
                complete: manifest.complete,
            },
        },
    })
}

/// The newest ticket's keys for every live sealed track.
pub(crate) fn learn_keys(shared: &Shared, claims: &Ticket) {
    *lock(&shared.claims) = Some(claims.clone());
    let tracks: Vec<Arc<TrackState>> = lock(&shared.tracks).values().cloned().collect();
    for track in tracks {
        if let Some(seal) = &track.seal {
            lock(seal).set_latest(key_in(claims, &track.camera_id, shared.config.seal_keys));
        }
    }
}

/// Whether a renewed ticket names another valid key for a sealed track open
/// in this session: the ingest keeps the key a track opened with, so it must
/// open again (a new session) before objects sealed to the new key are sent.
pub(crate) fn key_moved(track: &TrackState, renewed: &Ticket) -> bool {
    if track.kind != TrackKind::Sealed {
        return false;
    }
    // Any key: whether it is accepted is decided when the track opens again.
    let Ok(new) = key_in(renewed, &track.camera_id, SealKeyPolicy::portal_ticket()) else {
        return false;
    };
    lock(&track.opened_key)
        .as_ref()
        .is_some_and(|opened| opened.public() != new.public())
}

/// A sealed track was opened: check where its objects go, give up what
/// cannot go there (module docs) and let the sealer start again if its
/// object was among them. An error is why the track cannot be used.
pub(crate) fn on_opened(
    shared: &Shared,
    track: &TrackState,
    opened: &TrackOpened,
) -> Result<(), &'static str> {
    let prefix = match opened.object_prefix.as_deref() {
        Some(prefix) if usable_prefix(prefix) => prefix,
        Some(_) => return Err(BAD_PREFIX),
        // An ingest that knows sealed tracks always names the place.
        None => return Err(NEEDS_UPDATE),
    };
    let Some(key) = lock(&track.opened_key).clone() else {
        return Err(NO_KEY);
    };
    let durable = SeqRanges::from_wire(&opened.durable);
    let mut seal = track.seal.as_ref().map(lock);
    let mut outbox = lock(&track.outbox);
    outbox.confirmed(&durable);
    let undeliverable = outbox.undeliverable(&durable, key.public(), prefix);
    let mut given_up = Vec::new();
    for (object, why) in undeliverable {
        let what = match why {
            Undeliverable::HeldElsewhere => "held by another backup server (moved)",
            Undeliverable::OtherKey => "sealed to a key that was replaced",
            Undeliverable::OtherPrefix => "named for another place",
        };
        tracing::warn!(camera = %track.camera_id, object, "cloud backup: footage given up: {what}");
        // No reason of the protocol fits; the ingest acts on the unit numbers.
        outbox.give_up_object(object, GapReason::Unknown);
        given_up.push(object);
    }
    outbox.connected();
    let mut newest = 0;
    if let Some(seal) = seal.as_mut() {
        newest = seal.opened(key, prefix, &given_up, track.number, &mut outbox);
    }
    drop(outbox);
    drop(seal);
    if newest > 0 {
        track.pushed.send_replace(newest);
    }
    remember_prefix(shared, &track.camera_id, prefix);
    Ok(())
}

/// Whether a refusal of a sealed track means the ingest does not take
/// sealed tracks at all (one that does refuses them otherwise).
pub(crate) fn refusal_needs_update(code: TrackRefusal) -> bool {
    matches!(code, TrackRefusal::UnsupportedCodec | TrackRefusal::Unknown)
}

/// The file in the outage folder that remembers each camera's object prefix
/// (`{"<camera>": "<prefix>"}`), so footage sealed during an outage after a
/// restart is named where the ingest will take it.
pub const PREFIXES_FILE: &str = "object-prefixes.json";

/// Each camera's last object prefix, from the outage folder.
pub(crate) fn read_prefixes(
    dir: Option<&std::path::Path>,
) -> std::collections::BTreeMap<String, String> {
    dir.and_then(|dir| std::fs::read(dir.join(PREFIXES_FILE)).ok())
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .map(|prefixes: std::collections::BTreeMap<String, String>| {
            prefixes
                .into_iter()
                .filter(|(_, prefix)| usable_prefix(prefix))
                .collect()
        })
        .unwrap_or_default()
}

fn remember_prefix(shared: &Shared, camera_id: &str, prefix: &str) {
    let mut prefixes = lock(&shared.prefixes);
    if prefixes.get(camera_id).map(String::as_str) == Some(prefix) {
        return;
    }
    prefixes.insert(camera_id.to_owned(), prefix.to_owned());
    let Some(dir) = &shared.config.outage_dir else {
        return;
    };
    let written = serde_json::to_vec(&*prefixes)
        .map_err(std::io::Error::other)
        .and_then(|json| {
            std::fs::create_dir_all(dir)?;
            std::fs::write(dir.join(PREFIXES_FILE), json)
        });
    if let Err(error) = written {
        tracing::warn!(%error, "cloud backup: the outage folder cannot be written");
    }
}

/// One camera's sealed track. Push its units as they arrive; dropping it
/// finishes the object being sealed and sends what is left, then forgets
/// the track.
pub struct SealedTrack {
    pub(crate) state: Arc<TrackState>,
    pub(crate) shared: Arc<Shared>,
}

impl SealedTrack {
    /// One unit as the camera sent it: video (Annex-B, parameter sets before
    /// keyframes; KEYFRAME and DISCONTINUITY flags), or a raw AAC frame of
    /// its sound when the track declared sound. Never blocks on the network.
    pub fn push(&self, unit: MediaUnit) {
        let Some(seal) = &self.state.seal else {
            return;
        };
        let newest = {
            let mut seal = lock(seal);
            let mut outbox = lock(&self.state.outbox);
            seal.push(unit, self.state.number, &mut outbox)
        };
        if newest > 0 {
            self.state.pushed.send_replace(newest);
        }
    }

    /// An event clip ended (the camera is backed up as event clips): the
    /// object being sealed is finished now, so all of the clip is sent
    /// without waiting for the next one. The next clip starts a new object at
    /// its first keyframe; pictures before one are dropped.
    pub fn end_clip(&self) {
        let Some(seal) = &self.state.seal else {
            return;
        };
        let newest = {
            let mut seal = lock(seal);
            let mut outbox = lock(&self.state.outbox);
            seal.end_clip(self.state.number, &mut outbox)
        };
        if newest > 0 {
            self.state.pushed.send_replace(newest);
        }
    }

    /// Time of the camera left out on purpose (between event clips, µs on
    /// the units' clock): reported to the ingest as a `Gap` that names no
    /// unit numbers, so it gives up nothing.
    pub fn left_out(&self, from_time_us: i64, to_time_us: i64) {
        lock(&self.state.outbox).left_out(from_time_us, to_time_us, GapReason::BetweenEvents);
    }

    /// The sound's AAC format (or none). A change starts a new object at the
    /// next keyframe. Ignored when the track declared no sound.
    pub fn set_sound(&self, sound: Option<AudioConfig>) {
        if let Some(seal) = &self.state.seal {
            lock(seal).set_sound(sound);
        }
    }

    /// The picture rate measured now, declared the next time the track opens.
    pub fn set_fps(&self, fps: f64) {
        self.update(|spec| spec.fps = fps);
    }

    /// A new picture size (same codec), declared the next time the track opens.
    pub fn set_size(&self, width: u32, height: u32) {
        self.update(|spec| {
            spec.width = width;
            spec.height = height;
        });
    }

    fn update(&self, change: impl FnOnce(&mut SealedTrackSpec)) {
        let Some(seal) = &self.state.seal else {
            return;
        };
        let format = {
            let mut seal = lock(seal);
            change(seal.spec_mut());
            seal.spec_mut().format()
        };
        *lock(&self.state.format) = format;
    }

    pub fn camera_id(&self) -> &str {
        &self.state.camera_id
    }

    /// Why this camera is not backed up, if it is not: no valid key, or the
    /// ingest does not take the track.
    pub fn refusal(&self) -> Option<String> {
        self.state.refusal()
    }

    /// Refused for being over its plan's limits (a smaller stream may fit).
    pub fn over_plan(&self) -> bool {
        self.state.over_plan()
    }

    /// Something to show beside the track (a key change), if anything.
    pub fn notice(&self) -> Option<String> {
        self.state
            .seal
            .as_ref()
            .and_then(|seal| lock(seal).notice())
    }
}

impl Drop for SealedTrack {
    fn drop(&mut self) {
        let mut empty = true;
        if let Some(seal) = &self.state.seal {
            let mut seal = lock(seal);
            let mut outbox = lock(&self.state.outbox);
            let newest = seal.stop(self.state.number, &mut outbox);
            empty = outbox.counts().units == 0;
            drop(outbox);
            drop(seal);
            if newest > 0 {
                self.state.pushed.send_replace(newest);
            }
        }
        if empty {
            lock(&self.shared.tracks).remove(&self.state.number);
        } else {
            // Sent, then forgotten, like what a previous run left.
            self.state.draining.store(true, Ordering::Release);
        }
        self.shared.tracks_changed.notify_one();
    }
}

#[cfg(test)]
mod tests;
