//! Asks each camera once whether it has a speaker, so Talk is offered only on
//! cameras that have one. No sound is sent and no stream is set up.
//!
//! Only cameras whose video is arriving, long after the recorder started, two
//! at a time and one per address. The answer is remembered across restarts,
//! and a refused login is never repeated.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use nw_core::camera::CameraConfig;
use tokio::sync::RwLock;

use super::memory::Speaker;
use super::{is_rtsp, Failed, TalkService, Why};
use crate::app_state::AppState;

/// Starting the cameras, and asking which can move, come first.
const START: Duration = Duration::from_secs(60);
const TICK: Duration = Duration::from_secs(20);
const AT_ONCE: usize = 2;
const MINUTE: Duration = Duration::from_secs(60);
/// After each failure in a row; the last one repeats.
const RETRY: [Duration; 3] = [
    Duration::from_secs(10 * 60),
    Duration::from_secs(60 * 60),
    Duration::from_secs(6 * 60 * 60),
];
/// A camera that refuses the question has no speaker, or a busy one: it counts
/// as having none once it refused this often in a row.
const REFUSALS: usize = 3;

pub async fn run(
    state: Arc<RwLock<AppState>>,
    store: PathBuf,
    mut shutdown: tokio::sync::broadcast::Receiver<()>,
) {
    let talk = Arc::clone(&state.read().await.talk);
    talk.memory.load(store).await;
    let mut asker = Asker::default();
    let mut tick = tokio::time::interval_at(tokio::time::Instant::now() + START, TICK);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            _ = shutdown.recv() => return,
            _ = tick.tick() => {}
        }
        let (cameras, all) = {
            let state = state.read().await;
            let states = state.supervisor_states();
            let streaming = |id: &str| {
                states
                    .get(id)
                    .is_some_and(|s| matches!(s.as_str(), "streaming" | "recording_ready"))
            };
            let (running, held) = (&state.config.cameras, &state.config.cameras_over_limit);
            let all: HashSet<String> = running.iter().chain(held).map(|c| c.id.clone()).collect();
            let cameras: Vec<CameraConfig> = running
                .iter()
                .filter(|camera| streaming(&camera.id))
                .cloned()
                .collect();
            (cameras, all)
        };
        talk.memory.retain(|id| all.contains(id)).await;
        tokio::select! {
            _ = shutdown.recv() => return,
            () = asker.ask(&cameras, &talk) => {}
        }
    }
}

/// How often a camera failed to answer in a row, and when to ask next
/// (`None`: never with these settings, it refused the login).
type Wait = (usize, Option<Instant>);

#[derive(Default)]
struct Asker {
    waiting: HashMap<String, Wait>,
}

fn settings(camera: &CameraConfig) -> String {
    format!(
        "{}|{:?}|{:?}",
        camera.url, camera.username, camera.password_b64
    )
}

impl Asker {
    /// The next cameras to ask, no two at one address.
    fn due(&self, cameras: &[CameraConfig], talk: &TalkService, now: Instant) -> Vec<CameraConfig> {
        let mut hosts = HashSet::new();
        cameras
            .iter()
            .filter(|camera| is_rtsp(camera))
            .filter(|camera| talk.known(camera).speaker == Speaker::Unknown)
            .filter(|camera| {
                self.waiting
                    .get(&settings(camera))
                    .is_none_or(|(_, next)| next.is_some_and(|next| now >= next))
            })
            .filter(|camera| {
                crate::onvif_events::url_host(&camera.url).is_some_and(|host| hosts.insert(host))
            })
            .take(AT_ONCE)
            .cloned()
            .collect()
    }

    /// Ask the cameras that are due. Never while somebody talks: their camera
    /// may be the one asked.
    async fn ask(&mut self, cameras: &[CameraConfig], talk: &TalkService) {
        let current: HashSet<String> = cameras.iter().map(settings).collect();
        self.waiting.retain(|key, _| current.contains(key));
        if talk.status().is_some() {
            return;
        }
        let due = self.due(cameras, talk, Instant::now());
        let answers = futures_util::future::join_all(due.iter().map(|c| talk.ask(c))).await;
        for (camera, answer) in due.iter().zip(answers) {
            if self.record(camera, answer.err(), Instant::now()) {
                talk.memory.learn(camera, None).await;
            }
        }
    }

