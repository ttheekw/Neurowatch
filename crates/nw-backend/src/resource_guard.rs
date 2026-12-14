//! The memory guard: a recorder that holds far more memory than a recorder
//! should is restarted, with the reason said.
//!
//! Memory that keeps growing would go on until the machine had none left, and
//! Windows has no out-of-memory killer to end it. Every [`TICK`] the process's own memory, threads and handles are read; over
//! a limit on two readings in a row, what is held is logged and the recorder
//! restarts itself ([`crate::self_restart`]: at most once an hour, never
//! during an export).
//!
//! The memory limit is generous: the largest of 1.5 GB, a quarter of the
//! machine's memory and 100 MB for each camera, but never more than half the
//! machine's memory (a 1 GB Raspberry Pi: 500 MB, where five cameras hold
//! under 100 MB). `NW_MEMORY_LIMIT_MB` sets another limit; `0` switches the
//! guard off.

use std::sync::Arc;
use std::time::Duration;

use tokio::sync::{broadcast, RwLock};

use crate::app_state::AppState;
use crate::debug_monitor::Resources;
use crate::self_restart::{self, Kind};

pub const TICK: Duration = Duration::from_secs(30);
const MB: u64 = 1024 * 1024;
const MEMORY_FLOOR: u64 = 1536 * MB;
const MEMORY_PER_CAMERA: u64 = 100 * MB;
/// The least the thread limit is.
const THREAD_FLOOR: u64 = 4000;
/// A camera that records runs about 10 threads and its picture on a wall
/// about 10 more (64 cameras, 2026-12-05: 659 recording, 1 092 with a wall):
/// 256 of them pass 4 000 with nothing wrong. Twice that is a leak.
const THREADS_PER_CAMERA: u64 = 40;
/// Windows handles (a recorder holds a thousand or two). Linux counts open
/// files, which the system's own limit guards.
pub const HANDLE_LIMIT: u64 = 100_000;

/// The memory the process may hold, for `cameras` on a machine with
/// `machine` bytes (`None`: unknown).
pub fn memory_limit(machine: Option<u64>, cameras: usize) -> u64 {
    let wanted = MEMORY_FLOOR
        .max(machine.unwrap_or(0) / 4)
        .max(MEMORY_PER_CAMERA.saturating_mul(cameras as u64));
    match machine {
        Some(machine) if machine > 0 => wanted.min(machine / 2),
        _ => wanted,
    }
}

/// The threads the process may run for `cameras`.
pub fn thread_limit(cameras: usize) -> u64 {
    THREAD_FLOOR.max(THREADS_PER_CAMERA.saturating_mul(cameras as u64))
}

/// `NW_MEMORY_LIMIT_MB`: `Some(None)` switches the guard off, `Some(Some)`
/// is another limit, `None` leaves the limit to [`memory_limit`].
pub fn configured_limit(value: Option<&str>) -> Option<Option<u64>> {
    let megabytes: u64 = value?.trim().parse().ok()?;
    Some((megabytes > 0).then(|| megabytes.saturating_mul(MB)))
}

/// Why `resources` are over a limit, if they are.
pub fn over_limit(
    resources: &Resources,
    memory_limit: Option<u64>,
    thread_limit: u64,
) -> Option<String> {
    if let (Some(private), Some(limit)) = (resources.private, memory_limit) {
        if private >= limit {
            return Some(format!(
                "its memory reached {} MB (limit {} MB)",
                private / MB,
                limit / MB
            ));
        }
    }
    if let Some(threads) = resources.threads.filter(|n| *n >= thread_limit) {
        return Some(format!("it runs {threads} threads (limit {thread_limit})"));
    }
    if cfg!(windows) {
        if let Some(handles) = resources.handles.filter(|n| *n >= HANDLE_LIMIT) {
            return Some(format!("it holds {handles} handles (limit {HANDLE_LIMIT})"));
        }
    }
    None
}

