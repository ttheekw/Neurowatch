//! The daily digest: once a day, at or after the time the user chose (the
//! recorder's clock, `crate::local_time`), a proof check of yesterday whose
//! summary goes out through the alert channels (`crate::alerts`).
//!
//! A low-priority task checks every [`TICK`]; the first look is
//! [`FIRST_LOOK_AFTER`] after start, while cameras connect. The local date a
//! digest went out for is kept in a small file beside the settings
//! ([`state_path`]), so a restart does not send it twice. A day's attempt is
//! noted before it runs: a check or delivery that fails is logged and that
//! day's digest skipped, never retried in a loop, and recording and live
//! view never notice.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use tokio::sync::{broadcast, RwLock};
use tokio_util::sync::CancellationToken;

use super::runner::{self, Progress, Snapshot, RUN_TIMEOUT};
use super::settings_log::{self, SettingsLog};
use super::{DailyProofConfig, ProofOptions, Window};
use crate::app_state::AppState;

/// How often the time is checked.
pub const TICK: Duration = Duration::from_secs(60);
/// The first check after the recorder starts.
pub const FIRST_LOOK_AFTER: Duration = Duration::from_secs(120);

/// What is kept between runs.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
struct Kept {
    /// The recorder-local date (`YYYY-MM-DD`) the latest digest was for.
    last_sent_date: Option<String>,
}

/// Where the date of the latest digest is kept: beside the settings file
/// (`config.json` → `config.daily-proof.json`).
pub fn state_path(config_path: &Path) -> PathBuf {
    config_path.with_extension("daily-proof.json")
}

/// The local date of the latest digest, if one was noted.
pub fn load_last_sent(path: &Path) -> Option<String> {
    let text = std::fs::read_to_string(path).ok()?;
    serde_json::from_str::<Kept>(&text).ok()?.last_sent_date
}

/// Note `date` as the latest digest's, in place of the one before.
pub fn save_last_sent(path: &Path, date: &str) -> std::io::Result<()> {
    let kept = Kept {
        last_sent_date: Some(date.to_owned()),
    };
    let text = serde_json::to_string(&kept).map_err(std::io::Error::other)?;
    let tmp = path.with_extension("tmp");
    crate::config::write_private(&tmp, text.as_bytes())?;
    std::fs::rename(&tmp, path)
}

/// Whether the digest is due: turned on, its time (`HH:MM`) reached on
/// `today` (`minute_now`: the local minute of the day), and none sent for
/// `today` yet. A time that is not valid is never due.
pub fn due(
    config: &DailyProofConfig,
    today: &str,
    minute_now: usize,
    last_sent: Option<&str>,
) -> bool {
    config.enabled
        && config
            .send_minute()
            .is_some_and(|minute| minute_now >= minute)
        && last_sent != Some(today)
}

/// Check every [`TICK`] until shutdown; send the digest when [`due`].
pub async fn run(state: Arc<RwLock<AppState>>, mut shutdown: broadcast::Receiver<()>) {
    let mut tick = tokio::time::interval_at(tokio::time::Instant::now() + FIRST_LOOK_AFTER, TICK);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    // Read from the file at the first look.
    let mut last_sent: Option<Option<String>> = None;
    let (service, settings_path) = {
        let st = state.read().await;
        (Arc::clone(&st.proof), settings_log::path(&st.config_path))
    };
    let read = settings_path.clone();
    if let Ok(log) = tokio::task::spawn_blocking(move || SettingsLog::load(&read)).await {
        service.load_settings(log);
    }
    loop {
        tokio::select! {
            _ = shutdown.recv() => break,
            _ = tick.tick() => {
                note_settings(&state, &service, &settings_path).await;
                look(&state, &mut last_sent).await;
            }
        }
    }
}

/// Date a change of the cameras' recording settings (digest on or off: a
/// check asked for by hand needs it too).
async fn note_settings(state: &Arc<RwLock<AppState>>, service: &runner::ProofService, path: &Path) {
    let cameras = runner::cameras_of(&*state.read().await);
    let Some(log) = service.note_settings(&cameras, crate::events::now_ms()) else {
        return;
    };
    let path = path.to_owned();
    if let Ok(Err(error)) = tokio::task::spawn_blocking(move || log.save(&path)).await {
        tracing::warn!(%error, "Could not note the recording settings");
    }
}

/// One look at the clock: send today's digest if it is due.
async fn look(state: &Arc<RwLock<AppState>>, last_sent: &mut Option<Option<String>>) {
    let (config, path) = {
        let st = state.read().await;
        (st.config.daily_proof.clone(), state_path(&st.config_path))
    };
    if !config.enabled {
        return;
    }
    let now = time::OffsetDateTime::now_utc();
    let today = crate::local_time::date_stamp(now);
    let Some((_, minute)) = crate::local_time::calendar_at(now.unix_timestamp()) else {
        return;
    };
    if last_sent.is_none() {
        let read = path.clone();
        let found = tokio::task::spawn_blocking(move || load_last_sent(&read))
            .await
            .unwrap_or(None);
        *last_sent = Some(found);
    }
    let previous = last_sent.clone().flatten();
    if !due(&config, &today, minute, previous.as_deref()) {
        return;
    }
    // Noted first: whatever happens next, today's digest is not tried again.
    *last_sent = Some(Some(today.clone()));
    let write = path.clone();
    let date = today.clone();
    match tokio::task::spawn_blocking(move || save_last_sent(&write, &date)).await {
        Ok(Ok(())) => {}
        Ok(Err(error)) => {
            tracing::warn!(%error, path = %path.display(), "Could not note the daily recording proof's date; a restart today may send it again");
        }
        Err(_) => {}
    }
    send_daily(state, &config, &today).await;
}

