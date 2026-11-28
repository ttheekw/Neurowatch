//! What this recorder tells NeuroWatch Cloud about hosted plugins it cannot
//! feed (C10): video lost on the way (the [`super::lag`] rule: at least 5 %
//! over a minute) and a plugin getting under 80 % of the rate it wants for 2
//! minutes. A trouble closes after 2 minutes within limits. The state is
//! worked out at the pace [`super::PluginHost::lagging`] is called (the
//! health loop) and only read by the sender (`cloud::hosted_health`); nothing
//! here touches the media path.

use std::collections::{BTreeMap, HashMap};
use std::time::{Duration, Instant};

use serde::Serialize;

use super::lag::LaggingBinding;
use super::{PluginServer, ServerStatus};

/// A rate under this share of what the plugin wants is low.
pub const LOW_RATE_FRACTION: f32 = 0.8;
/// How long a low rate lasts before it counts.
pub const LOW_RATE_AFTER: Duration = Duration::from_secs(120);
/// How long within limits before a trouble closes.
pub const CLOSE_AFTER: Duration = Duration::from_secs(120);

pub const LOST_VIDEO: &str = "lost_video";
pub const LOW_RATE: &str = "low_rate";

/// One open trouble, as the report carries it.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Trouble {
    pub service: String,
    pub camera_id: String,
    pub kind: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub lost_percent: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub wanted_fps: Option<f32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub delivered_fps: Option<f32>,
    /// When it began (unix milliseconds).
    pub since_ms: i64,
}

/// What one binding looked like at one look.
#[derive(Debug, Clone, PartialEq)]
pub struct Sample {
    pub service: String,
    pub camera_id: String,
    pub kind: &'static str,
    pub bad: bool,
    pub lost_percent: Option<u32>,
    pub wanted_fps: Option<f32>,
    pub delivered_fps: Option<f32>,
}

#[derive(Default)]
struct Track {
    bad_since: Option<Instant>,
    ok_since: Option<Instant>,
    open: Option<i64>,
    last: Option<Sample>,
}

#[derive(Default)]
pub(super) struct HostedHealth {
    tracks: HashMap<(String, String, &'static str), Track>,
    current: Vec<Trouble>,
}

impl HostedHealth {
    /// Take a look at `samples` (every binding of a hosted plugin) at `now`.
    pub fn observe(&mut self, samples: Vec<Sample>, now: Instant, now_ms: i64) {
        let mut seen = std::collections::HashSet::new();
        for sample in samples {
            let key = (
                sample.service.clone(),
                sample.camera_id.clone(),
                sample.kind,
            );
            seen.insert(key.clone());
            let open_after = if sample.kind == LOW_RATE {
                LOW_RATE_AFTER
            } else {
                Duration::ZERO
            };
            let track = self.tracks.entry(key).or_default();
            if sample.bad {
                track.ok_since = None;
                let since = *track.bad_since.get_or_insert(now);
                if track.open.is_none() && now.saturating_duration_since(since) >= open_after {
                    let began = now.saturating_duration_since(since).as_millis() as i64;
                    track.open = Some(now_ms - began);
                }
                track.last = Some(sample);
            } else {
                track.bad_since = None;
                if track.open.is_some() {
                    let since = *track.ok_since.get_or_insert(now);
                    if now.saturating_duration_since(since) >= CLOSE_AFTER {
                        track.open = None;
                        track.ok_since = None;
                    }
                } else {
                    track.ok_since = None;
                }
            }
        }
        // A binding that is gone (or its plugin) no longer has a trouble.
        self.tracks.retain(|key, _| seen.contains(key));
        let mut current: Vec<Trouble> = self
            .tracks
            .iter()
            .filter_map(|((service, camera, kind), track)| {
                let (since_ms, last) = (track.open?, track.last.as_ref()?);
                Some(Trouble {
                    service: service.clone(),
                    camera_id: camera.clone(),
                    kind,
                    lost_percent: last.lost_percent,
                    wanted_fps: last.wanted_fps,
                    delivered_fps: last.delivered_fps,
                    since_ms,
                })
            })
            .collect();
        current.sort_by(|a, b| {
            (&a.service, &a.camera_id, a.kind).cmp(&(&b.service, &b.camera_id, b.kind))
        });
        self.current = current;
    }

