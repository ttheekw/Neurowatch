//! What each role may call, and what a camera-limited user sees.
//!
//! With accounts on, the IPC server asks [`required_role`] for each request
//! (methods not listed need an admin), refuses requests that name a camera
//! the user may not use ([`check_cameras`]), and removes other cameras from
//! what lists return ([`filter_result`]).

use serde_json::Value;

use super::{Role, Session};

/// Methods anyone may call without signing in: the sign-in itself, and
/// status reads the tray shows (no pictures, settings or secrets).
/// `auth.login_code` is the sign-in's second step: the caller has no session
/// yet, only the challenge a right password gave, which is single-use,
/// short-lived, bound to one user and ends after a few wrong codes.
/// `cloud.key_handover` carries its own proof that the caller runs as this
/// recorder's OS account (it can read the account's private folder and key
/// file); the tray, which never signs in, makes it.
pub fn open(method: &str) -> bool {
    matches!(
        method,
        "system.status"
            | "system.capabilities"
            | "auth.login"
            | "auth.login_code"
            | "auth.logout"
            | "auth.status"
            // Single sign-on: start, follow and cancel a browser sign-in.
            | "auth.oidc_begin"
            | "auth.oidc_poll"
            | "auth.oidc_cancel"
            // SAML single sign-on: likewise.
            | "auth.saml_begin"
            | "auth.saml_poll"
            | "auth.saml_cancel"
            | "camera.status_all"
            | "recording.status_all"
            | "stats.get_performance"
            | "cloud.status"
            | "cloud.key_handover"
    )
}

/// The least role that may call `method`.
pub fn required_role(method: &str) -> Role {
    const VIEWER: &[&str] = &[
        "config.get",
        "camera.list",
        "camera.codec_all",
        "camera.stream_info_all",
        "stats.stream_health",
        "camera.set_stream",
        "view.update",
        "view.release",
        "events.list",
        "events.sources",
        "events.get",
        "events.open",
        "events.wait",
        "events.thumbnail",
        "events.acknowledge",
        "snapshot.capture",
        "motion.status",
        // A camera's picture health and its before / after pictures; asking
        // for a check is an operator's, confirming the view an admin's.
        "picture_health.status",
        "plugins.cameras",
        "plugins.overlays",
        "plugins.history",
        "plugins.pages",
        "plugins.web.request",
        "plugins.web.read",
        "recording.list_segments",
        "recording.policy_status",
        "alerts.desktop",
        // Floor plans are seen by viewers; adding and changing them is admin.
        "floor_plans.list",
        "floor_plans.image",
        // Restreaming addresses and status are seen by viewers (to copy an
        // address into a TV or player); `restream.update` is admin.
        "restream.get",
        "restream.status",
        // Their pictures on the video wall, as `view.update` for cameras.
        "restream.watch",
        "accounts.me",
        "auth.change_password",
        // A user's own two-step sign-in (`accounts.reset_two_step`, for
        // another user, needs an admin).
        "auth.two_step_begin",
        "auth.two_step_confirm",
        "auth.two_step_recovery_codes",
        "auth.two_step_disable",
    ];
    const OPERATOR: &[&str] = &[
        "events.bookmark",
        "events.update_bookmark",
        "recording.start",
        "recording.stop",
        "camera.set_positions",
        "restream.place_tiles",
        "restream.play_tile",
        "picture_health.check_now",
    ];
    if VIEWER.contains(&method) || method.starts_with("playback.") || method.starts_with("viewer.")
    {
        Role::Viewer
    } else if OPERATOR.contains(&method)
        || method.starts_with("ptz.")
        || (method.starts_with("talk.") && method != "talk.set_format")
        || method.starts_with("export.")
    {
        Role::Operator
    } else {
        Role::Admin
    }
}

/// Camera ids a request names.
fn named_cameras(method: &str, params: &Value) -> Vec<String> {
    let mut ids = Vec::new();
    for key in ["camera_id", "audio_camera_id"] {
        if let Some(id) = params.get(key).and_then(Value::as_str) {
            ids.push(id.to_owned());
        }
    }
    for key in ["camera_ids", "cameras"] {
        if let Some(list) = params.get(key).and_then(Value::as_array) {
            ids.extend(list.iter().filter_map(Value::as_str).map(str::to_owned));
        }
    }
    // camera.* and recording.* methods name their camera as `id`; reading
    // only camera.* let a camera-limited operator stop recording on any
    // camera (vulnerability checklist R4).
    if method.starts_with("camera.") || method.starts_with("recording.") {
        if let Some(id) = params.get("id").and_then(Value::as_str) {
            ids.push(id.to_owned());
        }
    }
    // camera.set_positions takes a list of {id, wall_position}.
    if method == "camera.set_positions" {
        if let Some(entries) = params.as_array() {
            ids.extend(
                entries
                    .iter()
                    .filter_map(|entry| entry.get("id").and_then(Value::as_str))
                    .map(str::to_owned),
            );
        }
    }
    ids
}

