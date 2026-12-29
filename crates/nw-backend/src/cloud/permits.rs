//! What a paired browser or phone allowed the cloud to start.
//!
//! The cloud says which live view, playback, talk or export to start, but its
//! word is not enough: the recorder starts one only once an approved device
//! asked for exactly that over the sealed channel (`media.watch`,
//! `media.talk`, `media.export`; signed by the device, encrypted for this
//! recorder, checked against the recorder's own device list and roles before
//! it gets here). A request to watch travels inside the browser's own call that
//! opens the session, so it reaches the recorder in the same pull as the
//! cloud's order; whichever is handled first waits for the other. The browser
//! signs the camera and whether it is live or recorded; the session, which it
//! cannot know yet, is the one the portal opened for it
//! (`link::for_its_session`).
//!
//! A permission names one thing: a view's session, action and camera; the one
//! viewer who may talk through a camera; one export with its exact range. It
//! is kept in memory only, for [`PERMIT_LIFE`], so after a restart the browser
//! asks again. The video itself is not covered: the media server can read it.

use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

use nw_cloud_protocol::media_session::MediaAction;
use serde_json::{Map, Value};

use crate::export::TimelapseOptions;

/// How long a permission stands: a portal session lasts at most an hour.
pub const PERMIT_LIFE: Duration = Duration::from_secs(65 * 60);
/// How long an order from the cloud waits for its permission.
pub const WATCH_WAIT: Duration = Duration::from_secs(60);
pub const EXPORT_WAIT: Duration = Duration::from_secs(60);
/// A talker is waiting with the button held.
pub const TALK_WAIT: Duration = Duration::from_secs(8);
/// Permissions kept at once; the oldest makes room.
const MAX_PERMITS: usize = 512;
const MAX_ID: usize = 64;

/// Told to whoever asked for something no paired device allowed.
pub const NOT_ALLOWED_BY_DEVICE: &str =
    "No paired browser or phone asked for this. Pair this browser with the recorder, then try again.";

/// One thing a device allowed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Permit {
    Watch {
        action: MediaAction,
        camera_id: String,
        session_id: String,
    },
    Talk {
        camera_id: String,
        viewer_id: String,
    },
    Export {
        export_id: String,
        camera_id: String,
        start_ms: i64,
        end_ms: i64,
        timelapse: Option<TimelapseOptions>,
    },
}

fn id(params: &Map<String, Value>, key: &str) -> Result<String, String> {
    params
        .get(key)
        .and_then(Value::as_str)
        .filter(|id| {
            !id.is_empty()
                && id.len() <= MAX_ID
                && id
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        })
        .map(str::to_owned)
        .ok_or_else(|| format!("{key} is missing or invalid"))
}

fn only(params: &Map<String, Value>, keys: &[&str]) -> Result<(), String> {
    match params.keys().find(|key| !keys.contains(&key.as_str())) {
        Some(key) => Err(format!("{key} is not expected")),
        None => Ok(()),
    }
}

impl Permit {
    /// The permission a sealed request asks for. Strict: a field this
    /// recorder does not know could narrow what the user meant.
    pub fn from_request(method: &str, params: &Map<String, Value>) -> Result<Self, String> {
        match method {
            "media.watch" => {
                only(params, &["action", "camera_id", "session_id"])?;
                let action = match params.get("action").and_then(Value::as_str) {
                    Some("live") => MediaAction::Live,
                    Some("playback") => MediaAction::Playback,
                    Some("smart") => MediaAction::Smart,
                    _ => return Err("action is missing or invalid".into()),
                };
                Ok(Self::Watch {
                    action,
                    camera_id: id(params, "camera_id")?,
                    session_id: id(params, "session_id")?,
                })
            }
            "media.talk" => {
                only(params, &["camera_id", "viewer_id"])?;
                Ok(Self::Talk {
                    camera_id: id(params, "camera_id")?,
                    viewer_id: id(params, "viewer_id")?,
                })
            }
            "media.export" => {
                only(
                    params,
                    &["export_id", "camera_id", "start_ms", "end_ms", "timelapse"],
                )?;
                let time = |key: &str| {
                    params
                        .get(key)
                        .and_then(Value::as_i64)
                        .ok_or_else(|| format!("{key} is missing or invalid"))
                };
                let timelapse = match params.get("timelapse") {
                    None | Some(Value::Null) => None,
                    Some(value) => Some(
                        serde_json::from_value(value.clone())
                            .map_err(|_| "timelapse is invalid".to_owned())?,
                    ),
                };
                Ok(Self::Export {
                    export_id: id(params, "export_id")?,
                    camera_id: id(params, "camera_id")?,
                    start_ms: time("start_ms")?,
                    end_ms: time("end_ms")?,
                    timelapse,
                })
            }
            _ => Err("not a media request".into()),
        }
    }