    pub fn troubles(&self) -> Vec<Trouble> {
        self.current.clone()
    }
}

/// The samples of every binding of a hosted (managed) plugin: whether the
/// lag rule holds, and whether the plugin gets what it wants. A plugin that
/// states no wanted rate (`target_fps`), or is not running, is never low.
pub fn samples(
    order: &[PluginServer],
    status: &HashMap<String, ServerStatus>,
    lagging: &[LaggingBinding],
) -> Vec<Sample> {
    let mut samples = Vec::new();
    for server in order.iter().filter(|s| s.enabled) {
        let Some(managed) = &server.managed else {
            continue;
        };
        let Some(current) = status.get(&server.id) else {
            continue;
        };
        if current.state != "connected" {
            continue;
        }
        let bindings: &BTreeMap<_, _> = &current.bindings;
        for (camera, binding) in bindings {
            let lag = lagging
                .iter()
                .find(|l| l.server == server.id && &l.camera_id == camera);
            samples.push(Sample {
                service: managed.service.clone(),
                camera_id: camera.clone(),
                kind: LOST_VIDEO,
                bad: lag.is_some(),
                lost_percent: lag.map(|l| l.percent_lost),
                wanted_fps: None,
                delivered_fps: None,
            });
            let reported = binding.plugin.as_ref().filter(|plugin| {
                plugin.state == nw_analytics_protocol::messages::BindingState::Running
            });
            let wanted = reported
                .and_then(|plugin| plugin.target_fps)
                .filter(|wanted| wanted.is_finite() && *wanted > 0.0);
            if let (Some(plugin), Some(wanted)) = (reported, wanted) {
                samples.push(Sample {
                    service: managed.service.clone(),
                    camera_id: camera.clone(),
                    kind: LOW_RATE,
                    bad: plugin.fps < LOW_RATE_FRACTION * wanted,
                    lost_percent: None,
                    wanted_fps: Some(wanted),
                    delivered_fps: Some(plugin.fps),
                });
            }
        }
    }
    samples
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample(kind: &'static str, bad: bool) -> Sample {
        Sample {
            service: "nw.counter".into(),
            camera_id: "cam-1".into(),
            kind,
            bad,
            lost_percent: bad.then_some(7),
            wanted_fps: (kind == LOW_RATE).then_some(5.0),
            delivered_fps: (kind == LOW_RATE).then_some(3.0),
        }
    }

    #[test]
    fn lost_video_opens_at_once_and_closes_after_two_quiet_minutes() {
        let mut health = HostedHealth::default();
        let start = Instant::now();
        health.observe(vec![sample(LOST_VIDEO, true)], start, 1_000_000);
        let open = health.troubles();
        assert_eq!(open.len(), 1);
        assert_eq!(open[0].kind, LOST_VIDEO);
        assert_eq!(open[0].lost_percent, Some(7));
        assert_eq!(open[0].since_ms, 1_000_000);
        // Fine again for a minute: still open. After two: closed.
        let t = |s| start + Duration::from_secs(s);
        health.observe(vec![sample(LOST_VIDEO, false)], t(10), 0);
        health.observe(vec![sample(LOST_VIDEO, false)], t(70), 0);
        assert_eq!(health.troubles().len(), 1);
        health.observe(vec![sample(LOST_VIDEO, false)], t(131), 0);
        assert!(health.troubles().is_empty());
        // A relapse inside the closing time starts the close over.
        health.observe(vec![sample(LOST_VIDEO, true)], t(140), 5);
        health.observe(vec![sample(LOST_VIDEO, false)], t(150), 0);
        health.observe(vec![sample(LOST_VIDEO, true)], t(200), 0);
        health.observe(vec![sample(LOST_VIDEO, false)], t(210), 0);
        health.observe(vec![sample(LOST_VIDEO, false)], t(300), 0);
        assert_eq!(health.troubles().len(), 1, "90 s quiet since the relapse");
    }

    #[test]
    fn a_low_rate_counts_only_after_two_minutes() {
        let mut health = HostedHealth::default();
        let start = Instant::now();
        let t = |s| start + Duration::from_secs(s);
        health.observe(vec![sample(LOW_RATE, true)], t(0), 10_000_000);
        health.observe(vec![sample(LOW_RATE, true)], t(100), 10_100_000);
        assert!(health.troubles().is_empty());
        // A good moment restarts the two minutes.
        health.observe(vec![sample(LOW_RATE, false)], t(110), 0);
        health.observe(vec![sample(LOW_RATE, true)], t(120), 0);
        health.observe(vec![sample(LOW_RATE, true)], t(239), 10_239_000);
        assert!(health.troubles().is_empty());
        health.observe(vec![sample(LOW_RATE, true)], t(241), 10_241_000);
        let open = health.troubles();
        assert_eq!(open.len(), 1);
        assert_eq!(open[0].kind, LOW_RATE);
        assert_eq!(open[0].wanted_fps, Some(5.0));
        assert_eq!(open[0].delivered_fps, Some(3.0));
        assert_eq!(open[0].since_ms, 10_241_000 - 121_000);
        // The binding going away clears it.
        health.observe(vec![], t(250), 0);
        assert!(health.troubles().is_empty());
    }
}