/// Refuse a request naming a camera the user may not use; a camera-limited
/// user's event queries are limited to their cameras.
pub fn check_cameras(session: &Session, method: &str, params: &mut Value) -> Result<(), String> {
    if session.cameras.is_empty() {
        return Ok(());
    }
    if let Some(denied) = named_cameras(method, params)
        .into_iter()
        .find(|id| !session.sees(id))
    {
        return Err(format!("you may not use camera '{denied}'"));
    }
    // A smart stream may show any camera: none for a camera-limited user.
    if matches!(method, "restream.place_tiles" | "restream.play_tile") {
        return Err("you may not use smart streams".into());
    }
    if method == "restream.watch" {
        if let Some(object) = params.as_object_mut() {
            object.insert("ids".into(), serde_json::json!([]));
            object.remove("open");
        }
    }
    if matches!(method, "events.list" | "export.pack_cameras")
        && params
            .get("camera_ids")
            .and_then(Value::as_array)
            .is_none_or(Vec::is_empty)
    {
        if let Some(object) = params.as_object_mut() {
            object.insert("camera_ids".into(), serde_json::json!(session.cameras));
        }
    }
    Ok(())
}

/// An item that names one camera, kept only for that camera's users.
fn keep_camera(session: &Session, item: &Value) -> bool {
    item.get("camera_id")
        .and_then(Value::as_str)
        .is_some_and(|id| session.sees(id))
}

fn keep_event(session: &Session, event: &Value) -> bool {
    match event.get("camera_id").and_then(Value::as_str) {
        Some(id) => session.sees(id),
        // Recorder-wide events (drive full, recorder started) are for all.
        None => true,
    }
}

/// A restreaming status (`restream.status`, the `status` of `restream.get`)
/// for a camera-limited user: only their cameras' streams, never the
/// combined streams (which may show any camera), and a client total of those.
fn limit_restream_status(session: &Session, status: &mut Value) {
    let total = status
        .get_mut("streams")
        .and_then(Value::as_array_mut)
        .map(|streams| {
            streams.retain(|stream| {
                stream.get("kind").and_then(Value::as_str) == Some("camera")
                    && keep_camera(session, stream)
            });
            streams
                .iter()
                .filter_map(|stream| stream.get("clients").and_then(Value::as_u64))
                .sum::<u64>()
        });
    if let (Some(total), Some(fields)) = (total, status.as_object_mut()) {
        fields.insert("total_clients".into(), total.into());
    }
}

