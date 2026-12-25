//! The camera limit, at run time.
//!
//! How many cameras may run comes from the license ([`crate::license`]): the
//! Free tier runs [`FREE_CAMERA_LIMIT`], a paid tier 32 to 256. Every build is
//! the same; there is no build-time edition.
//!
//! The limit is checked only where a camera is **added** (`camera.add`,
//! `camera.discovery.add`, the web portal's `camera.add`) and where a camera
//! held back by an older free version may run again ([`promote_held`]).
//! Loading the configuration never holds back a camera, whatever the license
//! says: a recorder with more cameras than its tier keeps them all
//! (grandfathered). The one exception is a trial: 14 days after it ends the
//! cameras over the limit are held back ([`hold`], decided by
//! [`crate::license::trial`]). [`AppConfig::cameras_over_limit`] holds those,
//! and cameras an older version held back; they are kept as they were and run
//! again when the limit leaves room.

use nw_core::camera::CameraConfig;
use nw_core::ipc::RpcError;
use serde_json::json;

use crate::config::AppConfig;

pub use crate::license::{FREE_CAMERA_LIMIT, PRICING_URL};

/// Where NeuroWatch is downloaded.
pub const DOWNLOADS_URL: &str = "https://neurowatch.app/downloads";

/// JSON-RPC error code of an add refused by the camera limit.
pub const CAMERA_LIMIT_REACHED: i32 = -32010;

/// The refusal of a camera beyond the limit; `data` carries the limit and
/// where to upgrade.
pub fn limit_reached(limit: usize) -> RpcError {
    RpcError {
        code: CAMERA_LIMIT_REACHED,
        message: format!(
            "This NeuroWatch license runs up to {limit} cameras. Cameras already added keep \
             running; to add more, upgrade to a larger tier: {PRICING_URL}"
        ),
        data: Some(json!({
            "camera_limit": limit,
            "pricing_url": PRICING_URL,
            "downloads_url": DOWNLOADS_URL,
        })),
    }
}

/// Let cameras held back by an older free version run again while there is
/// room under `limit` (first in wall order first). Never holds back a camera
/// that runs. Configuration order is kept within each list. Returns the
/// cameras moved from held to running.
pub fn promote_held(config: &mut AppConfig, limit: usize) -> Vec<CameraConfig> {
    let room = limit.saturating_sub(config.cameras.len());
    if room == 0 || config.cameras_over_limit.is_empty() {
        return Vec::new();
    }
    let held = std::mem::take(&mut config.cameras_over_limit);
    let (promoted, still_held) = split_by_wall_order(held, room);
    config.cameras.extend(promoted.iter().cloned());
    config.cameras_over_limit = still_held;
    promoted
}

/// The ids of the cameras over `limit` once a trial's grace is over. The
/// cameras in `had` (there before the first trial) always stay; the places
/// left up to `limit` go to the others in wall order.
pub fn over_after_trial(cameras: &[CameraConfig], limit: usize, had: &[String]) -> Vec<String> {
    let kept = |camera: &CameraConfig| had.contains(&camera.id);
    let room = limit.saturating_sub(cameras.iter().filter(|c| kept(c)).count());
    wall_order(cameras)
        .into_iter()
        .filter_map(|index| cameras.get(index))
        .filter(|camera| !kept(camera))
        .skip(room)
        .map(|camera| camera.id.clone())
        .collect()
}

/// Move the cameras named by `ids` from running to held, as they are.
pub fn hold(config: &mut AppConfig, ids: &[String]) {
    let (held, running): (Vec<_>, Vec<_>) = std::mem::take(&mut config.cameras)
        .into_iter()
        .partition(|camera| ids.contains(&camera.id));
    config.cameras = running;
    config.cameras_over_limit.extend(held);
}

/// Indexes of `cameras` in wall order: placed cameras by page, row and
/// column, then unplaced ones in configuration order. Held cameras run again
/// in this order, and the cloud inventory lists
/// cameras in it, so the portal's plan (which serves the first cameras a
/// recorder reports) picks the same ones (2026-11-16).
pub fn wall_order(cameras: &[CameraConfig]) -> Vec<usize> {
    let mut order: Vec<usize> = (0..cameras.len()).collect();
    order.sort_by_key(|&index| {
        let place = cameras
            .get(index)
            .and_then(|camera| camera.wall_position.as_ref())
            .map(|p| (p.page, p.row, p.col));
        (place.is_none(), place.unwrap_or_default(), index)
    });
    order
}