    /// The camera it is about, or `None` for a combined stream.
    pub fn camera(&self) -> Option<&str> {
        match self {
            Self::Watch {
                action: MediaAction::Smart,
                ..
            } => None,
            Self::Watch { camera_id, .. }
            | Self::Talk { camera_id, .. }
            | Self::Export { camera_id, .. } => Some(camera_id),
        }
    }
}

/// The permissions in force.
#[derive(Default)]
pub struct Permits {
    held: Mutex<Vec<(Permit, Instant)>>,
    changed: tokio::sync::Notify,
}

impl Permits {
    pub fn allow(&self, permit: Permit) {
        self.allow_at(permit, Instant::now());
    }

    fn allow_at(&self, permit: Permit, now: Instant) {
        {
            let mut held = self.held.lock().unwrap_or_else(PoisonError::into_inner);
            held.retain(|(kept, at)| {
                *kept != permit && now.saturating_duration_since(*at) < PERMIT_LIFE
            });
            if held.len() >= MAX_PERMITS {
                held.remove(0);
            }
            held.push((permit, now));
        }
        self.changed.notify_waiters();
    }

    pub fn allows(&self, wanted: &Permit) -> bool {
        self.allows_at(wanted, Instant::now())
    }

    fn allows_at(&self, wanted: &Permit, now: Instant) -> bool {
        self.held
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .any(|(permit, at)| {
                permit == wanted && now.saturating_duration_since(*at) < PERMIT_LIFE
            })
    }

    /// Whether `wanted` is allowed, waiting up to `limit` for it.
    pub async fn wait_for(&self, wanted: &Permit, limit: Duration) -> bool {
        let deadline = tokio::time::Instant::now() + limit;
        loop {
            let changed = self.changed.notified();
            tokio::pin!(changed);
            // Listening before looking: one allowed in between is not missed.
            changed.as_mut().enable();
            if self.allows(wanted) {
                return true;
            }
            if tokio::time::timeout_at(deadline, changed).await.is_err() {
                return self.allows(wanted);
            }
        }
    }

