//! The recorder's side of NeuroWatch Cloud Backup.
//!
//! The backend registers a [`SealedTrack`] per backed-up camera and pushes
//! the camera's units as they arrive; the track seals them on the recorder
//! ([`sealed`]: fragmented MP4 in NWSEAL2 objects, to the customer's key
//! from the portal's ticket). This crate numbers the sealed pieces, keeps
//! them until the ingest confirms them ([`outbox`]), streams them over QUIC
//! (or TLS over TCP where UDP is blocked), reconnects with live units first
//! and the backlog after, renews the portal's ticket and reports [`Status`].
//! Sessions speak protocol 2; footage is never sent unsealed, and an ingest
//! that does not take sealed tracks gets nothing ([`NEEDS_UPDATE`]).
//!
//! [`fmp4`] writes a backed-up minute as a fragmented MP4, a piece at a time;
//! [`minute`] cuts a camera's units into such minutes and seals them as they
//! grow.
pub mod fmp4;
pub mod minute;
pub mod outbox;
pub mod sealed;
mod session;
pub mod transport;

use ed25519_dalek::SigningKey;
use nw_backup_protocol::{
    frame::{MediaKind, MediaUnit},
    messages::{TrackFormat, TrackKind, TrackRefusal},
    seal::CustomerSealKey,
    ticket::Ticket,
};
use outbox::{Budget, Outbox};
use sealed::SealState;
use serde::Serialize;
use std::{
    collections::BTreeMap,
    future::Future,
    path::PathBuf,
    pin::Pin,
    sync::{
        atomic::{AtomicBool, AtomicU32, Ordering},
        Arc, Mutex,
    },
    time::{SystemTime, UNIX_EPOCH},
};

pub use nw_backup_protocol::seal::SealKeyPolicy;
pub use sealed::{SealedTrack, SealedTrackSpec, NEEDS_UPDATE, NOT_APPROVED, NO_KEY};
use tokio::{
    sync::{watch, Notify},
    task::JoinHandle,
};

pub use transport::tls_config;

/// Where to back up, from the portal: a ticket and the ingest it is for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Assignment {
    pub ticket: String,
    /// The ingest's TLS name (its certificate's).
    pub server_name: String,
    /// `host:port` for QUIC, and for TLS over TCP.
    pub quic: Option<String>,
    pub tcp: Option<String>,
    /// The ingest's catalog key (hex): it must prove it holds it. `None`:
    /// its TLS certificate alone identifies it.
    pub instance_key: Option<String>,
}

pub type AssignFuture<'a> = Pin<Box<dyn Future<Output = Result<Assignment, String>> + Send + 'a>>;

/// Asks the portal for an [`Assignment`] (a fresh ticket each time).
pub trait Assigner: Send + Sync + 'static {
    fn assign(&self) -> AssignFuture<'_>;
}

pub struct Config {
    /// The recorder's cloud identity key (tickets name its public half).
    pub node_key: SigningKey,
    /// The recorder's version, for the ingest's logs.
    pub recorder: String,
    pub tls: Arc<rustls::ClientConfig>,
    /// Which keys of the portal's tickets footage may be sealed to.
    pub seal_keys: SealKeyPolicy,
    /// The outage folder; `None` keeps unconfirmed units in memory only.
    pub outage_dir: Option<PathBuf>,
    pub memory_bytes_per_track: usize,
    pub disk_bytes_per_track: u64,
}

/// How the backup is doing, for the app and the portal.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Status {
    /// "connecting", "connected" or "retrying".
    pub state: &'static str,
    pub ingest: Option<String>,
    /// "quic" or "tcp".
    pub transport: Option<&'static str>,
    /// Why it is not connected, in plain words.
    pub problem: Option<String>,
    pub tracks: Vec<TrackStatus>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct TrackStatus {
    pub camera_id: String,
    pub kind: TrackKind,
    /// Why this track is not backed up (no valid key, over the plan, no
    /// plan, a backup server that needs an update…).
    pub refused: Option<String>,
    /// Something to know about the track (a backup key change).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub notice: Option<String>,
    /// What a previous run (or a camera no longer backed up) left to send.
    pub leftover: bool,
    pub unconfirmed_units: usize,
    pub memory_bytes: usize,
    pub disk_bytes: u64,
    /// How far the confirmed footage is behind now (0 when nothing waits).
    pub behind_ms: i64,
}

