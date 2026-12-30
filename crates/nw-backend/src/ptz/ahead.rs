//! Asks each camera what it can do before anybody opens its controls, so they
//! open at once and are offered only on cameras that move.
//!
//! Only cameras whose video is arriving, a few at a time and one per address
//! (the channels of one recorder share a login). A refused login is never
//! tried again with the same address, name and password
//! ([`PtzService::refused`]).
use super::{fingerprint, login, PtzService};
use crate::{app_state::AppState, discovery::onvif::OnvifError, events::EventHub};
use nw_core::camera::CameraConfig;
use serde_json::json;
use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::sync::RwLock;

/// Starting the cameras comes first.
const START: Duration = Duration::from_secs(20);
const TICK: Duration = Duration::from_secs(15);
const AT_ONCE: usize = 3;
/// After each failure in a row; the last one repeats.
const RETRY: [Duration; 3] = [
    Duration::from_secs(10 * 60),
    Duration::from_secs(60 * 60),
    Duration::from_secs(6 * 60 * 60),
];

pub async fn run(state: Arc<RwLock<AppState>>, mut shutdown: tokio::sync::broadcast::Receiver<()>) {
    let mut asker = Asker::default();
    let mut tick = tokio::time::interval_at(tokio::time::Instant::now() + START, TICK);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            _ = shutdown.recv() => return,
            _ = tick.tick() => {}
        }
        let (cameras, ptz, hub) = {
            let state = state.read().await;
            let states = state.supervisor_states();
            let streaming = |id: &str| {
                states
                    .get(id)
                    .is_some_and(|s| matches!(s.as_str(), "streaming" | "recording_ready"))
            };
            let cameras: Vec<CameraConfig> = state
                .config
                .cameras
                .iter()
                .filter(|camera| streaming(&camera.id))
                .cloned()
                .collect();
            (cameras, Arc::clone(&state.ptz), Arc::clone(&state.events))
        };
        tokio::select! {
            _ = shutdown.recv() => return,
            () = asker.ask(&cameras, &ptz, &hub) => {}
        }
    }
}

#[derive(Default)]
struct Asker {
    /// Cameras that did not answer, by their settings: how often, and when next.
    waiting: HashMap<String, (usize, Instant)>,
}

impl Asker {
    /// The next few cameras to ask, no two at one address.
    fn due(&self, cameras: &[CameraConfig], ptz: &PtzService, now: Instant) -> Vec<CameraConfig> {
        let mut hosts = HashSet::new();
        let mut due = Vec::new();
        for camera in cameras {
            if !camera.url.starts_with("rtsp") {
                continue; // a USB camera or a file
            }
            let Some((host, ..)) = login(camera) else {
                continue;
            };
            if ptz.refused(camera)
                || self
                    .waiting
                    .get(&fingerprint(camera))
                    .is_some_and(|(_, next)| now < *next)
                || ptz.asked(camera)
                || !hosts.insert(host)
            {
                continue;
            }
            due.push(camera.clone());
            if due.len() == AT_ONCE {
                break;
            }
        }
        due
    }

    /// Ask every camera that is due, a few at a time.
    async fn ask(&mut self, cameras: &[CameraConfig], ptz: &Arc<PtzService>, hub: &Arc<EventHub>) {
        let settings: HashSet<String> = cameras.iter().map(fingerprint).collect();
        self.waiting.retain(|key, _| settings.contains(key));
        loop {
            let due = self.due(cameras, ptz, Instant::now());
            if due.is_empty() {
                return;
            }
            let nothing = json!({});
            let answers =
                futures_util::future::join_all(due.iter().map(|camera| {
                    ptz.execute(camera, Arc::clone(hub), "ptz.capabilities", &nothing)
                }))
                .await;
            for (camera, answer) in due.iter().zip(answers) {
                self.record(camera, answer.err(), Instant::now());
            }
        }
    }

