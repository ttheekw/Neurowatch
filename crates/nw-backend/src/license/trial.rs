//! What happens after a trial ends: warnings, then the cameras over the
//! limit stop (the user's decision, 2026-12-25).
//!
//! A trial leaves a record ([`TRIAL_FILE`], beside the license) of when it
//! ends and which cameras ran before the first one. From its end the recorder
//! warns for [`GRACE_SECS`] of **running** time; only then are the cameras
//! over the limit held back (`crate::edition`), first in wall order running
//! on. A computer that was off, or whose clock jumped, still gets the whole
//! grace. Removing the license leaves the record; a paid license that covers
//! every camera deletes it.
//!
//! Without a record nothing here ever stops a camera: paid licenses,
//! recorders that always had more cameras, a missing or damaged license file.
//! A record that cannot be read counts as none.

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use nw_core::camera::CameraConfig;
use nw_core::event::{EventKind, EventSource};
use serde::{Deserialize, Serialize};
use tokio::sync::{broadcast, RwLock};

use super::FREE_CAMERA_LIMIT;
use crate::app_state::AppState;
use crate::events::{now_ms, NewEvent};

/// The record, in the data directory.
pub const TRIAL_FILE: &str = "license-trial.json";

/// Running time between the first warning and the stop: 14 days.
pub const GRACE_SECS: u64 = 14 * 24 * 60 * 60;

/// The last reminder goes out this long before the stop.
const REMIND_SECS: u64 = 3 * 24 * 60 * 60;

/// The first check waits until the cameras and the license are up.
const FIRST_CHECK: Duration = Duration::from_secs(60);
const CHECK_EVERY: Duration = Duration::from_secs(60 * 60);
/// License check-ins ([`super::checkin`]) are this many checks apart.
const CHECKS_PER_CHECKIN: u32 = 24;

/// Which messages about the current end went out.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Told {
    #[default]
    Nothing,
    Ended,
    Reminded,
}

/// What is remembered of this recorder's trials.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TrialRecord {
    /// When the latest trial ends (Unix seconds).
    ends_at: i64,
    /// The cameras that ran before the first trial: never stopped.
    had: Vec<String>,
    /// The largest paid license seen beside the trial, so a damaged license
    /// file does not lower the limit.
    #[serde(default)]
    paid_limit: usize,
    /// Running time warned so far.
    #[serde(default)]
    warned_secs: u64,
    #[serde(default)]
    told: Told,
}

/// The cameras that stop, and when.
#[derive(Debug, Clone, PartialEq)]
pub struct Pending {
    /// Unix seconds, if the recorder keeps running.
    pub stops_at: i64,
    pub cameras: Vec<String>,
}

/// What a check found is due.
#[derive(Debug, Clone, PartialEq)]
pub enum Step {
    /// The trial ended: the first warning.
    Ended(Pending),
    /// The stop is near.
    Reminder(Pending),
    /// The grace is over: hold these cameras back.
    Stop(Vec<String>),
}

impl TrialRecord {
    /// A trial ending at `ends_at` was installed on a recorder running
    /// `cameras`: the earlier record's cameras stay the ones it had, and the
    /// grace starts anew.
    pub fn installed(
        earlier: Option<Self>,
        ends_at: i64,
        cameras: &[CameraConfig],
        paid_limit: usize,
    ) -> Self {
        let (ends_before, had, paid_before) = match earlier {
            Some(record) => (record.ends_at, record.had, record.paid_limit),
            None => (i64::MIN, cameras.iter().map(|c| c.id.clone()).collect(), 0),
        };
        Self {
            ends_at: ends_at.max(ends_before),
            had,
            paid_limit: paid_limit.max(paid_before),
            warned_secs: 0,
            told: Told::Nothing,
        }
    }

    pub fn paid(&mut self, limit: usize) {
        self.paid_limit = self.paid_limit.max(limit);
    }

    /// The cameras over the limit, given the license's `limit`.
    fn over(&self, cameras: &[CameraConfig], limit: usize) -> Vec<String> {
        let limit = limit.max(self.paid_limit).max(FREE_CAMERA_LIMIT);
        crate::edition::over_after_trial(cameras, limit, &self.had)
    }

    fn pending(&self, cameras: Vec<String>, now: i64) -> Pending {
        let left = GRACE_SECS.saturating_sub(self.warned_secs);
        Pending {
            stops_at: now.saturating_add(i64::try_from(left).unwrap_or(i64::MAX)),
            cameras,
        }
    }

    /// The cameras that will stop, once the trial has ended.
    pub fn pending_at(&self, cameras: &[CameraConfig], limit: usize, now: i64) -> Option<Pending> {
        if now < self.ends_at {
            return None;
        }
        let over = self.over(cameras, limit);
        (!over.is_empty()).then(|| self.pending(over, now))
    }

