//! IPC handler for `floor_plans.*` ([`crate::floor_plans`]).
//!
//! Methods (`list` and `image` for viewers, the rest for administrators;
//! a camera-limited user sees only plans holding their cameras, see
//! [`crate::accounts::access::filter_result`]):
//!   floor_plans.list:   {} → {plans: [FloorPlan]}; markers only of the
//!                       cameras this recorder runs
//!   floor_plans.image:  {id} → {id, format, width, height, data_b64, camera_ids}
//!   floor_plans.add:    {name, image_b64} (PNG or JPEG) → FloorPlan
//!   floor_plans.update: {id, name?, markers?: [{camera_id, x, y, angle?}],
//!                       camera_size?} → FloorPlan (`camera_size`: percent)
//!   floor_plans.remove: {id} → {}
//!
//! The web portal cannot call them (its requests are allowlisted).

use std::collections::HashSet;
use std::sync::Arc;

use base64::engine::general_purpose::STANDARD;
use base64::Engine as _;
use nw_core::ipc::RpcError;
use nw_core::json::ValueExt;
use serde_json::{json, Map, Value};
use tokio::sync::RwLock;

use crate::app_state::AppState;
use crate::floor_plans::{
    self, FloorPlan, FloorPlanError, MarkerInput, PlansFile, Store, MAX_IMAGE_BYTES, MAX_PLANS,
};

pub struct FloorPlansHandler {
    state: Arc<RwLock<AppState>>,
}

/// What a request needs to know of the configuration (copied out of the lock).
struct Cameras {
    /// Cameras that run: the ones that may be placed and are shown.
    running: HashSet<String>,
    /// Every configured camera, those held over the camera limit included.
    all: HashSet<String>,
}

impl FloorPlansHandler {
    pub fn new(state: Arc<RwLock<AppState>>) -> Self {
        Self { state }
    }

    pub async fn dispatch(&self, method: &str, params: &Value) -> Result<Value, RpcError> {
        let (dir, cameras) = {
            let st = self.state.read().await;
            let cameras = Cameras {
                running: st.config.cameras.iter().map(|c| c.id.clone()).collect(),
                all: st
                    .config
                    .all_camera_ids()
                    .into_iter()
                    .map(str::to_owned)
                    .collect(),
            };
            (floor_plans::dir_for(&st.config_path), cameras)
        };
        let method = method.to_owned();
        let params = params.clone();
        tokio::task::spawn_blocking(move || {
            Store::new(dir).locked(|store| run(store, &method, &params, &cameras))
        })
        .await
        .map_err(|error| RpcError::internal(error.to_string()))?
    }
}

fn rpc_error(error: FloorPlanError) -> RpcError {
    match error {
        FloorPlanError::Invalid(_) | FloorPlanError::NotFound => {
            RpcError::invalid_params(error.to_string())
        }
        FloorPlanError::Corrupt(_) | FloorPlanError::Io(_) => {
            tracing::warn!(%error, "Floor plans request failed");
            RpcError::internal(error.to_string())
        }
    }
}

fn run(store: &Store, method: &str, params: &Value, cameras: &Cameras) -> Result<Value, RpcError> {
    match method {
        "floor_plans.list" => {
            let file = store.load().map_err(rpc_error)?;
            let plans: Vec<FloorPlan> = file
                .plans
                .into_iter()
                .map(|plan| shown(plan, cameras))
                .collect();
            Ok(json!({ "plans": plans }))
        }
        "floor_plans.image" => {
            let file = store.load().map_err(rpc_error)?;
            let plan = find(&file, params)?;
            let data = store.read_image(plan).map_err(rpc_error)?;
            let plan = shown(plan.clone(), cameras);
            Ok(json!({
                "id": plan.id,
                "format": plan.image.format,
                "width": plan.image.width,
                "height": plan.image.height,
                "data_b64": STANDARD.encode(data),
                "camera_ids": plan.markers.iter().map(|m| &m.camera_id).collect::<Vec<_>>(),
            }))
        }
        "floor_plans.add" => add(store, params, cameras),
        "floor_plans.update" => update(store, params, cameras),
        "floor_plans.remove" => {
            let mut file = store.load().map_err(rpc_error)?;
            let id = find(&file, params)?.id.clone();
            file.plans.retain(|plan| plan.id != id);
            store.save(&file).map_err(rpc_error)?;
            store.remove_unused_images(&file);
            tracing::info!(plan_id = %id, "Floor plan removed");
            Ok(json!({}))
        }
        _ => Err(RpcError::method_not_found()),
    }
}