/// A track a previous run left in the outage folder that was deleted unsent
/// (footage of a version that sent it unsealed: it is never sent now).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscardedTrack {
    /// Its camera (unknown when its description was missing).
    pub camera_id: Option<String>,
    pub kind: Option<TrackKind>,
    pub deleted: outbox::Deleted,
}

pub(crate) struct TrackState {
    pub number: u32,
    pub camera_id: String,
    pub kind: TrackKind,
    pub format: Mutex<TrackFormat>,
    pub outbox: Mutex<Outbox>,
    /// Bumped on every push: wakes the senders.
    pub pushed: watch::Sender<u64>,
    /// Why the ingest (or this recorder) does not open this track (no code:
    /// decided here).
    pub refused: Mutex<Option<(Option<TrackRefusal>, String)>>,
    /// Left in the outage folder by a previous run: sent, then forgotten.
    pub recovered: bool,
    /// A live sealed track's sealing (none for other tracks, and for sealed
    /// tracks a previous run left).
    pub seal: Option<Mutex<SealState>>,
    /// The customer key a sealed track was opened with in this session: the
    /// ingest checks objects against it.
    pub opened_key: Mutex<Option<CustomerSealKey>>,
    /// Its [`SealedTrack`] was dropped with units left: sent, then forgotten.
    pub draining: AtomicBool,
}

impl TrackState {
    fn new(
        number: u32,
        camera_id: &str,
        kind: TrackKind,
        format: TrackFormat,
        outbox: Outbox,
        recovered: bool,
        seal: Option<SealState>,
    ) -> Self {
        Self {
            number,
            camera_id: camera_id.to_owned(),
            kind,
            format: Mutex::new(format),
            outbox: Mutex::new(outbox),
            pushed: watch::channel(0).0,
            refused: Mutex::new(None),
            recovered,
            seal: seal.map(Mutex::new),
            opened_key: Mutex::new(None),
            draining: AtomicBool::new(false),
        }
    }

    /// Only sent until empty, then forgotten (no one pushes to it).
    pub(crate) fn leftover(&self) -> bool {
        self.recovered || self.draining.load(Ordering::Acquire)
    }

    /// Why this track is not backed up, if it is not: no valid key first
    /// (the one thing the customer must do), then what the ingest said.
    pub(crate) fn refusal(&self) -> Option<String> {
        let key_problem = self
            .seal
            .as_ref()
            .and_then(|seal| lock(seal).problem())
            .map(str::to_owned);
        key_problem.or_else(|| lock(&self.refused).as_ref().map(|(_, why)| why.clone()))
    }

    /// Refused for being over its plan's limits (a smaller stream may fit).
    pub(crate) fn over_plan(&self) -> bool {
        matches!(
            lock(&self.refused).as_ref(),
            Some((
                Some(
                    TrackRefusal::OverResolution
                        | TrackRefusal::OverFrameRate
                        | TrackRefusal::OverBitrate
                ),
                _
            ))
        )
    }
}

/// How a track's units travel, by its kind (`None`: a kind this recorder
/// cannot send).
fn media_of(kind: TrackKind) -> Option<MediaKind> {
    match kind {
        TrackKind::Video => Some(MediaKind::Video),
        TrackKind::Audio => Some(MediaKind::Audio),
        TrackKind::Sealed => Some(MediaKind::Sealed),
        TrackKind::Unknown => None,
    }
}

/// A track's description in the outage folder (`<epoch>.track.json`).
#[derive(Serialize, serde::Deserialize)]
struct Description {
    camera_id: String,
    kind: TrackKind,
    format: TrackFormat,
}