    /// Whether the camera now counts as having no speaker.
    fn record(&mut self, camera: &CameraConfig, error: Option<Failed>, now: Instant) -> bool {
        let key = settings(camera);
        let Some(error) = error.filter(|error| error.why != Why::NoSpeaker) else {
            self.waiting.remove(&key);
            return false;
        };
        tracing::debug!(cam_id = %camera.id, error = %error.message, "Camera did not say whether it has a speaker");
        let failures = self.waiting.get(&key).map_or(0, |(failures, _)| *failures);
        let wait = match error.why {
            Why::Login => None,
            Why::NoAnswer if failures + 1 >= REFUSALS => {
                self.waiting.remove(&key);
                return true;
            }
            Why::NoAnswer => Some(MINUTE * if failures == 0 { 2 } else { 10 }),
            _ => RETRY.get(failures).or(RETRY.last()).copied(),
        };
        self.waiting
            .insert(key, (failures + 1, wait.map(|wait| now + wait)));
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn camera(id: &str, url: &str) -> CameraConfig {
        let mut camera = CameraConfig::new(id, url);
        camera.id = id.into();
        camera
    }

    fn failed(why: Why) -> Option<Failed> {
        Some(Failed {
            why,
            message: "x".into(),
        })
    }

    #[tokio::test]
    async fn cameras_are_asked_once_two_at_a_time_and_one_per_address() {
        let talk = TalkService::default();
        let cameras = [
            camera("usb", "/dev/video0"),
            camera("nvr-1", "rtsp://10.0.0.9/1"),
            camera("nvr-2", "rtsp://10.0.0.9/2"),
            camera("b", "rtsp://10.0.0.2/1"),
            camera("c", "rtsp://10.0.0.3/1"),
        ];
        let asker = Asker::default();
        let ids = |asker: &Asker| -> Vec<String> {
            let due = asker.due(&cameras, &talk, Instant::now());
            due.into_iter().map(|c| c.id).collect()
        };
        assert_eq!(ids(&asker), ["nvr-1", "b"]);
        talk.memory.learn(&cameras[1], None).await;
        talk.memory.learn(&cameras[3], Some("AAC")).await;
        assert_eq!(ids(&asker), ["nvr-2", "c"]);
    }

    #[test]
    fn a_refused_login_is_never_asked_again_until_it_changes() {
        let talk = TalkService::default();
        let mut gate = camera("gate", "rtsp://10.0.0.9/1");
        let (mut asker, now) = (Asker::default(), Instant::now());
        assert!(!asker.record(&gate, failed(Why::Login), now));
        let later = now + Duration::from_secs(30 * 24 * 3600);
        assert!(asker.due(&[gate.clone()], &talk, later).is_empty());
        gate.password_b64 = Some("bmV3".into());
        assert_eq!(asker.due(&[gate], &talk, later).len(), 1);
    }

    #[test]
    fn a_camera_that_refuses_the_question_has_no_speaker_only_after_three_times() {
        let talk = TalkService::default();
        let gate = camera("gate", "rtsp://10.0.0.9/1");
        let (mut asker, now) = (Asker::default(), Instant::now());
        assert!(!asker.record(&gate, failed(Why::NoAnswer), now));
        assert!(asker.due(&[gate.clone()], &talk, now + MINUTE).is_empty());
        assert_eq!(asker.due(&[gate.clone()], &talk, now + MINUTE * 2).len(), 1);
        assert!(!asker.record(&gate, failed(Why::NoAnswer), now));
        assert!(asker.record(&gate, failed(Why::NoAnswer), now));
        // Any other failure (offline) never means "no speaker".
        for _ in 0..9 {
            assert!(!asker.record(&gate, failed(Why::Other), now));
        }
    }
}