/// A plan as clients see it: markers of running cameras only.
fn shown(mut plan: FloorPlan, cameras: &Cameras) -> FloorPlan {
    plan.markers
        .retain(|marker| cameras.running.contains(&marker.camera_id));
    plan
}

fn find<'a>(file: &'a PlansFile, params: &Value) -> Result<&'a FloorPlan, RpcError> {
    let id = params
        .at("id")
        .as_str()
        .ok_or_else(|| RpcError::invalid_params("Missing 'id'"))?;
    file.plans
        .iter()
        .find(|plan| plan.id == id)
        .ok_or_else(|| rpc_error(FloorPlanError::NotFound))
}

fn name_param(params: &Value) -> Result<String, RpcError> {
    let name = params
        .at("name")
        .as_str()
        .ok_or_else(|| RpcError::invalid_params("Missing 'name'"))?;
    floor_plans::validate_name(name).map_err(rpc_error)
}

fn add(store: &Store, params: &Value, cameras: &Cameras) -> Result<Value, RpcError> {
    let name = name_param(params)?;
    let encoded = params
        .at("image_b64")
        .as_str()
        .ok_or_else(|| RpcError::invalid_params("Missing 'image_b64'"))?;
    // Base64 is 4 characters per 3 bytes: refuse a long one before decoding it.
    if encoded.len() > MAX_IMAGE_BYTES.div_ceil(3) * 4 {
        return Err(rpc_error(FloorPlanError::Invalid(format!(
            "The image is larger than {} MB",
            MAX_IMAGE_BYTES / (1024 * 1024)
        ))));
    }
    let data = STANDARD
        .decode(encoded)
        .map_err(|_| RpcError::invalid_params("The image could not be read"))?;
    let image = floor_plans::inspect_image(&data).map_err(rpc_error)?;
    let mut file = store.load().map_err(rpc_error)?;
    if file.plans.len() >= MAX_PLANS {
        return Err(rpc_error(FloorPlanError::Invalid(format!(
            "This recorder already has {MAX_PLANS} floor plans"
        ))));
    }
    let plan = FloorPlan {
        id: uuid::Uuid::new_v4().to_string(),
        name,
        image,
        markers: Vec::new(),
        camera_size: None,
        extra: Map::new(),
    };
    store
        .write_image(&plan.id, plan.image.format, &data)
        .map_err(rpc_error)?;
    file.plans.push(plan.clone());
    if let Err(error) = store.save(&file) {
        file.plans.pop();
        store.remove_unused_images(&file);
        return Err(rpc_error(error));
    }
    tracing::info!(plan_id = %plan.id, width = plan.image.width, height = plan.image.height, "Floor plan added");
    to_value(shown(plan, cameras))
}

fn update(store: &Store, params: &Value, cameras: &Cameras) -> Result<Value, RpcError> {
    let name = match params.get("name") {
        Some(Value::Null) | None => None,
        Some(_) => Some(name_param(params)?),
    };
    let markers: Option<Vec<MarkerInput>> =
        match params.get("markers") {
            Some(Value::Null) | None => None,
            Some(raw) => Some(serde_json::from_value(raw.clone()).map_err(|e| {
                RpcError::invalid_params(format!("Invalid cameras on the plan: {e}"))
            })?),
        };
    let camera_size = match params.get("camera_size") {
        Some(Value::Null) | None => None,
        Some(raw) => {
            let percent = raw
                .as_u64()
                .and_then(|percent| u16::try_from(percent).ok())
                .ok_or_else(|| RpcError::invalid_params("Invalid 'camera_size'"))?;
            Some(floor_plans::validate_camera_size(percent).map_err(rpc_error)?)
        }
    };
    let mut file = store.load().map_err(rpc_error)?;
    let id = find(&file, params)?.id.clone();
    let Some(plan) = file.plans.iter_mut().find(|plan| plan.id == id) else {
        return Err(rpc_error(FloorPlanError::NotFound));
    };
    if let Some(name) = name {
        plan.name = name;
    }
    if camera_size.is_some() {
        plan.camera_size = camera_size;
    }
    match markers {
        Some(input) => {
            let mut next = floor_plans::validate_markers(input, &cameras.running, &plan.markers)
                .map_err(rpc_error)?;
            // Cameras held over the camera limit are not shown, so a client
            // cannot send them back: keep where they were.
            let held = plan.markers.iter().filter(|old| {
                cameras.all.contains(&old.camera_id)
                    && !cameras.running.contains(&old.camera_id)
                    && next.iter().all(|new| new.camera_id != old.camera_id)
            });
            next.extend(held.cloned().collect::<Vec<_>>());
            if next.len() > floor_plans::MAX_MARKERS {
                return Err(rpc_error(FloorPlanError::Invalid(format!(
                    "A floor plan holds at most {} cameras",
                    floor_plans::MAX_MARKERS
                ))));
            }
            plan.markers = next;
        }
        // Cameras removed from the recorder leave the plan when it is saved.
        None => plan
            .markers
            .retain(|marker| cameras.all.contains(&marker.camera_id)),
    }
    let plan = plan.clone();
    store.save(&file).map_err(rpc_error)?;
    tracing::info!(plan_id = %plan.id, markers = plan.markers.len(), "Floor plan changed");
    to_value(shown(plan, cameras))
}