pub(crate) struct Shared {
    pub config: Config,
    pub tracks: Mutex<BTreeMap<u32, Arc<TrackState>>>,
    pub tracks_changed: Notify,
    pub status: Mutex<Status>,
    pub stopping: watch::Sender<bool>,
    next_track: AtomicU32,
    /// The newest ticket's claims (each camera's backup key).
    pub claims: Mutex<Option<Ticket>>,
    /// Each camera's object prefix, from the last ingest that opened its
    /// sealed track (kept in the outage folder across restarts).
    pub prefixes: Mutex<BTreeMap<String, String>>,
    /// Unsealed footage of an earlier version deleted at start, not yet
    /// reported to the ingest as a gap (by camera).
    pub discarded: Mutex<Vec<DiscardedTrack>>,
}

pub struct Backup {
    shared: Arc<Shared>,
    task: Mutex<Option<JoinHandle<()>>>,
    /// What [`recover`] deleted unsent at start.
    discarded: Vec<DiscardedTrack>,
}

impl Backup {
    /// Start backing up (inside a Tokio runtime). Cameras are added with
    /// [`Backup::sealed_track`].
    ///
    /// Sealed tracks a previous run left in the outage folder are sent
    /// first. Anything else found there (footage of an earlier version,
    /// which sent it unsealed) is deleted unsent, never mixed in; see
    /// [`Backup::discarded`].
    pub fn start(config: Config, assigner: Arc<dyn Assigner>) -> Self {
        let (stopping, _) = watch::channel(false);
        let prefixes = sealed::read_prefixes(config.outage_dir.as_deref());
        let shared = Arc::new(Shared {
            config,
            tracks: Mutex::new(BTreeMap::new()),
            tracks_changed: Notify::new(),
            status: Mutex::new(Status {
                state: "connecting",
                ingest: None,
                transport: None,
                problem: None,
                tracks: Vec::new(),
            }),
            stopping,
            next_track: AtomicU32::new(1),
            claims: Mutex::new(None),
            prefixes: Mutex::new(prefixes),
            discarded: Mutex::new(Vec::new()),
        });
        let discarded = recover(&shared);
        lock(&shared.discarded).clone_from(&discarded);
        let task = tokio::spawn(session::run(shared.clone(), assigner));
        Self {
            shared,
            task: Mutex::new(Some(task)),
            discarded,
        }
    }

    /// Back up a camera: its video, and its sound when `spec.sound` (the
    /// plan must allow it), sealed on this recorder to the key the portal's
    /// ticket names for the camera (a new epoch: numbering starts again).
    /// Dropping the [`SealedTrack`] stops it.
    pub fn sealed_track(&self, camera_id: &str, spec: SealedTrackSpec) -> SealedTrack {
        let epoch = random_epoch();
        let latest = lock(&self.shared.claims)
            .as_ref()
            .map(|claims| sealed::key_in(claims, camera_id, self.shared.config.seal_keys));
        let prefix = lock(&self.shared.prefixes).get(camera_id).cloned();
        let format = spec.format();
        let seal = SealState::new(camera_id, epoch, spec, prefix, latest);
        let state = self.add_track(
            camera_id,
            TrackKind::Sealed,
            format,
            MediaKind::Sealed,
            epoch,
            Some(seal),
        );
        SealedTrack {
            state,
            shared: self.shared.clone(),
        }
    }

    /// A track of already prepared units (a new epoch: numbering starts
    /// again); the recorder backs cameras up with [`Backup::sealed_track`].
    /// A [`TrackKind::Sealed`] track takes only sealed pieces
    /// ([`SealedPiece`](nw_backup_protocol::frame::SealedPiece) units).
    /// Dropping the [`Track`] stops it.
    pub fn track(&self, camera_id: &str, kind: TrackKind, format: TrackFormat) -> Track {
        let media = media_of(kind);
        let state = self.add_track(
            camera_id,
            kind,
            format,
            media.unwrap_or(MediaKind::Video),
            random_epoch(),
            None,
        );
        if media.is_none() {
            *lock(&state.refused) = Some((
                Some(TrackRefusal::UnsupportedCodec),
                "This kind of track cannot be backed up.".into(),
            ));
        }
        Track {
            state,
            shared: self.shared.clone(),
        }
    }

