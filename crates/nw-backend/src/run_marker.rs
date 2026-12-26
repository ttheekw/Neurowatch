//! Whether the previous run of the backend shut down cleanly.
//!
//! A run notes its start in `<state>/backend-run.json` and, once a stop was
//! asked for, that it is stopping. A start that finds the previous run's
//! note without "stopping" knows that run ended without being asked to (a
//! power cut, a crash, a forced kill): the "NeuroWatch started" event then
//! says so ([`UNCLEAN_NOTE`]), and the gap in the recordings before it reads
//! "Stopped unexpectedly" instead of "Recorder stopped".
//!
//! Strictly best effort: the read is one small file, the writes happen off
//! the start and stop paths, and every error is ignored (logged at debug).
//! What cannot be told is [`PreviousRun::Unknown`], never "unclean".

use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock, PoisonError};

use serde::{Deserialize, Serialize};

/// Added to the "NeuroWatch started" event after an unclean stop.
pub const UNCLEAN_NOTE: &str =
    "the previous run did not shut down cleanly (power loss, crash or forced stop)";

/// How the previous run ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PreviousRun {
    /// It was asked to stop (or to restart).
    Clean,
    /// It ended without being asked to.
    Unclean,
    /// No note, a note that cannot be read, or a note of a backend that is
    /// still running.
    Unknown,
}

/// The note (`backend-run.json`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Marker {
    pid: u32,
    started_ms: i64,
    #[serde(default)]
    stopping_ms: Option<i64>,
    #[serde(default)]
    boot_id: Option<String>,
}

/// Largest note read (a real one is about 100 bytes).
const MAX_MARKER_BYTES: u64 = 4096;

static PREVIOUS: OnceLock<PreviousRun> = OnceLock::new();
/// This run's start, once it owns the note (another live backend's note is
/// never overwritten).
static OWN_START: OnceLock<i64> = OnceLock::new();
/// A stop was noted: the start's own write (on its thread) is skipped if it
/// comes later.
static STOPPING: AtomicBool = AtomicBool::new(false);
/// One write at a time.
static WRITING: Mutex<()> = Mutex::new(());

fn path_in(dir: &Path) -> PathBuf {
    dir.join("backend-run.json")
}

fn path() -> PathBuf {
    path_in(&crate::logging::state_dir())
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
}

/// This boot of the machine (Linux), so a process id reused after a reboot
/// is not taken for the same process.
fn boot_id() -> Option<String> {
    if !cfg!(target_os = "linux") {
        return None;
    }
    std::fs::read_to_string("/proc/sys/kernel/random/boot_id")
        .ok()
        .map(|id| id.trim().to_owned())
        .filter(|id| !id.is_empty())
}

/// Whether a process with this id is running (Linux only; elsewhere it is
/// never assumed, so an unclean stop is never hidden there).
fn alive(pid: u32) -> bool {
    cfg!(target_os = "linux") && Path::new("/proc").join(pid.to_string()).exists()
}

fn read(path: &Path) -> Option<Marker> {
    let mut bytes = Vec::new();
    std::fs::File::open(path)
        .ok()?
        .take(MAX_MARKER_BYTES)
        .read_to_end(&mut bytes)
        .ok()?;
    serde_json::from_slice(&bytes).ok()
}

/// Write `marker` whole or not at all: a temporary file, flushed to the
/// drive, renamed over the note.
fn write(path: &Path, marker: &Marker) -> std::io::Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let body = serde_json::to_vec(marker).map_err(std::io::Error::other)?;
    let temporary = path.with_extension("json.tmp");
    {
        let mut file = std::fs::File::create(&temporary)?;
        file.write_all(&body)?;
        file.sync_all()?;
    }
    std::fs::rename(&temporary, path)
}

/// The note belongs to another backend that is running now (started by
/// mistake next to this one): not this process, alive, and on this boot.
fn other_instance(
    marker: &Marker,
    own_pid: u32,
    boot_id: Option<&str>,
    alive: &dyn Fn(u32) -> bool,
) -> bool {
    let same_boot = match (marker.boot_id.as_deref(), boot_id) {
        (Some(theirs), Some(ours)) => theirs == ours,
        _ => true,
    };
    marker.pid != own_pid && same_boot && alive(marker.pid)
}

/// How the run that left `previous` ended.
fn classify(
    previous: Option<&Marker>,
    own_pid: u32,
    boot_id: Option<&str>,
    alive: &dyn Fn(u32) -> bool,
) -> PreviousRun {
    let Some(previous) = previous else {
        return PreviousRun::Unknown;
    };
    if previous.stopping_ms.is_some() {
        return PreviousRun::Clean;
    }
    if other_instance(previous, own_pid, boot_id, alive) {
        return PreviousRun::Unknown;
    }
    PreviousRun::Unclean
}