fn to_value(plan: FloorPlan) -> Result<Value, RpcError> {
    serde_json::to_value(plan).map_err(|e| RpcError::internal(e.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::AppConfig;
    use crate::floor_plans::dir_for as plans_dir;
    use crate::floor_plans::tests::{jpeg, png};
    use crate::pipeline::hwaccel::HwAccelKind;
    use nw_core::camera::CameraConfig;
    use std::path::PathBuf;

    struct Sandbox {
        root: PathBuf,
        config_path: PathBuf,
        handler: FloorPlansHandler,
        state: Arc<RwLock<AppState>>,
    }

    impl Drop for Sandbox {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }

    fn camera(id: &str) -> CameraConfig {
        let mut camera = CameraConfig::new(id, "rtsp://example.invalid/stream");
        camera.id = id.into();
        camera
    }

    fn sandbox() -> Sandbox {
        let root = std::env::temp_dir().join(format!("nw-floor-handler-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        let config_path = root.join("config.json");
        let config = AppConfig {
            cameras: vec![camera("gate"), camera("hall")],
            cameras_over_limit: vec![camera("held")],
            ..AppConfig::default()
        };
        config.save(&config_path).unwrap();
        let state = Arc::new(RwLock::new(AppState::with_database(
            config,
            config_path.clone(),
            HwAccelKind::Software,
            crate::db::connection::open_in_memory().unwrap(),
        )));
        Sandbox {
            root,
            config_path,
            handler: FloorPlansHandler::new(Arc::clone(&state)),
            state,
        }
    }

    impl Sandbox {
        async fn call(&self, method: &str, params: Value) -> Result<Value, RpcError> {
            self.handler.dispatch(method, &params).await
        }

        async fn add(&self, name: &str, image: &[u8]) -> Value {
            self.call(
                "floor_plans.add",
                json!({"name": name, "image_b64": STANDARD.encode(image)}),
            )
            .await
            .unwrap()
        }
    }

    #[tokio::test]
    async fn a_plan_is_added_listed_placed_renamed_and_removed_without_touching_the_config() {
        let sb = sandbox();
        let config_before = std::fs::read(&sb.config_path).unwrap();
        assert_eq!(
            sb.call("floor_plans.list", json!({})).await.unwrap(),
            json!({"plans": []})
        );
        let plan = sb.add("  Ground floor ", &png(1600, 900)).await;
        let id = plan["id"].as_str().unwrap().to_owned();
        assert_eq!(plan["name"], "Ground floor");
        assert_eq!(
            plan["image"],
            json!({"format": "png", "width": 1600, "height": 900, "bytes": png(1600, 900).len()})
        );
        let image_file = plans_dir(&sb.config_path).join(format!("{id}.png"));
        assert_eq!(std::fs::read(&image_file).unwrap(), png(1600, 900));

        let placed = sb
            .call(
                "floor_plans.update",
                json!({"id": id, "markers": [
                    {"camera_id": "gate", "x": 0.25, "y": 0.5, "angle": 90},
                    {"camera_id": "hall", "x": 1, "y": 0}
                ]}),
            )
            .await
            .unwrap();
        assert_eq!(placed["markers"][0]["angle"], 90);
        assert!(placed["markers"][1].get("angle").is_none());
        let renamed = sb
            .call("floor_plans.update", json!({"id": id, "name": "Lobby"}))
            .await
            .unwrap();
        assert_eq!(renamed["name"], "Lobby");
        assert_eq!(renamed["markers"].as_array().unwrap().len(), 2);

        // Another handler on the same recorder (a restart, another client).
        let again = FloorPlansHandler::new(Arc::clone(&sb.state));
        let listed = again
            .dispatch("floor_plans.list", &json!({}))
            .await
            .unwrap();
        assert_eq!(listed["plans"][0], renamed);

        let image = sb
            .call("floor_plans.image", json!({"id": id}))
            .await
            .unwrap();
        assert_eq!(
            STANDARD
                .decode(image["data_b64"].as_str().unwrap())
                .unwrap(),
            png(1600, 900)
        );
        assert_eq!(image["camera_ids"], json!(["gate", "hall"]));

        sb.call("floor_plans.remove", json!({"id": id}))
            .await
            .unwrap();
        assert!(!image_file.exists());
        assert_eq!(
            sb.call("floor_plans.list", json!({})).await.unwrap(),
            json!({"plans": []})
        );
        assert_eq!(std::fs::read(&sb.config_path).unwrap(), config_before);
    }

    #[tokio::test]
    async fn each_plan_keeps_its_own_camera_size() {
        let sb = sandbox();
        let big = sb.add("Campus", &png(100, 100)).await;
        let small = sb.add("Lobby", &png(100, 100)).await;
        assert!(big.get("camera_size").is_none());
        let id = big["id"].as_str().unwrap();
        let place = json!([{"camera_id": "gate", "x": 0.5, "y": 0.5, "angle": 37}]);
        sb.call("floor_plans.update", json!({"id": id, "markers": place}))
            .await
            .unwrap();
        for size in [40, 300, 60] {
            let sized = sb
                .call("floor_plans.update", json!({"id": id, "camera_size": size}))
                .await
                .unwrap();
            assert_eq!(sized["camera_size"], size);
            assert_eq!(sized["markers"], place);
        }
        for bad in [
            json!(39),
            json!(301),
            json!(-60),
            json!(70_000),
            json!("60"),
            json!(60.5),
        ] {
            let params = json!({"id": id, "camera_size": bad, "name": "Not stored"});
            assert!(
                sb.call("floor_plans.update", params).await.is_err(),
                "{bad}"
            );
        }
        // A change of something else keeps it, and the other plan has its own.
        sb.call("floor_plans.update", json!({"id": id, "name": "Site"}))
            .await
            .unwrap();
        let listed = sb.call("floor_plans.list", json!({})).await.unwrap();
        assert_eq!(listed["plans"][0]["name"], "Site");
        assert_eq!(listed["plans"][0]["camera_size"], 60);
        assert_eq!(listed["plans"][1]["id"], small["id"]);
        assert!(listed["plans"][1].get("camera_size").is_none());
    }

    #[tokio::test]
    async fn bad_images_names_and_markers_store_nothing() {
        let sb = sandbox();
        for params in [
            json!({"name": "A", "image_b64": STANDARD.encode(b"GIF89a....")}),
            json!({"name": "A", "image_b64": "not base64 !"}),
            json!({"name": "A", "image_b64": "A".repeat(MAX_IMAGE_BYTES / 3 * 4 + 8)}),
            json!({"name": "A", "image_b64": STANDARD.encode(png(20000, 10))}),
            json!({"name": "", "image_b64": STANDARD.encode(png(100, 100))}),
            json!({"name": "A"}),
            json!({"image_b64": STANDARD.encode(png(100, 100))}),
        ] {
            assert!(
                sb.call("floor_plans.add", params.clone()).await.is_err(),
                "{params}"
            );
        }
        assert!(!plans_dir(&sb.config_path).exists());

        let plan = sb.add("Yard", &jpeg(800, 600)).await;
        let id = plan["id"].as_str().unwrap();
        assert_eq!(plan["image"]["format"], "jpeg");
        assert!(plans_dir(&sb.config_path)
            .join(format!("{id}.jpg"))
            .exists());
        for params in [
            json!({"id": id, "markers": [{"camera_id": "nope", "x": 0.5, "y": 0.5}]}),
            json!({"id": id, "markers": [{"camera_id": "held", "x": 0.5, "y": 0.5}]}),
            json!({"id": id, "markers": [{"camera_id": "gate", "x": 2, "y": 0.5}]}),
            json!({"id": id, "markers": [{"camera_id": "gate", "x": 0.5, "y": 0.5, "angle": -1}]}),
            json!({"id": id, "markers": "gate"}),
            json!({"id": id, "name": " "}),
        ] {
            assert!(
                sb.call("floor_plans.update", params.clone()).await.is_err(),
                "{params}"
            );
        }
        let listed = sb.call("floor_plans.list", json!({})).await.unwrap();
        assert_eq!(listed["plans"][0]["markers"], json!([]));
        assert_eq!(listed["plans"][0]["name"], "Yard");
    }

    #[tokio::test]
    async fn ids_from_a_request_never_name_a_file() {
        let sb = sandbox();
        sb.add("Ground", &png(100, 100)).await;
        let outside = sb.root.join("victim.png");
        std::fs::write(&outside, b"keep").unwrap();
        for id in [
            json!("../victim"),
            json!("..\\victim"),
            json!(sb.root.join("victim").to_string_lossy()),
            json!(uuid::Uuid::new_v4().to_string()),
            json!(""),
            json!(7),
            Value::Null,
        ] {
            for method in [
                "floor_plans.image",
                "floor_plans.remove",
                "floor_plans.update",
            ] {
                assert!(
                    sb.call(method, json!({"id": id.clone(), "name": "x"}))
                        .await
                        .is_err(),
                    "{method} {id}"
                );
            }
        }
        assert_eq!(std::fs::read(&outside).unwrap(), b"keep");
        let listed = sb.call("floor_plans.list", json!({})).await.unwrap();
        assert_eq!(listed["plans"][0]["name"], "Ground");
        assert!(sb.call("floor_plans.rename", json!({})).await.is_err());
    }

    #[tokio::test]
    async fn removed_cameras_leave_their_plans_and_held_cameras_keep_their_place() {
        let sb = sandbox();
        let plan = sb.add("Ground", &png(100, 100)).await;
        let id = plan["id"].as_str().unwrap().to_owned();
        sb.call(
            "floor_plans.update",
            json!({"id": id, "markers": [
                {"camera_id": "gate", "x": 0.1, "y": 0.1},
                {"camera_id": "hall", "x": 0.2, "y": 0.2}
            ]}),
        )
        .await
        .unwrap();
        // The "held" camera runs for a while (e.g. another camera was removed
        // and it moved under the limit), is placed, then is held again.
        {
            let mut st = sb.state.write().await;
            let held = st.config.cameras_over_limit.remove(0);
            st.config.cameras.push(held);
        }
        sb.call(
            "floor_plans.update",
            json!({"id": id, "markers": [
                {"camera_id": "gate", "x": 0.1, "y": 0.1},
                {"camera_id": "hall", "x": 0.2, "y": 0.2},
                {"camera_id": "held", "x": 0.3, "y": 0.3}
            ]}),
        )
        .await
        .unwrap();
        {
            let mut st = sb.state.write().await;
            let held = st.config.cameras.pop().unwrap();
            st.config.cameras_over_limit.push(held);
            // And "hall" is removed from the recorder.
            st.config.cameras.retain(|camera| camera.id != "hall");
        }
        let listed = sb.call("floor_plans.list", json!({})).await.unwrap();
        assert_eq!(
            listed["plans"][0]["markers"],
            json!([{"camera_id": "gate", "x": 0.1, "y": 0.1}])
        );
        // A client moves the camera it sees: the held one keeps its place,
        // the removed one is gone from the file too.
        sb.call(
            "floor_plans.update",
            json!({"id": id, "markers": [{"camera_id": "gate", "x": 0.5, "y": 0.5}]}),
        )
        .await
        .unwrap();
        let stored = Store::new(plans_dir(&sb.config_path)).load().unwrap();
        let ids: Vec<_> = stored.plans[0]
            .markers
            .iter()
            .map(|m| m.camera_id.as_str())
            .collect();
        assert_eq!(ids, ["gate", "held"]);
    }

    #[tokio::test]
    async fn a_broken_list_file_is_reported_and_never_overwritten() {
        let sb = sandbox();
        let dir = plans_dir(&sb.config_path);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("plans.json"), "{ broken").unwrap();
        let error = sb.call("floor_plans.list", json!({})).await.unwrap_err();
        assert!(
            error.message.contains("could not be read"),
            "{}",
            error.message
        );
        let params = json!({"name": "A", "image_b64": STANDARD.encode(png(100, 100))});
        assert!(sb.call("floor_plans.add", params).await.is_err());
        assert_eq!(
            std::fs::read_to_string(dir.join("plans.json")).unwrap(),
            "{ broken"
        );
    }

    #[tokio::test]
    async fn the_number_of_plans_is_limited() {
        let sb = sandbox();
        let dir = plans_dir(&sb.config_path);
        let store = Store::new(dir.clone());
        let one = sb.add("One", &png(100, 100)).await;
        let mut file = store.load().unwrap();
        let template: FloorPlan = serde_json::from_value(one).unwrap();
        while file.plans.len() < MAX_PLANS {
            let mut plan = template.clone();
            plan.id = uuid::Uuid::new_v4().to_string();
            file.plans.push(plan);
        }
        store.save(&file).unwrap();
        let error = sb
            .call(
                "floor_plans.add",
                json!({"name": "Too many", "image_b64": STANDARD.encode(png(100, 100))}),
            )
            .await
            .unwrap_err();
        assert!(
            error.message.contains("50 floor plans"),
            "{}",
            error.message
        );
        // Only the first plan's image was ever written.
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 2);
    }
}