    fn add_track(
        &self,
        camera_id: &str,
        kind: TrackKind,
        format: TrackFormat,
        media: MediaKind,
        epoch: u64,
        seal: Option<SealState>,
    ) -> Arc<TrackState> {
        let number = self.shared.next_track.fetch_add(1, Ordering::Relaxed);
        let budget = Budget {
            memory_bytes: self.shared.config.memory_bytes_per_track,
            disk_bytes: self.shared.config.disk_bytes_per_track,
            dir: self.shared.config.outage_dir.clone(),
        };
        if let Some(dir) = &self.shared.config.outage_dir {
            let description = Description {
                camera_id: camera_id.to_owned(),
                kind,
                format: format.clone(),
            };
            let written = std::fs::create_dir_all(dir).and_then(|()| {
                std::fs::write(
                    dir.join(outbox::description_name(epoch)),
                    serde_json::to_vec(&description).unwrap_or_default(),
                )
            });
            if let Err(error) = written {
                tracing::warn!(%error, "cloud backup: the outage folder cannot be written");
            }
        }
        let state = Arc::new(TrackState::new(
            number,
            camera_id,
            kind,
            format,
            Outbox::new(media, epoch, budget),
            false,
            seal,
        ));
        lock(&self.shared.tracks).insert(number, state.clone());
        self.shared.tracks_changed.notify_one();
        state
    }

    /// What was found in the outage folder at start and deleted unsent:
    /// footage an earlier version kept unsealed (it is never sent now). Each
    /// camera's is also reported to the ingest as a gap once its sealed
    /// track opens.
    pub fn discarded(&self) -> &[DiscardedTrack] {
        &self.discarded
    }

    pub fn status(&self) -> Status {
        let mut status = lock(&self.shared.status).clone();
        let now = now_us();
        status.tracks = lock(&self.shared.tracks)
            .values()
            .map(|track| {
                let counts = lock(&track.outbox).counts();
                TrackStatus {
                    camera_id: track.camera_id.clone(),
                    kind: track.kind,
                    refused: track.refusal(),
                    notice: track.seal.as_ref().and_then(|seal| lock(seal).notice()),
                    leftover: track.leftover(),
                    unconfirmed_units: counts.units,
                    memory_bytes: counts.memory_bytes,
                    disk_bytes: counts.disk_bytes,
                    behind_ms: counts
                        .oldest_us
                        .map_or(0, |oldest| ((now - oldest) / 1000).max(0)),
                }
            })
            .collect();
        status
    }

    /// Finish the objects being sealed, say goodbye to the ingest and stop.
    /// What is unconfirmed stays in the outage folder; the next start sends
    /// it. Nothing more is sealed afterwards.
    pub async fn stop(&self) {
        let tracks: Vec<Arc<TrackState>> = lock(&self.shared.tracks).values().cloned().collect();
        for track in tracks {
            let Some(seal) = &track.seal else { continue };
            let newest = {
                let mut seal = lock(seal);
                let mut outbox = lock(&track.outbox);
                seal.stop(track.number, &mut outbox)
            };
            if newest > 0 {
                track.pushed.send_replace(newest);
            }
        }
        let _ = self.shared.stopping.send(true);
        let task = lock(&self.task).take();
        if let Some(task) = task {
            let _ = tokio::time::timeout(std::time::Duration::from_secs(5), task).await;
        }
        for track in lock(&self.shared.tracks).values() {
            lock(&track.outbox).persist();
        }
    }
}

/// One backed-up track. Push its units as they arrive.
pub struct Track {
    state: Arc<TrackState>,
    shared: Arc<Shared>,
}

impl Track {
    /// One unit as the camera sent it (video: Annex-B with parameter sets
    /// before keyframes). Its number and track are set here. Never blocks on
    /// the network: call it from the thread that receives the camera's units.
    pub fn push(&self, mut unit: MediaUnit) {
        unit.track = self.state.number;
        let seq = lock(&self.state.outbox).push(unit);
        if seq > 0 {
            self.state.pushed.send_replace(seq);
        }
    }