    /// Count `ran` (running time since the last check) and say what is due.
    pub fn check(
        &mut self,
        cameras: &[CameraConfig],
        limit: usize,
        now: i64,
        ran: Duration,
    ) -> Option<Step> {
        if now < self.ends_at {
            // Not ended (or the clock was wrong and is right again).
            self.warned_secs = 0;
            self.told = Told::Nothing;
            return None;
        }
        let over = self.over(cameras, limit);
        if over.is_empty() {
            return None;
        }
        if self.told == Told::Nothing {
            // The grace starts with the first warning.
            self.told = Told::Ended;
            self.warned_secs = 0;
            return Some(Step::Ended(self.pending(over, now)));
        }
        self.warned_secs = self.warned_secs.saturating_add(ran.as_secs());
        if self.warned_secs >= GRACE_SECS {
            return Some(Step::Stop(over));
        }
        if self.told < Told::Reminded && GRACE_SECS - self.warned_secs <= REMIND_SECS {
            self.told = Told::Reminded;
            return Some(Step::Reminder(self.pending(over, now)));
        }
        None
    }

    /// The record in `dir`; `None` without one or when it cannot be read.
    pub fn load(dir: &Path) -> Option<Self> {
        let text = match std::fs::read_to_string(dir.join(TRIAL_FILE)) {
            Ok(text) => text,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return None,
            Err(error) => {
                tracing::warn!(%error, "The trial record could not be read; no camera stops");
                return None;
            }
        };
        serde_json::from_str(&text)
            .inspect_err(|error| {
                tracing::warn!(%error, "The trial record is damaged; no camera stops");
            })
            .ok()
    }

    pub fn save(&self, dir: &Path) {
        let saved = serde_json::to_vec_pretty(self)
            .map_err(std::io::Error::other)
            .and_then(|bytes| super::write_atomic(&dir.join(TRIAL_FILE), &bytes));
        if let Err(error) = saved {
            tracing::warn!(%error, "The trial record could not be saved");
        }
    }

    pub fn delete(dir: &Path) {
        match std::fs::remove_file(dir.join(TRIAL_FILE)) {
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
                tracing::warn!(%error, "The trial record could not be deleted");
            }
            _ => {}
        }
    }
}

/// `17 Jan 2027` for Unix seconds, on the recorder's local calendar.
fn date_text(epoch: i64) -> String {
    crate::alerts::local_time(epoch.saturating_mul(1000))
        .rsplit_once(' ')
        .map_or_else(String::new, |(day, _)| day.to_owned())
}

/// What an alert about `step` says.
fn message(step: &Step) -> String {
    let count = |n: usize| {
        if n == 1 {
            "1 camera".to_owned()
        } else {
            format!("{n} cameras")
        }
    };
    let stops = |pending: &Pending| {
        format!(
            "{} over your camera limit will stop recording on {} unless you add a license \
             (Settings → License)",
            count(pending.cameras.len()),
            date_text(pending.stops_at)
        )
    };
    match step {
        Step::Ended(pending) => format!("Your NeuroWatch trial has ended. {}.", stops(pending)),
        Step::Reminder(pending) => format!("Reminder: {}.", stops(pending)),
        Step::Stop(ids) => format!(
            "{} stopped recording because the NeuroWatch trial has ended. Settings and \
             recordings are kept; a license starts them again (Settings → License).",
            count(ids.len())
        ),
    }
}

/// One check: count the running time, warn or stop what is due.
pub(crate) async fn check(state: &Arc<RwLock<AppState>>, now: i64, ran: Duration) -> Option<Step> {
    let (step, hub) = {
        let mut st = state.write().await;
        (st.check_trial_end(now, ran)?, Arc::clone(&st.events))
    };
    let text = message(&step);
    tracing::warn!(message = %text, "Trial license");
    hub.instant(
        NewEvent::new(None, EventKind::RecordingWarning, EventSource::System).detail(text),
        now_ms(),
    );
    Some(step)
}

/// Check every hour for as long as the recorder runs, and look for a changed
/// license once a day.
pub async fn run(state: Arc<RwLock<AppState>>, mut shutdown: broadcast::Receiver<()>) {
    let mut last = std::time::Instant::now();
    let mut wait = FIRST_CHECK;
    let mut checks: u32 = 0;
    loop {
        tokio::select! {
            () = tokio::time::sleep(wait) => {}
            _ = shutdown.recv() => return,
        }
        wait = CHECK_EVERY;
        let ran = last.elapsed();
        last = std::time::Instant::now();
        check(&state, super::now_epoch(), ran).await;
        if checks.is_multiple_of(CHECKS_PER_CHECKIN) {
            // On its own: a slow portal never delays a check.
            let state = Arc::clone(&state);
            tokio::spawn(async move { super::checkin::daily(&state).await });
        }
        checks = checks.wrapping_add(1);
    }
}

#[cfg(test)]
#[path = "trial_tests.rs"]
mod tests;