/// The first `count` cameras in wall order (placed cameras by page, row and
/// column, then unplaced ones in configuration order), and the rest; each part
/// in configuration order.
fn split_by_wall_order(
    cameras: Vec<CameraConfig>,
    count: usize,
) -> (Vec<CameraConfig>, Vec<CameraConfig>) {
    let chosen: std::collections::HashSet<usize> =
        wall_order(&cameras).into_iter().take(count).collect();
    let mut keep = Vec::new();
    let mut rest = Vec::new();
    for (index, camera) in cameras.into_iter().enumerate() {
        if chosen.contains(&index) {
            keep.push(camera);
        } else {
            rest.push(camera);
        }
    }
    (keep, rest)
}

#[cfg(test)]
mod tests {
    use super::*;
    use nw_core::camera::WallPosition;

    fn camera(id: &str, place: Option<(u32, u32, u32)>) -> CameraConfig {
        let mut camera = CameraConfig::new(id, format!("rtsp://cam.invalid/{id}"));
        camera.id = id.into();
        camera.wall_position = place.map(|(page, row, col)| WallPosition {
            page,
            row,
            col,
            row_span: 1,
            col_span: 1,
        });
        camera
    }

    fn ids(cameras: &[CameraConfig]) -> Vec<&str> {
        cameras.iter().map(|c| c.id.as_str()).collect()
    }

    fn numbered(count: usize) -> Vec<CameraConfig> {
        (0..count)
            .map(|i| camera(&format!("cam-{i:02}"), None))
            .collect()
    }

    #[test]
    fn held_cameras_run_again_first_in_wall_order_while_there_is_room() {
        let mut config = AppConfig {
            cameras: vec![camera("running", None)],
            cameras_over_limit: vec![
                camera("unplaced", None),
                camera("page1", Some((1, 0, 0))),
                camera("page0-b", Some((0, 0, 1))),
                camera("page0-a", Some((0, 0, 0))),
            ],
            ..AppConfig::default()
        };
        let promoted = promote_held(&mut config, 3);
        assert_eq!(ids(&promoted), ["page0-b", "page0-a"]);
        assert_eq!(ids(&config.cameras), ["running", "page0-b", "page0-a"]);
        assert_eq!(ids(&config.cameras_over_limit), ["unplaced", "page1"]);

        // A larger tier: the rest run too.
        let promoted = promote_held(&mut config, 32);
        assert_eq!(ids(&promoted), ["unplaced", "page1"]);
        assert!(config.cameras_over_limit.is_empty());
    }

    #[test]
    fn a_lower_limit_never_holds_back_a_running_camera() {
        let mut config = AppConfig {
            cameras: numbered(20),
            cameras_over_limit: vec![camera("held", None)],
            ..AppConfig::default()
        };
        assert!(promote_held(&mut config, FREE_CAMERA_LIMIT).is_empty());
        assert_eq!(config.cameras.len(), 20, "all running cameras stay");
        assert_eq!(ids(&config.cameras_over_limit), ["held"]);
    }

    #[test]
    fn held_cameras_survive_a_save_and_load() {
        let path = std::env::temp_dir().join(format!("nw-edition-{}.json", uuid::Uuid::new_v4()));
        let config = AppConfig {
            cameras: numbered(FREE_CAMERA_LIMIT + 2),
            cameras_over_limit: vec![camera("held", None)],
            ..AppConfig::default()
        };
        config.save(&path).unwrap();
        let loaded = AppConfig::load_or_default(&path).unwrap();
        assert_eq!(
            loaded.cameras.len(),
            FREE_CAMERA_LIMIT + 2,
            "none held back"
        );
        assert_eq!(ids(&loaded.cameras_over_limit), ["held"]);
        loaded.save(&path).unwrap();
        let again = AppConfig::load_or_default(&path).unwrap();
        assert_eq!(again.cameras.len(), FREE_CAMERA_LIMIT + 2);
        assert_eq!(again.cameras_over_limit.len(), 1);
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn the_refusal_says_where_to_upgrade() {
        let error = limit_reached(16);
        assert_eq!(error.code, CAMERA_LIMIT_REACHED);
        assert!(error.message.contains("16 cameras"));
        assert!(error.message.contains("keep running"));
        let data = error.data.unwrap();
        assert_eq!(data["pricing_url"], PRICING_URL);
        assert_eq!(data["camera_limit"], 16);
    }
}