    /// The track's format changed (e.g. a new camera resolution).
    pub fn set_format(&self, format: TrackFormat) {
        *lock(&self.state.format) = format;
    }

    pub fn camera_id(&self) -> &str {
        &self.state.camera_id
    }

    /// Why the ingest does not take this track, if it does not.
    pub fn refusal(&self) -> Option<String> {
        self.state.refusal()
    }

    /// Refused for being over its plan's limits (a smaller stream may fit).
    pub fn over_plan(&self) -> bool {
        self.state.over_plan()
    }
}

impl Drop for Track {
    fn drop(&mut self) {
        lock(&self.shared.tracks).remove(&self.state.number);
        self.shared.tracks_changed.notify_one();
    }
}

/// The outage folder holds at most this many tracks' disk budgets in all:
/// tracks of removed cameras and of earlier runs must not fill the disk.
const OUTAGE_FOLDER_TRACKS: u64 = 8;

/// Removes whole tracks (every file named after one epoch), least recently
/// written first, until the folder's own files fit in `max_bytes`. Files it
/// did not write, links and folders are never touched.
fn trim_outage_folder(dir: &std::path::Path, max_bytes: u64) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let mut tracks: std::collections::HashMap<
        String,
        (std::time::SystemTime, u64, Vec<std::path::PathBuf>),
    > = std::collections::HashMap::new();
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        let Some(epoch) = name.get(..16).filter(|e| {
            e.bytes().all(|b| b.is_ascii_hexdigit())
                && (name[16..].starts_with('-') || name[16..].starts_with('.'))
        }) else {
            continue;
        };
        // `DirEntry::metadata` does not follow links.
        let Ok(meta) = entry.metadata() else { continue };
        if !meta.is_file() {
            continue;
        }
        let modified = meta.modified().unwrap_or(std::time::UNIX_EPOCH);
        let track =
            tracks
                .entry(epoch.to_owned())
                .or_insert((std::time::UNIX_EPOCH, 0, Vec::new()));
        track.0 = track.0.max(modified);
        track.1 = track.1.saturating_add(meta.len());
        track.2.push(entry.path());
    }
    let mut total: u64 = tracks.values().map(|t| t.1).fold(0, u64::saturating_add);
    let mut oldest_first: Vec<_> = tracks.into_values().collect();
    oldest_first.sort_by_key(|t| t.0);
    for (_, bytes, files) in oldest_first {
        if total <= max_bytes {
            break;
        }
        tracing::warn!(
            bytes,
            "cloud backup: the outage folder is full; dropping its oldest track"
        );
        for file in files {
            let _ = std::fs::remove_file(file);
        }
        total = total.saturating_sub(bytes);
    }
}

/// The epoch a file of the outage folder belongs to, if it is one of a
/// track's (`<epoch>-<n>.spill`, `<epoch>.kept.json`, `<epoch>.track.json`).
fn track_file_epoch(name: &str) -> Option<u64> {
    let epoch = name.get(..16)?;
    let rest = name.get(16..)?;
    let ours = rest == ".kept.json"
        || rest == ".track.json"
        || rest
            .strip_prefix('-')
            .and_then(|r| r.strip_suffix(".spill"))
            .is_some_and(|n| n.parse::<u32>().is_ok());
    if !ours || !epoch.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    u64::from_str_radix(epoch, 16).ok()
}