    /// Whether `speaker` (a viewer's identity in the room,
    /// `viewer:<user>:<viewer id>`) may talk through `camera_id`.
    pub async fn wait_for_talk(&self, camera_id: &str, speaker: &str) -> bool {
        let Some((_, viewer_id)) = speaker.rsplit_once(':') else {
            return false;
        };
        self.wait_for(
            &Permit::Talk {
                camera_id: camera_id.to_owned(),
                viewer_id: viewer_id.to_owned(),
            },
            TALK_WAIT,
        )
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::sync::Arc;

    fn parse(method: &str, params: Value) -> Result<Permit, String> {
        Permit::from_request(method, params.as_object().unwrap())
    }

    fn watch(session: &str) -> Permit {
        parse(
            "media.watch",
            json!({"action": "live", "camera_id": "cam-1", "session_id": session}),
        )
        .unwrap()
    }

    #[test]
    fn a_permission_covers_exactly_what_was_asked() {
        let permits = Permits::default();
        permits.allow(watch("s1"));
        assert!(permits.allows(&watch("s1")));
        for other in [
            json!({"action": "live", "camera_id": "cam-1", "session_id": "s2"}),
            json!({"action": "live", "camera_id": "cam-2", "session_id": "s1"}),
            json!({"action": "playback", "camera_id": "cam-1", "session_id": "s1"}),
            json!({"action": "smart", "camera_id": "cam-1", "session_id": "s1"}),
        ] {
            assert!(
                !permits.allows(&parse("media.watch", other.clone()).unwrap()),
                "{other}"
            );
        }
        let export = json!({"export_id": "e", "camera_id": "cam-1", "start_ms": 1, "end_ms": 9});
        permits.allow(parse("media.export", export.clone()).unwrap());
        for (key, value) in [
            ("end_ms", json!(10)),
            ("start_ms", json!(0)),
            ("camera_id", json!("cam-2")),
            ("export_id", json!("f")),
            ("timelapse", json!({"interval_sec": 10, "fps": 30})),
        ] {
            let mut other = export.clone();
            other[key] = value;
            assert!(
                !permits.allows(&parse("media.export", other).unwrap()),
                "{key}"
            );
        }
    }

    #[test]
    fn malformed_requests_are_refused() {
        for (method, params) in [
            ("media.watch", json!({"camera_id": "c", "session_id": "s"})),
            (
                "media.watch",
                json!({"action": "live", "camera_id": "", "session_id": "s"}),
            ),
            (
                "media.watch",
                json!({"action": "live", "camera_id": "c", "session_id": "a b"}),
            ),
            (
                "media.watch",
                json!({"action": "live", "camera_id": "c", "session_id": "s", "x": 1}),
            ),
            ("media.talk", json!({"camera_id": "c"})),
            (
                "media.export",
                json!({"export_id": "e", "camera_id": "c", "start_ms": "1", "end_ms": 2}),
            ),
            ("media.other", json!({})),
        ] {
            assert!(parse(method, params.clone()).is_err(), "{method} {params}");
        }
    }

    #[test]
    fn a_permission_ends_and_the_oldest_makes_room() {
        let permits = Permits::default();
        let start = Instant::now();
        permits.allow_at(watch("old"), start);
        assert!(permits.allows_at(&watch("old"), start + PERMIT_LIFE - Duration::from_secs(1)));
        assert!(!permits.allows_at(&watch("old"), start + PERMIT_LIFE));
        for n in 0..MAX_PERMITS {
            permits.allow_at(watch(&format!("s{n}")), start);
        }
        assert!(!permits.allows_at(&watch("old"), start));
        assert!(permits.allows_at(&watch("s0"), start));
    }

    #[tokio::test]
    async fn an_order_waits_for_its_permission() {
        let permits = Arc::new(Permits::default());
        let waiting = {
            let permits = Arc::clone(&permits);
            tokio::spawn(async move { permits.wait_for(&watch("s1"), WATCH_WAIT).await })
        };
        tokio::task::yield_now().await;
        permits.allow(watch("s2"));
        permits.allow(watch("s1"));
        assert!(waiting.await.unwrap());
        assert!(
            !permits
                .wait_for(&watch("s3"), Duration::from_millis(20))
                .await
        );
    }

    #[tokio::test]
    async fn only_the_viewer_who_was_allowed_talks() {
        let permits = Permits::default();
        permits.allow(
            parse(
                "media.talk",
                json!({"camera_id": "cam-1", "viewer_id": "v1"}),
            )
            .unwrap(),
        );
        assert!(permits.wait_for_talk("cam-1", "viewer:u:v1").await);
        assert!(!permits.wait_for_talk("cam-1", "").await);
        assert!(!permits.allows(&Permit::Talk {
            camera_id: "cam-1".into(),
            viewer_id: "v2".into()
        }));
    }
}
