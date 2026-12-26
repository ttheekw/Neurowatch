//! Tells the web portal which combined streams (stitched, motion, smart)
//! there are, so the people chosen there can watch them: name, kind,
//! cameras, picture size, and what would encode them. Never an address, a
//! login or a picture.
//!
//! The whole list goes out when it changes and every [`REPEAT_EVERY`]. A
//! portal that does not take it is asked again after [`UNSUPPORTED_RETRY`];
//! that says nothing about the link. Nothing here waits on the media path.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use nw_core::camera::CameraConfig;
use serde_json::{json, Value};
use tokio::sync::{watch, RwLock};

use super::link::{plain_name, reported_camera_ids, CloudError, CloudNode, MAX_REPORTED_CAMERAS};
use crate::app_state::AppState;
use crate::restream::composite::{web, Geometry};
use crate::restream::urls::ViewKind;
use crate::restream::wall::ring_key;
use crate::restream::{streams, RestreamConfig};

const LOOK_EVERY: Duration = Duration::from_secs(5);
/// A list that has not changed is still sent this often.
pub const REPEAT_EVERY: Duration = Duration::from_secs(6 * 3600);
const RETRY_AFTER: Duration = Duration::from_secs(60);
const UNSUPPORTED_RETRY: Duration = Duration::from_secs(3600);

/// The report for `config` with `cameras`; `encoder` is what
/// [`web::encoder_label`] says.
pub fn report(config: &RestreamConfig, cameras: &[CameraConfig], encoder: &str) -> Value {
    let reported: BTreeMap<String, String> = reported_camera_ids(cameras).into_iter().collect();
    let streams: Vec<Value> = streams::read(&config.streams)
        .into_iter()
        .filter_map(|entry| entry.stream.ok())
        .filter(|stream| ring_key(&stream.id).is_some())
        .map(|stream| {
            let shown: Vec<&String> = cameras
                .iter()
                .filter(|camera| stream.view.includes(&camera.id))
                .filter_map(|camera| reported.get(&camera.id))
                .take(MAX_REPORTED_CAMERAS)
                .collect();
            let size = Geometry::of(&stream.view);
            // A name the portal would refuse must not take the list with it.
            let name = plain_name(&stream.name).unwrap_or_else(|| {
                match stream.kind {
                    ViewKind::Stitched => "Stitched stream",
                    ViewKind::Motion => "Motion stream",
                    ViewKind::Smart => "Smart stream",
                }
                .to_owned()
            });
            json!({
                "id": stream.id, "name": name, "kind": stream.kind.key(), "cameras": shown,
                "width": size.width, "height": size.height,
            })
        })
        .collect();
    json!({"streams": streams, "encoder": encoder, "picture": config.web_picture})
}

/// Whether `current` is to be sent: `last` is what the portal holds since
/// the link began, and when it got it.
pub fn due(last: Option<&(Value, Instant)>, current: &Value, now: Instant) -> bool {
    last.is_none_or(|(sent, at)| {
        sent != current || now.saturating_duration_since(*at) >= REPEAT_EVERY
    })
}

pub(crate) async fn run_loop(
    node: CloudNode,
    state: Arc<RwLock<AppState>>,
    mut stop: watch::Receiver<bool>,
) {
    let mut last: Option<(Value, Instant)> = None;
    let mut identity = node.link_identity();
    let mut wait_until: Option<Instant> = None;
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
            wait_until = None;
        }
        let now = Instant::now();
        if identity.is_none() || wait_until.is_some_and(|until| now < until) {
            continue;
        }
        let Ok(encoder) = tokio::task::spawn_blocking(web::encoder_label).await else {
            continue;
        };
        let current = {
            let state = state.read().await;
            report(&state.config.restream, &state.config.cameras, encoder)
        };
        if !due(last.as_ref(), &current, now) {
            continue;
        }
        match node.push_smart_streams(&current).await {
            Ok(()) => {
                last = Some((current, now));
                wait_until = None;
            }
            Err(CloudError::NotOffered(_)) => {
                tracing::debug!("The web portal does not take combined streams");
                wait_until = Some(now + UNSUPPORTED_RETRY);
            }
            Err(error) => {
                tracing::debug!(%error, "The combined streams could not be reported");
                wait_until = Some(now + RETRY_AFTER);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config(value: Value) -> RestreamConfig {
        serde_json::from_value(value).unwrap()
    }

    #[test]
    fn the_report_names_streams_and_cameras_and_no_address_or_login() {
        let mut door = CameraConfig::new("Door", "rtsp://admin:pw@10.0.0.9/main");
        door.id = "cam-door".into();
        let mut yard = CameraConfig::new("Yard", "rtsp://10.0.0.8/main");
        yard.id = "not an id!".into();
        let config = config(json!({
            "enabled": false, "port": 8999,
            "access": {"require_login": true, "username": "viewer", "password_ha1": "a".repeat(32)},
            "streams": [
                {"id": "one", "name": "Shop", "kind": "smart", "path": "shop-address",
                 "cameras": ["cam-door", "gone"], "width": 1920, "height": 1080},
                {"id": "two", "name": "rtsp://10.0.0.9", "kind": "motion", "path": "two"},
                {"id": "bad id", "name": "Odd", "kind": "motion", "path": "three"},
                {"id": "torn", "name": "Torn", "kind": 7},
            ]
        }));
        let report = report(&config, &[door, yard], "VA-API");
        assert_eq!(report["encoder"], "VA-API");
        assert_eq!(report["picture"], "reduced");
        let streams = report["streams"].as_array().unwrap();
        assert_eq!(streams.len(), 2, "{report}");
        assert_eq!(
            streams[0],
            json!({"id": "one", "name": "Shop", "kind": "smart", "cameras": ["cam-door"],
                   "width": 1920, "height": 1080})
        );
        assert_eq!(streams[1]["name"], "Motion stream");
        let all = streams[1]["cameras"].as_array().unwrap();
        assert_eq!(all.len(), 2, "every camera");
        assert_ne!(all[1], "not an id!", "as the inventory names it");
        let text = report.to_string();
        for secret in ["10.0.0", "shop-address", "viewer", "aaaa", "8999", "pw"] {
            assert!(!text.contains(secret), "{secret} in {text}");
        }
    }

    #[test]
    fn it_goes_out_first_on_a_change_and_now_and_then() {
        let now = Instant::now();
        let (one, two) = (json!({"streams": []}), json!({"streams": [1]}));
        assert!(
            due(None, &one, now),
            "an empty list too: it says there are none"
        );
        let last = (one.clone(), now);
        assert!(!due(Some(&last), &one, now + Duration::from_secs(60)));
        assert!(due(Some(&last), &two, now));
        assert!(due(Some(&last), &one, now + REPEAT_EVERY));
    }
}