/// A result with other cameras removed, or `Err` for an event of a camera
/// the user may not see.
pub fn filter_result(session: &Session, method: &str, mut result: Value) -> Result<Value, String> {
    // Camera access does not grant access to the camera's own credentials.
    // Apply this even to non-admin users who may see every camera.
    if method == "camera.list" && session.role != Role::Admin {
        if let Some(cameras) = result.as_array_mut() {
            for camera in cameras {
                crate::camera_credentials::redact_passwords(camera);
                if let Some(fields) = camera.as_object_mut() {
                    fields.remove("username");
                }
            }
        }
    }
    // The restreaming login's user name is for administrators only (its
    // password never leaves the recorder).
    if method == "restream.get" && session.role != Role::Admin {
        if let Some(access) = result
            .pointer_mut("/config/access")
            .and_then(Value::as_object_mut)
        {
            access.remove("username");
        }
        // Those of the combined streams likewise.
        let streams = result.get_mut("streams").and_then(Value::as_array_mut);
        for stream in streams.into_iter().flatten() {
            if let Some(access) = stream.get_mut("access").and_then(Value::as_object_mut) {
                access.remove("username");
            }
        }
    }
    if session.cameras.is_empty() {
        return Ok(result);
    }
    match method {
        "camera.list" => {
            if let Some(list) = result.as_array_mut() {
                list.retain(|camera| {
                    camera
                        .get("id")
                        .and_then(Value::as_str)
                        .is_some_and(|id| session.sees(id))
                });
            }
        }
        "camera.status_all"
        | "camera.codec_all"
        | "camera.stream_info_all"
        | "recording.status_all"
        | "recording.policy_status"
        | "camera.security.report_all" => {
            if let Some(map) = result.as_object_mut() {
                map.retain(|id, _| session.sees(id));
            }
        }
        "motion.status" | "plugins.cameras" | "events.sources" | "picture_health.status" => {
            if let Some(map) = result.get_mut("cameras").and_then(Value::as_object_mut) {
                map.retain(|id, _| session.sees(id));
            }
        }
        "plugins.overlays" | "plugins.history" => {
            let key = if method == "plugins.history" {
                "drawings"
            } else {
                "overlays"
            };
            if let Some(list) = result.get_mut(key).and_then(Value::as_array_mut) {
                list.retain(|overlay| {
                    overlay
                        .get("camera_id")
                        .and_then(Value::as_str)
                        .is_some_and(|id| session.sees(id))
                });
            }
            if let Some(map) = result.get_mut("figures").and_then(Value::as_object_mut) {
                map.retain(|id, _| session.sees(id));
            }
        }
        "stats.get_performance" | "stats.stream_health" => {
            for key in [
                "stream_health",
                "stream_connections",
                "plugin_stream_consumers",
            ] {
                if let Some(rows) = result.get_mut(key).and_then(Value::as_array_mut) {
                    rows.retain(|row| {
                        row.get("camera_id")
                            .and_then(Value::as_str)
                            .is_some_and(|id| session.sees(id))
                    });
                }
            }
        }
        "events.list" | "events.open" => {
            if let Some(list) = result.get_mut("events").and_then(Value::as_array_mut) {
                list.retain(|event| keep_event(session, event));
            }
        }
        "events.wait" => {
            if let Some(list) = result.get_mut("notices").and_then(Value::as_array_mut) {
                list.retain(|notice| {
                    notice
                        .get("event")
                        .is_none_or(|event| keep_event(session, event))
                });
            }
        }
        "events.get" if !keep_event(session, &result) => {
            return Err("you may not see this camera's events".into());
        }
        // Why an event of a camera the user may not see did or did not alert.
        "alerts.explain" if !keep_event(session, &result) => {
            return Err("you may not see this camera's events".into());
        }
        // A camera-limited user learns nothing about another camera's export,
        // nor about an evidence pack holding one of another's cameras.
        "export.verify" => {
            let camera = result
                .pointer("/manifest/camera/id")
                .and_then(Value::as_str);
            let pack_cameras = result
                .pointer("/manifest/cameras")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .map(|camera| camera.get("id").and_then(Value::as_str));
            let hidden = camera.into_iter().map(Some).chain(pack_cameras).any(|id| {
                // A pack camera without an id names nothing the user may see.
                id.is_none_or(|id| !session.sees(id))
            });
            if hidden {
                return Err("you may not see this camera's exports".into());
            }
        }
        "export.pack_list" => {
            if let Some(packs) = result.as_array_mut() {
                packs.retain(|pack| {
                    pack.get("camera_ids")
                        .and_then(Value::as_array)
                        .is_some_and(|ids| {
                            ids.iter()
                                .all(|id| id.as_str().is_some_and(|id| session.sees(id)))
                        })
                });
            }
        }
        "export.pack_cameras" => {
            if let Some(list) = result.get_mut("cameras").and_then(Value::as_array_mut) {
                list.retain(|camera| {
                    camera
                        .get("id")
                        .and_then(Value::as_str)
                        .is_some_and(|id| session.sees(id))
                });
            }
        }
        "export.list" => {
            if let Some(jobs) = result.as_array_mut() {
                jobs.retain(|job| {
                    job.get("camera_id")
                        .and_then(Value::as_str)
                        .is_some_and(|id| session.sees(id))
                });
            }
        }
        "talk.status" => {
            // Who is talking on a camera the user may not see stays unsaid.
            let hidden = result
                .get("camera_id")
                .and_then(Value::as_str)
                .is_some_and(|id| !session.sees(id));
            if hidden {
                return Ok(Value::Null);
            }
        }
        "alerts.desktop" => {
            if let Some(list) = result.get_mut("alerts").and_then(Value::as_array_mut) {
                *list = std::mem::take(list)
                    .into_iter()
                    .filter_map(|alert| crate::alerts::seen_by(alert, |id| session.sees(id)))
                    .collect();
            }
        }
        // Only plans holding one of the user's cameras, with only those.
        "floor_plans.list" => {
            if let Some(plans) = result.get_mut("plans").and_then(Value::as_array_mut) {
                for plan in plans.iter_mut() {
                    if let Some(markers) = plan.get_mut("markers").and_then(Value::as_array_mut) {
                        markers.retain(|marker| keep_camera(session, marker));
                    }
                }
                plans.retain(|plan| {
                    plan.get("markers")
                        .and_then(Value::as_array)
                        .is_some_and(|markers| !markers.is_empty())
                });
            }
        }
        "restream.status" => limit_restream_status(session, &mut result),
        "restream.watch" => {
            if let Some(tiles) = result.get_mut("tiles").and_then(Value::as_array_mut) {
                tiles.clear();
            }
            if let Some(fields) = result.as_object_mut() {
                fields.remove("opened");
            }
        }
        // Only the user's cameras' addresses; no combined stream (it may
        // show any camera), nor which cameras it shows.
        "restream.get" => {
            if let Some(status) = result.get_mut("status") {
                limit_restream_status(session, status);
            }
            if let Some(urls) = result.get_mut("urls") {
                if let Some(views) = urls.get_mut("views").and_then(Value::as_array_mut) {
                    views.clear();
                }
                if let Some(cameras) = urls.get_mut("cameras").and_then(Value::as_array_mut) {
                    cameras.retain(|camera| keep_camera(session, camera));
                }
            }
            if let Some(streams) = result.get_mut("streams").and_then(Value::as_array_mut) {
                streams.clear();
            }
        }
        "floor_plans.image" => {
            let ids = result.get_mut("camera_ids").and_then(Value::as_array_mut);
            let Some(ids) = ids else {
                return Err("you may not see this floor plan".into());
            };
            ids.retain(|id| id.as_str().is_some_and(|id| session.sees(id)));
            if ids.is_empty() {
                return Err("you may not see this floor plan".into());
            }
        }
        _ => {}
    }
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn limited() -> Session {
        Session {
            username: "ana".into(),
            role: Role::Operator,
            cameras: vec!["cam-1".into()],
        }
    }

    #[test]
    fn roles_grow_from_watching_to_operating_to_managing() {
        assert_eq!(required_role("playback.open"), Role::Viewer);
        assert_eq!(required_role("events.list"), Role::Viewer);
        assert_eq!(required_role("ptz.move"), Role::Operator);
        assert_eq!(required_role("export.start"), Role::Operator);
        assert_eq!(required_role("events.bookmark"), Role::Operator);
        assert_eq!(required_role("talk.start"), Role::Operator);
        assert_eq!(required_role("talk.set_format"), Role::Admin);
        for admin in [
            "camera.add",
            "config.set",
            "alerts.set",
            "accounts.set_user",
            "system.shutdown",
            "events.delete",
            "storage.select",
            "storage.use_folder",
            "storage.add",
            "storage.add_folder",
            "storage.remove",
            "camera.discovery.start",
            // Changing a wrong-subnet camera's address.
            "camera.discovery.ip_fix_plan",
            "camera.discovery.ip_fix",
            "camera.discovery.ip_fix_status",
            "camera.discovery.ip_fix_cancel",
            "camera.local_devices",
            // A camera's certificate trust: what it pins, and the change shown.
            "camera.certificate.status",
            "camera.certificate.reset",
            "camera.certificate.accept",
            // The security check: weak passwords and exposure are for admins.
            "camera.security.report",
            "camera.security.report_all",
            "camera.security.refresh",
            "some.future_method",
        ] {
            assert_eq!(required_role(admin), Role::Admin, "{admin}");
            assert!(!open(admin), "{admin}");
        }
        assert!(open("auth.login") && open("system.status") && !open("camera.list"));
        // A live view's plugin marker and drawings; managing plugins is admin.
        assert_eq!(required_role("plugins.cameras"), Role::Viewer);
        assert_eq!(required_role("plugins.overlays"), Role::Viewer);
        assert_eq!(required_role("plugins.history"), Role::Viewer);
        for admin in ["plugins.get", "plugins.set", "plugins.status"] {
            assert_eq!(required_role(admin), Role::Admin, "{admin}");
        }
    }

    #[test]
    fn enabling_neurowatchs_own_plugins_needs_an_admin() {
        // It adds and approves plugins: admin, by the unlisted-method rule.
        for method in [
            "plugins.official.list",
            "plugins.official.run",
            "plugins.official.job",
            "plugins.official.cancel",
        ] {
            assert_eq!(required_role(method), Role::Admin, "{method}");
            assert!(!open(method), "{method}");
        }
    }

    #[test]
    fn the_cloud_key_handover_needs_no_sign_in_but_other_cloud_methods_keep_their_rule() {
        // It carries its own proof of the caller's OS account.
        assert!(open("cloud.key_handover"));
        for method in [
            "cloud.begin",
            "cloud.unlink",
            "cloud.confirm",
            "cloud.check_in",
        ] {
            assert!(!open(method), "{method}");
            assert_eq!(required_role(method), Role::Admin, "{method}");
        }
    }

    #[test]
    fn approving_portal_devices_needs_a_local_admin() {
        // The list of approved browsers and phones, pairing codes, and every
        // change to the list: a local admin only, never without a sign-in.
        for method in [
            "cloud.devices.list",
            "cloud.devices.pair_code",
            "cloud.devices.pair_cancel",
            "cloud.devices.revoke",
            "cloud.devices.set_role",
            "cloud.devices.reset",
            "cloud.devices.add_assistant",
            "cloud.devices.set_policy",
            // A local assistant server's requests.
            "mcp.call",
        ] {
            assert!(!open(method), "{method}");
            assert_eq!(required_role(method), Role::Admin, "{method}");
        }
    }

    #[test]
    fn a_single_sign_on_is_open_and_its_settings_need_an_admin() {
        for sign_in in ["auth.oidc_begin", "auth.oidc_poll", "auth.oidc_cancel"] {
            assert!(open(sign_in), "{sign_in}");
        }
        for settings in [
            "accounts.oidc.get",
            "accounts.oidc.set",
            "accounts.oidc.test",
        ] {
            assert!(!open(settings), "{settings}");
            assert_eq!(required_role(settings), Role::Admin, "{settings}");
        }
    }

    #[test]
    fn a_saml_sign_in_is_open_and_its_settings_need_an_admin() {
        for sign_in in ["auth.saml_begin", "auth.saml_poll", "auth.saml_cancel"] {
            assert!(open(sign_in), "{sign_in}");
        }
        for settings in [
            "accounts.saml.get",
            "accounts.saml.set",
            "accounts.saml.test",
            "accounts.saml.import_metadata",
            "accounts.saml.sp_metadata",
        ] {
            assert!(!open(settings), "{settings}");
            assert_eq!(required_role(settings), Role::Admin, "{settings}");
        }
    }

    #[test]
    fn login_code_is_open_two_step_methods_need_a_session_and_reset_needs_an_admin() {
        assert!(open("auth.login_code"));
        for own in [
            "auth.two_step_begin",
            "auth.two_step_confirm",
            "auth.two_step_recovery_codes",
            "auth.two_step_disable",
        ] {
            assert!(!open(own), "{own}");
            assert_eq!(required_role(own), Role::Viewer, "{own}");
        }
        assert!(!open("accounts.reset_two_step"));
        assert_eq!(required_role("accounts.reset_two_step"), Role::Admin);
    }

    #[test]
    fn plugin_markers_and_drawings_show_only_the_users_cameras() {
        let session = limited();
        let cameras = json!({"cameras": {"cam-1": [{"plugin": "m"}], "cam-2": [{"plugin": "m"}]}});
        let shown = filter_result(&session, "plugins.cameras", cameras).unwrap();
        assert_eq!(shown["cameras"].as_object().unwrap().len(), 1);
        let overlays = json!({"seq": 4, "overlays": [{"camera_id": "cam-1"}, {"camera_id": "cam-2"}],
            "figures": {"cam-1": [{"label": "Cars"}], "cam-2": [{"label": "Cars"}]}});
        let shown = filter_result(&session, "plugins.overlays", overlays).unwrap();
        assert_eq!(shown["overlays"], json!([{"camera_id": "cam-1"}]));
        assert_eq!(shown["figures"], json!({"cam-1": [{"label": "Cars"}]}));
        let history = json!({"drawings": [{"camera_id":"cam-1"},{"camera_id":"cam-2"}]});
        assert_eq!(
            filter_result(&session, "plugins.history", history).unwrap()["drawings"],
            json!([{"camera_id":"cam-1"}])
        );
        assert!(check_cameras(
            &session,
            "plugins.history",
            &mut json!({"camera_id":"cam-2"})
        )
        .is_err());
    }

    #[test]
    fn security_non_admin_camera_lists_never_expose_credentials_even_without_camera_limits() {
        let original = json!([{
            "id": "cam-1", "username": "camera-user", "password_b64": "c2VjcmV0",
            "url": "rtsp://camera-user:main-secret@cam.invalid/main",
            "sub_url": "rtsp://sub-user:sub-secret@cam.invalid/sub",
            "streams": [{"id": "1", "url": "rtsp://stream-user:stream-secret@cam.invalid/stream"}],
            "onvif": {"device_url": "http://onvif-user:onvif-secret@cam.invalid/onvif"}
        }]);
        for role in [Role::Viewer, Role::Operator] {
            for cameras in [vec![], vec!["cam-1".into()]] {
                let session = Session {
                    role,
                    cameras,
                    ..limited()
                };
                let shown = filter_result(&session, "camera.list", original.clone()).unwrap();
                assert!(shown[0].get("username").is_none());
                assert!(shown[0].get("password_b64").is_none());
                assert_eq!(shown[0]["url"], "rtsp://cam.invalid/main");
                assert_eq!(shown[0]["sub_url"], "rtsp://cam.invalid/sub");
                assert_eq!(shown[0]["streams"][0]["url"], "rtsp://cam.invalid/stream");
                assert_eq!(shown[0]["onvif"]["device_url"], "http://cam.invalid/onvif");
                assert!(!shown.to_string().contains("secret"));
            }
        }
        let admin = Session {
            role: Role::Admin,
            cameras: vec![],
            ..limited()
        };
        assert_eq!(
            filter_result(&admin, "camera.list", original.clone()).unwrap(),
            original
        );
    }

    #[test]
    fn a_camera_limited_user_names_and_sees_only_their_cameras() {
        let session = limited();
        let mut ok = json!({"camera_id": "cam-1"});
        assert!(check_cameras(&session, "playback.open", &mut ok).is_ok());
        let mut other = json!({"camera_id": "cam-2"});
        assert!(check_cameras(&session, "playback.open", &mut other).is_err());
        let mut view = json!({"cameras": ["cam-1", "cam-2"]});
        assert!(check_cameras(&session, "view.update", &mut view).is_err());
        let mut by_id = json!({"id": "cam-2"});
        assert!(check_cameras(&session, "camera.update", &mut by_id).is_err());
        let mut query = json!({"limit": 10});
        check_cameras(&session, "events.list", &mut query).unwrap();
        assert_eq!(query["camera_ids"], json!(["cam-1"]));

        let cameras = filter_result(
            &session,
            "camera.list",
            json!([{"id": "cam-1"}, {"id": "cam-2"}]),
        )
        .unwrap();
        assert_eq!(cameras, json!([{"id": "cam-1"}]));
        let status = filter_result(
            &session,
            "camera.status_all",
            json!({"cam-1": "ok", "cam-2": "ok"}),
        )
        .unwrap();
        assert_eq!(status, json!({"cam-1": "ok"}));
        let security = filter_result(
            &session,
            "camera.security.report_all",
            json!({"cam-1": {"overall": "ok"}, "cam-2": {"overall": "critical"}}),
        )
        .unwrap();
        assert_eq!(security, json!({"cam-1": {"overall": "ok"}}));
        let mut security_of = json!({"id": "cam-2"});
        assert!(check_cameras(&session, "camera.security.report", &mut security_of).is_err());
        assert!(check_cameras(&session, "camera.security.refresh", &mut security_of).is_err());
        let events = filter_result(&session, "events.wait", json!({"notices": [
            {"event": {"camera_id": "cam-2"}}, {"event": {"camera_id": "cam-1"}}, {"event": {"camera_id": null}}
        ]}))
        .unwrap();
        assert_eq!(events["notices"].as_array().unwrap().len(), 2);
        assert!(filter_result(&session, "events.get", json!({"camera_id": "cam-2"})).is_err());
        // Diagnostics: only their own cameras' connections and health.
        for (method, key) in [
            ("stats.get_performance", "stream_connections"),
            ("stats.get_performance", "plugin_stream_consumers"),
            ("stats.stream_health", "stream_health"),
        ] {
            let mut answer = json!({});
            answer[key] = json!([{"camera_id": "cam-1"}, {"camera_id": "cam-2"}, {}]);
            assert_eq!(
                filter_result(&session, method, answer).unwrap()[key],
                json!([{"camera_id": "cam-1"}]),
                "{method} {key}"
            );
        }
        let verified =
            |camera: &str| json!({"status": "valid", "manifest": {"camera": {"id": camera}}});
        assert!(filter_result(&session, "export.verify", verified("cam-2")).is_err());
        assert!(filter_result(&session, "export.verify", verified("cam-1")).is_ok());
        assert!(filter_result(&session, "export.verify", json!({"status": "unsigned"})).is_ok());
        let everyone = Session {
            cameras: vec![],
            ..limited()
        };
        assert_eq!(
            filter_result(&everyone, "camera.list", json!([{"id": "cam-2"}])).unwrap(),
            json!([{"id": "cam-2"}])
        );
    }

    #[test]
    fn alert_explaining_snoozing_and_ignore_spots_need_an_admin_and_the_camera() {
        for method in [
            "alerts.explain",
            "alerts.snooze",
            "alerts.unsnooze",
            "alerts.add_ignore_spot",
            "alerts.remove_ignore_spot",
        ] {
            assert_eq!(required_role(method), Role::Admin, "{method}");
        }
        let session = Session {
            role: Role::Admin,
            ..limited()
        };
        for method in [
            "alerts.snooze",
            "alerts.unsnooze",
            "alerts.add_ignore_spot",
            "alerts.remove_ignore_spot",
        ] {
            let mut other = json!({"camera_id": "cam-2"});
            assert!(
                check_cameras(&session, method, &mut other).is_err(),
                "{method}"
            );
            let mut own = json!({"camera_id": "cam-1"});
            assert!(
                check_cameras(&session, method, &mut own).is_ok(),
                "{method}"
            );
        }
        let explained = |camera: Value| json!({"event_id": 1, "camera_id": camera, "summary": "…"});
        assert!(filter_result(&session, "alerts.explain", explained(json!("cam-2"))).is_err());
        assert!(filter_result(&session, "alerts.explain", explained(json!("cam-1"))).is_ok());
        assert!(filter_result(&session, "alerts.explain", explained(Value::Null)).is_ok());
    }

    #[test]
    fn evidence_packs_respect_every_camera_they_hold() {
        let session = limited();
        for method in [
            "export.pack_cameras",
            "export.pack_start",
            "export.pack_status",
            "export.pack_cancel",
            "export.pack_list",
        ] {
            assert_eq!(required_role(method), Role::Operator, "{method}");
            assert!(!open(method), "{method}");
        }
        // A pack naming another camera is refused before it starts.
        let mut both = json!({"camera_ids": ["cam-1", "cam-2"], "start_ms": 0, "end_ms": 1});
        assert!(check_cameras(&session, "export.pack_start", &mut both).is_err());
        let mut mine = json!({"camera_ids": ["cam-1"], "start_ms": 0, "end_ms": 1});
        assert!(check_cameras(&session, "export.pack_start", &mut mine).is_ok());
        // The camera list is limited to the user's cameras.
        let mut query = json!({"start_ms": 0, "end_ms": 1});
        check_cameras(&session, "export.pack_cameras", &mut query).unwrap();
        assert_eq!(query["camera_ids"], json!(["cam-1"]));
        let listed = json!({"cameras": [{"id": "cam-1"}, {"id": "cam-2"}]});
        assert_eq!(
            filter_result(&session, "export.pack_cameras", listed).unwrap(),
            json!({"cameras": [{"id": "cam-1"}]})
        );
        // Verifying a pack: every camera it holds must be the user's.
        let pack = |ids: Value| {
            let cameras: Vec<Value> = ids
                .as_array()
                .unwrap()
                .iter()
                .map(|id| json!({"id": id, "name": "C", "clip": null}))
                .collect();
            json!({"status": "valid", "kind": "evidence_pack", "manifest": {"cameras": cameras}})
        };
        assert!(filter_result(&session, "export.verify", pack(json!(["cam-1"]))).is_ok());
        assert!(filter_result(&session, "export.verify", pack(json!(["cam-1", "cam-2"]))).is_err());
        let no_id = json!({"status": "valid", "manifest": {"cameras": [{"name": "C"}]}});
        assert!(filter_result(&session, "export.verify", no_id).is_err());
        // Listed only when every camera of the pack is the user's.
        let packs = json!([
            {"job_id": "a", "camera_ids": ["cam-1"]},
            {"job_id": "b", "camera_ids": ["cam-1", "cam-2"]},
            {"job_id": "c"}
        ]);
        assert_eq!(
            filter_result(&session, "export.pack_list", packs.clone()).unwrap(),
            json!([{"job_id": "a", "camera_ids": ["cam-1"]}])
        );
        let everyone = Session {
            cameras: vec![],
            ..limited()
        };
        assert_eq!(
            filter_result(&everyone, "export.pack_list", packs.clone()).unwrap(),
            packs
        );
    }

    #[test]
    fn floor_plans_are_seen_by_viewers_changed_by_admins_and_limited_to_the_users_cameras() {
        for viewer in ["floor_plans.list", "floor_plans.image"] {
            assert_eq!(required_role(viewer), Role::Viewer, "{viewer}");
            assert!(!open(viewer), "{viewer}");
        }
        for admin in [
            "floor_plans.add",
            "floor_plans.update",
            "floor_plans.remove",
        ] {
            assert_eq!(required_role(admin), Role::Admin, "{admin}");
        }
        let plans = json!({"plans": [
            {"id": "p1", "markers": [{"camera_id": "cam-1", "x": 0.1, "y": 0.1},
                                     {"camera_id": "cam-2", "x": 0.2, "y": 0.2}]},
            {"id": "p2", "markers": [{"camera_id": "cam-2", "x": 0.3, "y": 0.3}]},
            {"id": "p3", "markers": []}
        ]});
        let session = limited();
        let shown = filter_result(&session, "floor_plans.list", plans.clone()).unwrap();
        assert_eq!(
            shown,
            json!({"plans": [{"id": "p1", "markers": [{"camera_id": "cam-1", "x": 0.1, "y": 0.1}]}]})
        );
        let unlimited = Session {
            cameras: vec![],
            ..limited()
        };
        assert_eq!(
            filter_result(&unlimited, "floor_plans.list", plans.clone()).unwrap(),
            plans
        );
        let image = |ids: Value| json!({"id": "p1", "data_b64": "AAAA", "camera_ids": ids});
        let mine = filter_result(
            &session,
            "floor_plans.image",
            image(json!(["cam-1", "cam-2"])),
        );
        assert_eq!(mine.unwrap()["camera_ids"], json!(["cam-1"]));
        for hidden in [json!(["cam-2"]), json!([])] {
            assert!(filter_result(&session, "floor_plans.image", image(hidden)).is_err());
        }
        let no_ids = json!({"id": "p1", "data_b64": "AAAA"});
        assert!(filter_result(&session, "floor_plans.image", no_ids).is_err());
    }

    fn restream_status() -> Value {
        json!({
            "state": "running", "total_clients": 6,
            "streams": [
                {"path": "/views/stitched", "kind": "view", "camera_id": null, "clients": 2},
                {"path": "/views/motion", "kind": "view", "camera_id": null, "clients": 0},
                {"path": "/views/smart", "kind": "view", "camera_id": null, "clients": 0},
                {"path": "/cameras/front", "kind": "camera", "camera_id": "cam-1", "clients": 1},
                {"path": "/cameras/front/sub", "kind": "camera", "camera_id": "cam-1", "clients": 1},
                {"path": "/cameras/yard", "kind": "camera", "camera_id": "cam-2", "clients": 2},
                {"path": "/cameras/gone", "kind": "camera", "camera_id": null, "clients": 0}
            ]
        })
    }

    fn restream_get() -> Value {
        json!({
            "config": {
                "enabled": true, "port": 8554,
                "access": {"require_login": true, "username": "tv", "password": "__KEEP__"}
            },
            "streams": [{"id": "s1", "name": "Shop", "cameras": ["cam-1", "cam-2"],
                "access": {"mode": "own", "username": "shop-tv", "password": "__KEEP__"}}],
            "urls": {
                "views": [{"key": "s1", "url": "rtsp://h:8554/views/shop"}],
                "cameras": [
                    {"camera_id": "cam-1", "main": "rtsp://h:8554/cameras/front"},
                    {"camera_id": "cam-2", "main": "rtsp://h:8554/cameras/yard"}
                ]
            },
            "lan_address": "192.168.1.20",
            "status": restream_status()
        })
    }

    #[test]
    fn restreaming_is_read_by_viewers_and_changed_by_admins() {
        for viewer in ["restream.get", "restream.status"] {
            assert_eq!(required_role(viewer), Role::Viewer, "{viewer}");
            assert!(!open(viewer), "{viewer}");
        }
        for admin in ["restream.update", "restream.set", "restream.anything"] {
            assert_eq!(required_role(admin), Role::Admin, "{admin}");
            assert!(!open(admin), "{admin}");
        }
    }

    #[test]
    fn smart_streams_on_the_wall_are_not_for_camera_limited_users() {
        assert_eq!(required_role("restream.watch"), Role::Viewer);
        assert_eq!(required_role("restream.place_tiles"), Role::Operator);
        assert_eq!(required_role("restream.play_tile"), Role::Operator);
        assert!(check_cameras(&limited(), "restream.play_tile", &mut json!({"id": "s1"})).is_err());
        let mut asked = json!({"client_id": "ui", "ids": ["s1"], "open": "s1", "ttl_ms": 1000});
        check_cameras(&limited(), "restream.watch", &mut asked).unwrap();
        assert_eq!(asked["ids"], json!([]), "it may show any camera");
        assert_eq!(asked.get("open"), None);
        let tiles = json!({"tiles": [{"id": "s1", "name": "Shop"}], "opened": {"id": "s1"}});
        let shown = filter_result(&limited(), "restream.watch", tiles).unwrap();
        assert_eq!(shown, json!({"tiles": []}));
        assert!(check_cameras(&limited(), "restream.place_tiles", &mut json!({})).is_err());
    }

    #[test]
    fn a_camera_limited_user_sees_only_their_cameras_restreams_and_no_views() {
        let session = Session {
            role: Role::Viewer,
            ..limited()
        };
        let shown = filter_result(&session, "restream.get", restream_get()).unwrap();
        assert_eq!(shown["urls"]["views"], json!([]));
        assert_eq!(
            shown["urls"]["cameras"],
            json!([{"camera_id": "cam-1", "main": "rtsp://h:8554/cameras/front"}])
        );
        let paths: Vec<&str> = shown["status"]["streams"]
            .as_array()
            .unwrap()
            .iter()
            .map(|s| s["path"].as_str().unwrap())
            .collect();
        assert_eq!(paths, ["/cameras/front", "/cameras/front/sub"]);
        assert_eq!(shown["status"]["total_clients"], 2);
        assert_eq!(shown["streams"], json!([]));
        assert!(!shown.to_string().contains("Shop") && !shown.to_string().contains("shop-tv"));
        assert!(shown["config"]["access"].get("username").is_none());
        assert_eq!(shown["config"]["access"]["require_login"], true);
        assert_eq!(shown["lan_address"], "192.168.1.20");

        let status = filter_result(&session, "restream.status", restream_status()).unwrap();
        assert_eq!(status["streams"], shown["status"]["streams"]);
        assert_eq!(status["total_clients"], 2);
        let text = status.to_string();
        assert!(
            !text.contains("/views/") && !text.contains("cam-2"),
            "{text}"
        );
    }

    #[test]
    fn restreaming_for_users_with_every_camera_keeps_everything_but_the_login_name() {
        let viewer = Session {
            role: Role::Viewer,
            cameras: vec![],
            ..limited()
        };
        let shown = filter_result(&viewer, "restream.get", restream_get()).unwrap();
        assert!(shown["config"]["access"].get("username").is_none());
        assert!(shown["streams"][0]["access"].get("username").is_none());
        assert_eq!(shown["streams"][0]["name"], "Shop");
        assert_eq!(shown["urls"], restream_get()["urls"]);
        assert_eq!(shown["status"], restream_status());
        assert_eq!(
            filter_result(&viewer, "restream.status", restream_status()).unwrap(),
            restream_status()
        );
        let admin = Session {
            role: Role::Admin,
            cameras: vec![],
            ..limited()
        };
        assert_eq!(
            filter_result(&admin, "restream.get", restream_get()).unwrap(),
            restream_get()
        );
    }
}