    fn record(&mut self, camera: &CameraConfig, error: Option<OnvifError>, now: Instant) {
        let key = fingerprint(camera);
        match error {
            None => {
                self.waiting.remove(&key);
            }
            Some(error) => {
                tracing::debug!(cam_id = %camera.id, %error, "Camera did not say whether it can move");
                let failures = self
                    .waiting
                    .get(&key)
                    .map_or(0, |(failures, _)| failures + 1);
                let wait = RETRY
                    .get(failures)
                    .or(RETRY.last())
                    .copied()
                    .unwrap_or_default();
                self.waiting.insert(key, (failures, now + wait));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::{device, hub};
    use super::*;

    fn camera(id: &str, url: &str) -> CameraConfig {
        let mut camera = CameraConfig::new(id, url);
        camera.id = id.into();
        camera
    }

    #[test]
    fn a_few_cameras_are_asked_at_once_and_one_per_address() {
        let cameras = [
            camera("usb", "/dev/video0"),
            camera("nvr-1", "rtsp://10.0.0.9/1"),
            camera("nvr-2", "rtsp://10.0.0.9/2"),
            camera("b", "rtsp://10.0.0.2/1"),
            camera("c", "rtsp://10.0.0.3/1"),
            camera("d", "rtsp://10.0.0.4/1"),
        ];
        let due = Asker::default().due(&cameras, &PtzService::default(), Instant::now());
        let ids: Vec<_> = due.iter().map(|c| c.id.as_str()).collect();
        assert_eq!(ids, ["nvr-1", "b", "c"]);
    }

    #[test]
    fn a_refused_login_is_never_tried_again_on_any_channel_of_that_address() {
        let (first, second) = (
            camera("nvr-1", "rtsp://u:wrong@10.0.0.9/1"),
            camera("nvr-2", "rtsp://u:wrong@10.0.0.9/2"),
        );
        let corrected = camera("nvr-2", "rtsp://u:right@10.0.0.9/2");
        let (ptz, now) = (PtzService::default(), Instant::now());
        let asker = Asker::default();
        ptz.set_refused(&first, true);
        let years = now + Duration::from_secs(3600 * 24 * 365);
        assert!(asker.due(&[first, second], &ptz, years).is_empty());
        assert_eq!(asker.due(&[corrected], &ptz, now).len(), 1);
    }

    #[test]
    fn a_camera_that_does_not_answer_is_asked_ever_more_rarely() {
        let cameras = [camera("a", "rtsp://10.0.0.2/1")];
        let ptz = PtzService::default();
        let mut asker = Asker::default();
        let mut now = Instant::now();
        for wait in [RETRY[0], RETRY[1], RETRY[2], RETRY[2]] {
            asker.record(&cameras[0], Some(OnvifError::Unreachable("".into())), now);
            let just_before = now + wait - Duration::from_secs(1);
            assert!(asker.due(&cameras, &ptz, just_before).is_empty());
            now += wait;
            assert_eq!(asker.due(&cameras, &ptz, now).len(), 1);
        }
    }

    #[tokio::test]
    async fn the_controls_open_with_what_was_asked_ahead() {
        let device = device().await;
        let (ptz, hub) = (Arc::new(PtzService::default()), hub());
        let cameras = [device.camera.clone()];
        let mut asker = Asker::default();
        asker.ask(&cameras, &ptz, &hub).await;
        let calls = || device.state.lock().unwrap().calls.len();
        let asked = calls();
        assert!(asked > 0);
        let answer = ptz
            .execute(
                &cameras[0],
                Arc::clone(&hub),
                "ptz.capabilities",
                &json!({}),
            )
            .await
            .unwrap();
        assert_eq!(answer["pan_tilt"], true);
        asker.ask(&cameras, &ptz, &hub).await;
        assert_eq!(calls(), asked, "the camera is asked once");
    }

    #[tokio::test]
    async fn opening_the_controls_never_repeats_a_refused_login() {
        let device = device().await;
        device.state.lock().unwrap().refuses = true;
        let (ptz, hub) = (Arc::new(PtzService::default()), hub());
        let ask = |camera: CameraConfig, method: &'static str, params| {
            let (ptz, hub) = (Arc::clone(&ptz), Arc::clone(&hub));
            async move { ptz.execute(&camera, hub, method, &params).await }
        };
        let camera = device.camera.clone();
        let calls = || device.state.lock().unwrap().calls.len();
        let refused = |answer| matches!(answer, Err(OnvifError::Unauthorized));
        assert!(refused(
            ask(camera.clone(), "ptz.capabilities", json!({})).await
        ));
        let asked = calls();
        // A tile clicked again, a web page refreshing, a move, another channel.
        let mut other = camera.clone();
        other.id = "channel-2".into();
        for camera in [&camera, &camera, &other] {
            assert!(refused(
                ask(camera.clone(), "ptz.capabilities", json!({})).await
            ));
        }
        assert!(refused(
            ask(camera.clone(), "ptz.move", json!({"pan": 0.5})).await
        ));
        assert_eq!(calls(), asked, "nothing reached the camera");
        // The PTZ window's Detect / refresh, once the camera takes it.
        device.state.lock().unwrap().refuses = false;
        let answer = ask(camera, "ptz.capabilities", json!({"refresh": true})).await;
        assert_eq!(answer.unwrap()["pan_tilt"], true);
        assert!(ask(other, "ptz.capabilities", json!({})).await.is_ok());
    }

    #[tokio::test]
    async fn a_camera_that_cannot_move_says_so_and_is_not_asked_again() {
        let device = device().await;
        device.state.lock().unwrap().fixed = true;
        let (ptz, hub) = (Arc::new(PtzService::default()), hub());
        let camera = &device.camera;
        for _ in 0..2 {
            let answer = ptz
                .execute(camera, Arc::clone(&hub), "ptz.capabilities", &json!({}))
                .await
                .unwrap();
            assert_eq!(
                (&answer["pan_tilt"], &answer["zoom"]),
                (&json!(false), &json!(false))
            );
        }
        assert!(ptz
            .execute(camera, Arc::clone(&hub), "ptz.move", &json!({"pan":0.5}))
            .await
            .is_err());
        let profiles = |device: &super::super::tests::Device| {
            let state = device.state.lock().unwrap();
            state
                .calls
                .iter()
                .filter(|(op, _)| op == "GetProfiles")
                .count()
        };
        assert_eq!(profiles(&device), 1);
        // Asked anew on request, e.g. after its settings were changed there.
        device.state.lock().unwrap().fixed = false;
        let refresh = json!({"refresh": true});
        let answer = ptz
            .execute(camera, Arc::clone(&hub), "ptz.capabilities", &refresh)
            .await
            .unwrap();
        assert_eq!(answer["pan_tilt"], true);
    }
}