/// Tracks a previous run left in the outage folder: sealed ones as backlog.
/// Anything else (an earlier version's unsealed footage, or files whose
/// description is gone) is deleted unsent and returned.
fn recover(shared: &Shared) -> Vec<DiscardedTrack> {
    let mut discarded = Vec::new();
    let Some(dir) = shared.config.outage_dir.clone() else {
        return discarded;
    };
    trim_outage_folder(
        &dir,
        shared
            .config
            .disk_bytes_per_track
            .saturating_mul(OUTAGE_FOLDER_TRACKS),
    );
    let Ok(entries) = std::fs::read_dir(&dir) else {
        return discarded;
    };
    let mut epochs = std::collections::BTreeSet::new();
    for entry in entries.flatten() {
        // `DirEntry::file_type` does not follow links.
        if !entry.file_type().is_ok_and(|t| t.is_file()) {
            continue;
        }
        if let Some(epoch) = track_file_epoch(&entry.file_name().to_string_lossy()) {
            epochs.insert(epoch);
        }
    }
    for epoch in epochs {
        let description: Option<Description> =
            std::fs::read(dir.join(outbox::description_name(epoch)))
                .ok()
                .and_then(|bytes| serde_json::from_slice(&bytes).ok());
        let description = match description {
            Some(description) if description.kind == TrackKind::Sealed => description,
            other => {
                // Never sent unsealed, never mixed with sealed footage.
                let deleted = outbox::delete_track_files(&dir, epoch);
                let (camera_id, kind) = match other {
                    Some(d) => (Some(d.camera_id), Some(d.kind)),
                    None => (None, None),
                };
                if deleted.units > 0 {
                    tracing::warn!(camera = ?camera_id, units = deleted.units, "cloud backup: footage an earlier version kept unsealed was deleted unsent");
                    discarded.push(DiscardedTrack {
                        camera_id,
                        kind,
                        deleted,
                    });
                }
                continue;
            }
        };
        let budget = Budget {
            memory_bytes: shared.config.memory_bytes_per_track,
            disk_bytes: shared.config.disk_bytes_per_track,
            dir: Some(dir.clone()),
        };
        let mut outbox = match Outbox::recover(MediaKind::Sealed, epoch, budget) {
            Ok(outbox) => outbox,
            Err(error) => {
                tracing::warn!(%error, "cloud backup: an outage file could not be read");
                continue;
            }
        };
        if outbox.foreign_units() > 0 {
            tracing::warn!(camera = %description.camera_id, units = outbox.foreign_units(), "cloud backup: units of a sealed track that are not sealed pieces were left out");
        }
        if outbox.counts().units == 0 {
            outbox.discard();
            continue;
        }
        tracing::info!(camera = %description.camera_id, units = outbox.counts().units, "cloud backup: sending what the last run left");
        let number = shared.next_track.fetch_add(1, Ordering::Relaxed);
        let state = Arc::new(TrackState::new(
            number,
            &description.camera_id,
            description.kind,
            description.format,
            outbox,
            true,
            None,
        ));
        lock(&shared.tracks).insert(number, state);
    }
    discarded
}

fn random_epoch() -> u64 {
    let mut bytes = [0u8; 8];
    if getrandom::getrandom(&mut bytes).is_err() {
        return now_us() as u64;
    }
    u64::from_le_bytes(bytes)
}

pub(crate) fn now_us() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_micros() as i64)
}

pub(crate) fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_outage_folder_drops_its_oldest_tracks_first() {
        let dir = tempfile::tempdir().unwrap();
        let start = std::time::SystemTime::now() - std::time::Duration::from_secs(3600);
        for (i, epoch) in [1u64, 2, 3, 4].iter().enumerate() {
            for name in [
                format!("{epoch:016x}-0.spill"),
                format!("{epoch:016x}.track.json"),
            ] {
                let path = dir.path().join(name);
                std::fs::write(&path, vec![0u8; 512]).unwrap();
                let file = std::fs::File::options().write(true).open(&path).unwrap();
                file.set_modified(start + std::time::Duration::from_secs(60 * i as u64))
                    .unwrap();
            }
        }
        std::fs::write(dir.path().join("notes.txt"), vec![0u8; 4096]).unwrap();
        trim_outage_folder(dir.path(), 2048);
        let mut left: Vec<String> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        left.sort();
        assert_eq!(
            left,
            [
                "0000000000000003-0.spill",
                "0000000000000003.track.json",
                "0000000000000004-0.spill",
                "0000000000000004.track.json",
                "notes.txt",
            ]
        );
    }
}