/// Read the process every [`TICK`] until shutdown.
pub async fn run(
    state: Arc<RwLock<AppState>>,
    shutdown_tx: broadcast::Sender<()>,
    mut shutdown: broadcast::Receiver<()>,
) {
    let configured = configured_limit(std::env::var("NW_MEMORY_LIMIT_MB").ok().as_deref());
    if configured == Some(None) {
        tracing::info!("The memory guard is switched off (NW_MEMORY_LIMIT_MB=0)");
    }
    let mut tick = tokio::time::interval(TICK);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut over = 0u32;
    let mut said = false;
    loop {
        tokio::select! {
            _ = tick.tick() => {}
            _ = shutdown.recv() => return,
        }
        let Ok(resources) = tokio::task::spawn_blocking(Resources::read).await else {
            continue;
        };
        let cameras = state.read().await.config.cameras.len();
        let limit = match configured {
            Some(limit) => limit,
            None => Some(memory_limit(resources.memory_total, cameras)),
        };
        if !said {
            said = true;
            tracing::info!(
                limit_mb = limit.map(|bytes| bytes / MB),
                "Memory guard: the recorder restarts itself above this"
            );
        }
        let Some(reason) = over_limit(&resources, limit, thread_limit(cameras)) else {
            over = 0;
            continue;
        };
        over += 1;
        // One reading can be a moment's peak (a large export, a wall opening).
        if over < 2 {
            continue;
        }
        tracing::error!(reason = %reason, resources = %resources.summary(), "The recorder is over a resource limit");
        self_restart::request(&state, &shutdown_tx, Kind::Resources, &reason).await;
        // Refused (too soon, an export): said again in ten minutes.
        over = 0;
        for _ in 0..19 {
            tokio::select! {
                _ = tick.tick() => {}
                _ = shutdown.recv() => return,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const GB: u64 = 1024 * MB;

    #[test]
    fn the_limit_fits_the_machine_and_the_cameras() {
        // A Raspberry Pi 3 (1 GB): half the machine.
        assert_eq!(memory_limit(Some(GB), 6), 512 * MB);
        assert_eq!(memory_limit(Some(4 * GB), 6), 1536 * MB);
        assert_eq!(memory_limit(Some(8 * GB), 6), 2 * GB);
        assert_eq!(memory_limit(Some(16 * GB), 5), 4 * GB);
        // Many cameras on a small machine: theirs, up to half the machine.
        assert_eq!(memory_limit(Some(8 * GB), 32), 3200 * MB);
        assert_eq!(memory_limit(Some(8 * GB), 64), 4 * GB);
        assert_eq!(memory_limit(None, 4), 1536 * MB, "machine unknown");
    }

    /// A 16 GB machine with five cameras: memory growing from tens of MB to
    /// gigabytes is over the limit well before the machine runs out.
    #[test]
    fn memory_that_keeps_growing_is_over_the_limit_long_before_it_runs_out() {
        let limit = Some(memory_limit(Some(16 * GB), 5));
        let held = |mb: u64| Resources {
            private: Some(mb * MB),
            threads: Some(70),
            handles: Some(980),
            ..Resources::default()
        };
        assert_eq!(over_limit(&held(76), limit, 4000), None);
        assert_eq!(
            over_limit(&held(1353), limit, 4000),
            None,
            "large, not yet absurd"
        );
        assert_eq!(
            over_limit(&held(4100), limit, 4000).as_deref(),
            Some("its memory reached 4100 MB (limit 4096 MB)")
        );
    }

    #[test]
    fn runaway_threads_count_too_and_unknown_figures_never_do() {
        let threads = Resources {
            threads: Some(4000),
            ..Resources::default()
        };
        assert_eq!(
            over_limit(&threads, Some(GB), thread_limit(5)).as_deref(),
            Some("it runs 4000 threads (limit 4000)")
        );
        assert_eq!(over_limit(&Resources::default(), Some(GB), 4000), None);
        let large = Resources {
            private: Some(64 * GB),
            ..Resources::default()
        };
        assert_eq!(
            over_limit(&large, None, 4000),
            None,
            "the guard switched off"
        );
    }

    /// 256 cameras recording and on screen run about 5 300 threads: the fixed
    /// limit of 4 000 restarted such a recorder every hour (2026-12-15).
    #[test]
    fn the_thread_limit_leaves_room_for_every_camera_on_screen() {
        let running = |threads: u64| Resources {
            threads: Some(threads),
            ..Resources::default()
        };
        assert_eq!(thread_limit(64), 4000);
        assert_eq!(thread_limit(256), 10_240);
        assert_eq!(over_limit(&running(5_300), None, thread_limit(256)), None);
        assert!(over_limit(&running(10_240), None, thread_limit(256)).is_some());
    }

    #[test]
    fn the_limit_can_be_set_or_switched_off() {
        assert_eq!(configured_limit(None), None);
        assert_eq!(configured_limit(Some("0")), Some(None));
        assert_eq!(configured_limit(Some(" 800 ")), Some(Some(800 * MB)));
        assert_eq!(
            configured_limit(Some("lots")),
            None,
            "not a number: the default"
        );
    }
}