/// The proof of yesterday, kept as the latest report and sent as a digest.
async fn send_daily(state: &Arc<RwLock<AppState>>, config: &DailyProofConfig, today: &str) {
    let (snapshot, service) = {
        let st = state.read().await;
        (Snapshot::of(&st), Arc::clone(&st.proof))
    };
    let options = ProofOptions {
        window: Window::Yesterday,
        verify_playback: false,
        check_clocks: config.include_clock_check,
    };
    let quiet: Progress = Arc::new(|_: &str, _: f32| {});
    let checked = tokio::time::timeout(
        RUN_TIMEOUT,
        runner::run_check(snapshot, options, quiet, CancellationToken::new()),
    )
    .await;
    let report = match checked {
        Ok(Ok(report)) => report,
        Ok(Err(error)) => {
            tracing::warn!(%error, date = today, "Daily recording proof skipped: the check failed");
            return;
        }
        Err(_) => {
            tracing::warn!(
                date = today,
                "Daily recording proof skipped: the check took too long"
            );
            return;
        }
    };
    service.set_last_report(report.clone());
    let outcome = runner::send_digest(state, &report, false).await;
    let failed = outcome.deliveries.iter().filter(|d| !d.ok).count();
    if outcome.deliveries.is_empty() {
        tracing::warn!(
            date = today,
            "Daily recording proof not sent: no alert channel is on"
        );
    } else if failed > 0 {
        tracing::warn!(
            date = today,
            failed,
            sent = outcome.deliveries.len() - failed,
            "Daily recording proof not delivered to every channel"
        );
    } else {
        tracing::info!(
            date = today,
            level = report.level,
            "Daily recording proof sent"
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn on(time: &str) -> DailyProofConfig {
        DailyProofConfig {
            enabled: true,
            send_time: time.into(),
            ..DailyProofConfig::default()
        }
    }

    #[test]
    fn the_digest_is_due_once_a_day_at_or_after_its_time() {
        let config = on("08:00");
        let eight = 8 * 60;
        assert!(!due(&config, "2026-12-25", eight - 1, None), "not yet");
        assert!(due(&config, "2026-12-25", eight, None), "on time");
        assert!(
            due(&config, "2026-12-25", 23 * 60, Some("2026-12-24")),
            "later that day"
        );
        assert!(
            !due(&config, "2026-12-25", eight + 1, Some("2026-12-25")),
            "already sent today"
        );
        assert!(
            due(&config, "2026-12-26", eight, Some("2026-12-25")),
            "the next day"
        );
        let off = DailyProofConfig {
            enabled: false,
            ..on("08:00")
        };
        assert!(!due(&off, "2026-12-25", eight, None), "turned off");
        assert!(
            !due(&on("8am"), "2026-12-25", 23 * 60, None),
            "no valid time"
        );
        assert!(due(&on("00:00"), "2026-12-25", 0, None));
    }

    #[test]
    fn the_last_date_survives_a_restart() {
        let config = std::env::temp_dir().join(format!("nw-daily-{}.json", uuid::Uuid::new_v4()));
        let path = state_path(&config);
        assert!(path.to_string_lossy().ends_with(".daily-proof.json"));
        assert_eq!(load_last_sent(&path), None);
        save_last_sent(&path, "2026-12-24").unwrap();
        assert_eq!(load_last_sent(&path).as_deref(), Some("2026-12-24"));
        save_last_sent(&path, "2026-12-25").unwrap();
        assert_eq!(load_last_sent(&path).as_deref(), Some("2026-12-25"));
        std::fs::write(&path, "not json").unwrap();
        assert_eq!(load_last_sent(&path), None);
        let _ = std::fs::remove_file(&path);
    }

    /// With the digest due, one look sends it (to the desktop here), keeps
    /// the report, notes the date; the next look the same day sends nothing.
    #[tokio::test]
    async fn a_due_digest_is_sent_once() {
        use crate::pipeline::hwaccel::HwAccelKind;
        let _zone = crate::local_time::testing::steady().await;
        let config_path =
            std::env::temp_dir().join(format!("nw-daily-run-{}.json", uuid::Uuid::new_v4()));
        let mut config = crate::config::AppConfig::default();
        config.daily_proof = on("00:00");
        config.daily_proof.include_clock_check = false;
        let state = Arc::new(RwLock::new(AppState::with_database(
            config,
            config_path.clone(),
            HwAccelKind::Software,
            crate::db::connection::open_in_memory().unwrap(),
        )));
        let (alerts, service) = {
            let st = state.read().await;
            (Arc::clone(&st.alerts), Arc::clone(&st.proof))
        };
        let mut last_sent = None;
        look(&state, &mut last_sent).await;
        let today = crate::local_time::date_stamp(time::OffsetDateTime::now_utc());
        let (_, shown) = alerts.desktop_since(Some(0));
        assert_eq!(shown.len(), 1, "{shown:?}");
        assert!(shown[0].title.starts_with("Recording proof · "));
        assert!(service.last_report().is_some());
        assert_eq!(service.last_digest().map(|d| d.test), Some(false));
        assert_eq!(
            load_last_sent(&state_path(&config_path)).as_deref(),
            Some(today.as_str())
        );
        // A restart (nothing in memory) the same day: not again.
        let mut restarted = None;
        look(&state, &mut restarted).await;
        look(&state, &mut last_sent).await;
        assert_eq!(alerts.desktop_since(Some(0)).1.len(), 1);
        // Turned off: nothing is even read.
        state.write().await.config.daily_proof.enabled = false;
        let mut fresh = None;
        look(&state, &mut fresh).await;
        assert_eq!(fresh, None);
        let _ = std::fs::remove_file(state_path(&config_path));
    }
}
