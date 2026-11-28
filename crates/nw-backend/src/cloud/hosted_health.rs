//! Tells NeuroWatch Cloud when a hosted plugin cannot be fed video from this
//! recorder (C10; `plugin_host::hosted_health` works out what is wrong). The
//! whole current state is sent when it changes (a trouble opening or closing,
//! not its numbers moving) and hourly while any is open; an empty list is sent
//! once when the last one clears. It only reads a snapshot, never waits on the
//! media path, and a failed send is retried quietly after a minute.

use std::sync::Arc;
use std::time::{Duration, Instant};

use tokio::sync::{watch, RwLock};

use super::link::CloudNode;
use crate::app_state::AppState;
use crate::plugin_host::HostedTrouble;

/// How often the state is looked at.
const LOOK_EVERY: Duration = Duration::from_secs(15);
/// How often a report is repeated while troubles last.
pub const REPEAT_EVERY: Duration = Duration::from_secs(3600);
/// How long to leave a failed send alone.
const RETRY_AFTER: Duration = Duration::from_secs(60);

/// What was last accepted by the portal.
#[derive(Debug, Clone)]
pub struct Sent {
    keys: Vec<(String, String, &'static str)>,
    at: Instant,
}

fn keys(troubles: &[HostedTrouble]) -> Vec<(String, String, &'static str)> {
    troubles
        .iter()
        .map(|t| (t.service.clone(), t.camera_id.clone(), t.kind))
        .collect()
}

impl Sent {
    pub fn of(troubles: &[HostedTrouble], at: Instant) -> Self {
        Self {
            keys: keys(troubles),
            at,
        }
    }
}

/// Whether a report is due: `last` is what the portal holds (`None`: nothing
/// sent since the link began, so the portal holds nothing).
pub fn due(last: Option<&Sent>, current: &[HostedTrouble], now: Instant) -> bool {
    match last {
        None => !current.is_empty(),
        Some(sent) => {
            sent.keys != keys(current)
                || (!current.is_empty() && now.saturating_duration_since(sent.at) >= REPEAT_EVERY)
        }
    }
}

pub fn report(troubles: &[HostedTrouble]) -> serde_json::Value {
    serde_json::json!({ "troubles": troubles })
}

pub(crate) async fn run_loop(
    node: CloudNode,
    state: Arc<RwLock<AppState>>,
    mut stop: watch::Receiver<bool>,
) {
    let mut last: Option<Sent> = None;
    let mut identity = node.link_identity();
    let mut failed_at: Option<Instant> = None;
    loop {
        tokio::select! {
            _ = tokio::time::sleep(LOOK_EVERY) => {}
            changed = stop.changed() => {
                if changed.is_err() || *stop.borrow() {
                    break;
                }
            }
        }
        // A new link starts with the portal holding nothing.
        let now_identity = node.link_identity();
        if now_identity != identity {
            identity = now_identity;
            last = None;
            failed_at = None;
        }
        if identity.is_none() {
            continue;
        }
        let troubles = state.read().await.plugins.hosted_troubles();
        let now = Instant::now();
        if !due(last.as_ref(), &troubles, now) {
            continue;
        }
        if failed_at.is_some_and(|at| now.saturating_duration_since(at) < RETRY_AFTER) {
            continue;
        }
        match node.push_hosted_health(&report(&troubles)).await {
            Ok(()) => {
                last = Some(Sent::of(&troubles, now));
                failed_at = None;
            }
            Err(error) => {
                tracing::debug!(%error, "Hosted plugin health could not be reported");
                failed_at = Some(now);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn trouble(camera: &str, kind: &'static str, delivered: f32) -> HostedTrouble {
        HostedTrouble {
            service: "nw.counter".into(),
            camera_id: camera.into(),
            kind,
            lost_percent: None,
            wanted_fps: Some(5.0),
            delivered_fps: Some(delivered),
            since_ms: 1,
        }
    }

    #[test]
    fn a_report_goes_out_on_change_hourly_while_open_and_once_when_it_clears() {
        let t0 = Instant::now();
        let one = [trouble("cam-1", "lost_video", 3.0)];
        // Nothing wrong and nothing sent: nothing to say.
        assert!(!due(None, &[], t0));
        // The first trouble.
        assert!(due(None, &one, t0));
        let sent = Sent::of(&one, t0);
        // Numbers moving is not a change; a repeat waits an hour.
        let moving = [trouble("cam-1", "lost_video", 2.0)];
        assert!(!due(Some(&sent), &moving, t0 + Duration::from_secs(600)));
        assert!(due(Some(&sent), &moving, t0 + REPEAT_EVERY));
        // Another camera or kind is a change.
        let two = [one[0].clone(), trouble("cam-2", "low_rate", 1.0)];
        assert!(due(Some(&sent), &two, t0 + Duration::from_secs(15)));
        // It clears: the empty list goes once, then silence.
        assert!(due(Some(&sent), &[], t0 + Duration::from_secs(15)));
        let cleared = Sent::of(&[], t0 + Duration::from_secs(15));
        assert!(!due(Some(&cleared), &[], t0 + REPEAT_EVERY * 3));
    }

    #[test]
    fn the_report_is_the_whole_state_in_the_agreed_shape() {
        let body = report(&[trouble("cam-1", "low_rate", 3.1)]);
        let first = &body["troubles"][0];
        assert_eq!(first["service"], "nw.counter");
        assert_eq!(first["camera_id"], "cam-1");
        assert_eq!(first["kind"], "low_rate");
        assert_eq!(first["wanted_fps"], 5.0);
        assert!(first.get("lost_percent").is_none(), "absent, not null");
        assert_eq!(report(&[]), serde_json::json!({"troubles": []}));
    }
}