/// Read how the previous run ended, then note this run's start (on a
/// thread of its own: the start never waits for the drive).
pub fn note_start() {
    let path = path();
    let previous = read(&path);
    let pid = std::process::id();
    let boot_id = boot_id();
    let run = classify(previous.as_ref(), pid, boot_id.as_deref(), &alive);
    let _ = PREVIOUS.set(run);
    tracing::debug!(previous_run = ?run, "How the previous backend run ended");
    if previous
        .as_ref()
        .is_some_and(|marker| other_instance(marker, pid, boot_id.as_deref(), &alive))
    {
        tracing::debug!("Another backend seems to be running; its run marker is left as it is");
        return;
    }
    let started_ms = now_ms();
    if OWN_START.set(started_ms).is_err() {
        return;
    }
    let marker = Marker {
        pid,
        started_ms,
        stopping_ms: None,
        boot_id,
    };
    let spawned = std::thread::Builder::new()
        .name("nw-run-marker".into())
        .spawn(move || {
            let _writing = WRITING.lock().unwrap_or_else(PoisonError::into_inner);
            if STOPPING.load(Ordering::SeqCst) {
                return;
            }
            if let Err(error) = write(&path, &marker) {
                tracing::debug!(%error, "The run marker could not be written");
            }
        });
    if let Err(error) = spawned {
        tracing::debug!(%error, "The run marker could not be written");
    }
}

/// How the previous run ended; [`PreviousRun::Unknown`] before
/// [`note_start`].
pub fn previous_run() -> PreviousRun {
    PREVIOUS.get().copied().unwrap_or(PreviousRun::Unknown)
}

/// Note that this run was asked to stop. Writes to the drive: call it off
/// the async runtime's threads (`spawn_blocking`).
pub fn note_stopping() {
    STOPPING.store(true, Ordering::SeqCst);
    let Some(started_ms) = OWN_START.get().copied() else {
        return;
    };
    let marker = Marker {
        pid: std::process::id(),
        started_ms,
        stopping_ms: Some(now_ms()),
        boot_id: boot_id(),
    };
    let _writing = WRITING.lock().unwrap_or_else(PoisonError::into_inner);
    if let Err(error) = write(&path(), &marker) {
        tracing::debug!(%error, "The run marker could not be written");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn marker(pid: u32, stopping: Option<i64>, boot: Option<&str>) -> Marker {
        Marker {
            pid,
            started_ms: 1_000,
            stopping_ms: stopping,
            boot_id: boot.map(str::to_owned),
        }
    }

    fn nobody_alive(_: u32) -> bool {
        false
    }

    fn everybody_alive(_: u32) -> bool {
        true
    }

    #[test]
    fn no_note_or_an_unreadable_one_tells_nothing() {
        assert_eq!(
            classify(None, 10, Some("boot"), &everybody_alive),
            PreviousRun::Unknown
        );
        let dir = temp_dir("corrupt");
        let path = path_in(&dir);
        std::fs::write(&path, b"{not json").unwrap();
        assert_eq!(read(&path), None);
        assert_eq!(
            classify(read(&path).as_ref(), 10, None, &nobody_alive),
            PreviousRun::Unknown
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_noted_stop_is_clean_even_for_this_process() {
        let stopped = marker(10, Some(2_000), Some("boot"));
        assert_eq!(
            classify(Some(&stopped), 11, Some("boot"), &nobody_alive),
            PreviousRun::Clean
        );
        // A restart in place keeps the process id.
        assert_eq!(
            classify(Some(&stopped), 10, Some("boot"), &everybody_alive),
            PreviousRun::Clean
        );
    }

    #[test]
    fn a_run_that_never_noted_its_stop_ended_uncleanly() {
        let running = marker(10, None, Some("boot"));
        assert_eq!(
            classify(Some(&running), 11, Some("boot"), &nobody_alive),
            PreviousRun::Unclean
        );
        // The same process id after a reboot is another process.
        assert_eq!(
            classify(Some(&running), 10, Some("other boot"), &everybody_alive),
            PreviousRun::Unclean
        );
        assert_eq!(
            classify(Some(&running), 12, Some("other boot"), &everybody_alive),
            PreviousRun::Unclean
        );
    }

    #[test]
    fn another_running_backend_is_not_taken_for_an_unclean_stop() {
        let running = marker(10, None, Some("boot"));
        assert_eq!(
            classify(Some(&running), 11, Some("boot"), &everybody_alive),
            PreviousRun::Unknown
        );
        assert!(other_instance(&running, 11, Some("boot"), &everybody_alive));
        assert!(!other_instance(
            &running,
            10,
            Some("boot"),
            &everybody_alive
        ));
        assert!(!other_instance(&running, 11, Some("boot"), &nobody_alive));
    }

    fn temp_dir(name: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("nw-run-marker-{name}-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn the_note_is_written_whole_and_read_back() {
        let dir = temp_dir("round-trip");
        let path = path_in(&dir.join("nested"));
        let started = marker(42, None, Some("boot"));
        write(&path, &started).unwrap();
        assert_eq!(read(&path), Some(started));
        let stopped = marker(42, Some(5_000), None);
        write(&path, &stopped).unwrap();
        assert_eq!(read(&path), Some(stopped));
        assert!(!path.with_extension("json.tmp").exists());
        // Fields left out by an older note read as absent.
        std::fs::write(&path, br#"{"pid":7,"started_ms":1}"#).unwrap();
        let older = Marker {
            started_ms: 1,
            ..marker(7, None, None)
        };
        assert_eq!(read(&path), Some(older));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
