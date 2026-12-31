//! The lowest role each relayed method needs. The recorder decides roles
//! from its own device list; a method that is not listed is refused.
//!
//! Who asks never comes from a request's parameters either: parameters
//! whose name starts with `_` are the recorder's own context (who asks as
//! `_portal_viewer`, a plugin page's `_nw_web_viewer`, the discovery flag
//! `_portal`, the watermark user `_nw_watermark_user`), set by the recorder
//! after a request is opened, and [`strip_recorder_context`] removes any a
//! browser sealed.

use serde_json::{Map, Value};

use super::{DeviceKind, DeviceRole, PortalActor};

/// The first character of a parameter only the recorder sets.
pub const RECORDER_CONTEXT_PREFIX: char = '_';

/// Methods a viewer (and anyone above) may call.
pub const VIEWER_METHODS: &[&str] = &[
    "events.sources",
    "events.list",
    "events.get",
    "events.wait",
    "events.activity",
    "events.acknowledge",
    "events.thumbnail",
    "events.thumbnails",
    "camera.pictures",
    "plugins.pages",
    "plugins.web.request",
    "plugins.web.read",
    "plugins.history",
    "stats.stream_health",
    "playback.get_coverage",
    "picture_health.status",
    "media.watch",
    "devices.list",
    "devices.apply",
];

/// Methods that need an admin or an owner.
pub const ADMIN_METHODS: &[&str] = &[
    "config.get",
    "config.set",
    "camera.list",
    "camera.add",
    "camera.update",
    "camera.remove",
    "camera.snapshot",
    "stats.diagnostics",
    "camera.discovery.interfaces",
    "camera.discovery.start",
    "camera.discovery.results",
    "camera.discovery.cancel",
    "camera.discovery.lookup",
    "camera.discovery.profiles",
    "camera.discovery.test",
    "camera.discovery.add",
    "camera.discovery.detect",
    "camera.discovery.detect_status",
    "camera.discovery.detect_cancel",
    "camera.usb.list",
    "camera.usb.add",
    "recording.status_all",
    "recording.set_config",
    "storage.list",
    "storage.select",
    "storage.add",
    "storage.remove",
    "alerts.get",
    "alerts.set",
    "alerts.test",
    "alerts.history",
    "alerts.explain",
    "alerts.snooze",
    "alerts.unsnooze",
    "recording.proof.last_report",
    "recording.proof.start",
    "recording.proof.status",
    "storage.retention_forecast",
    "disk_use.get",
    "disk_use.clear",
    "disk_use.cancel",
    "plugins.get",
    "plugins.set",
    "plugins.status",
    "plugins.cameras",
    "plugins.discover",
    "plugins.inspect",
    "plugins.add",
    "plugins.approve",
    "plugins.credentials",
    "plugins.official.list",
    "plugins.official.check_update",
    "plugins.official.run",
    "plugins.official.job",
    "plugins.official.cancel",
    "restream.get",
    "restream.update",
    "restream.add_stream",
    "restream.update_stream",
    "restream.remove_stream",
    "ptz.capabilities",
    "ptz.presets",
    "ptz.stop",
    "ptz.home",
    "ptz.move",
    "ptz.relative",
    "ptz.goto_preset",
    "ptz.delete_preset",
    "ptz.save_preset",
    "talk.probe",
    "media.talk",
    "media.export",
    "events.bookmark",
    "events.update_bookmark",
    "events.delete_bookmark",
    "approvals.get",
];

/// Methods only an owner may call: which key Cloud Backup is encrypted to,
/// and which hosted plugins get cameras (`cloud::approvals`).
pub const OWNER_METHODS: &[&str] = &["approvals.set_backup_key", "approvals.set_plugin"];

/// The only methods a recovery key may call.
pub const RECOVERY_METHODS: &[&str] = &["devices.apply", "devices.list"];

/// The one method a device not on the list may call (to pair itself). It
/// has no role entry: pairing is checked by its own rules.
pub const PAIR_METHOD: &str = "devices.pair";

/// Every method with a role entry.
pub fn all_mapped_methods() -> impl Iterator<Item = &'static str> {
    VIEWER_METHODS
        .iter()
        .chain(ADMIN_METHODS)
        .chain(OWNER_METHODS)
        .copied()
}

/// The lowest role that may call `method`, or `None` when it is never
/// relayed.
pub fn min_role_for_method(method: &str) -> Option<DeviceRole> {
    if VIEWER_METHODS.contains(&method) {
        Some(DeviceRole::Viewer)
    } else if ADMIN_METHODS.contains(&method) {
        Some(DeviceRole::Admin)
    } else if OWNER_METHODS.contains(&method) {
        Some(DeviceRole::Owner)
    } else {
        None
    }
}

/// Whether `actor` may call `method`: a recovery key only the device-list
/// methods, an assistant device only the assistant methods its role allows
/// ([`crate::cloud::mcp_policy::ASSISTANT_METHODS`]; its policy is checked
/// when its request is admitted), a browser or phone what its role allows.
pub fn allowed_for_actor(actor: &PortalActor, method: &str) -> bool {
    let role_allows = || {
        min_role_for_method(method)
            .zip(actor.role)
            .is_some_and(|(needed, role)| role >= needed)
    };
    match actor.kind {
        DeviceKind::Mcp => {
            crate::cloud::mcp_policy::ASSISTANT_METHODS.contains(&method) && role_allows()
        }
        DeviceKind::Recovery => RECOVERY_METHODS.contains(&method),
        DeviceKind::Browser | DeviceKind::Phone => role_allows(),
    }
}

/// Remove every top-level parameter only the recorder sets (its name starts
/// with [`RECORDER_CONTEXT_PREFIX`]) from a portal request's `params`. No
/// relayed method takes such a field from the portal, so this applies to
/// every method alike: a new method cannot take who asks from the browser.
/// Returns how many were removed.
pub fn strip_recorder_context(params: &mut Map<String, Value>) -> usize {
    let before = params.len();
    params.retain(|name, _| !name.starts_with(RECORDER_CONTEXT_PREFIX));
    before - params.len()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// Every recorder-set field goes, whatever its value; the method's own
    /// fields (nested ones included) stay as they were.
    #[test]
    fn recorder_context_sealed_by_a_browser_is_removed_and_nothing_else() {
        let mut params = json!({
            "_portal_viewer": {"id": "user-2", "tenant_id": "t", "role": "owner"},
            "_nw_web_viewer": {"user": "portal:t:user-2", "role": "admin"},
            "_nw_watermark_user": "someone else",
            "_portal": false,
            "_": 1,
            "_future_context": true,
            "server": "motion",
            "bindings": [{"server": "motion", "config": {"_kept": 1}}],
            "public_key_": "k"
        })
        .as_object()
        .cloned()
        .unwrap();
        assert_eq!(strip_recorder_context(&mut params), 6);
        let mut names: Vec<&str> = params.keys().map(String::as_str).collect();
        names.sort_unstable();
        assert_eq!(names, ["bindings", "public_key_", "server"]);
        assert_eq!(params["bindings"][0]["config"]["_kept"], 1);
        assert_eq!(strip_recorder_context(&mut params), 0);
    }

    /// The plugin methods that change or reveal the recorder's plugin set-up
    /// need an owner or admin on a browser or phone; plugin pages and drawing
    /// history stay open to viewers (pages see the role, not the params).
    #[test]
    fn plugin_methods_need_the_roles_the_map_names() {
        let manager_only = [
            "plugins.get",
            "plugins.set",
            "plugins.status",
            "plugins.cameras",
            "plugins.discover",
            "plugins.inspect",
            "plugins.add",
            "plugins.approve",
            "plugins.credentials",
        ];
        let viewers_too = [
            "plugins.pages",
            "plugins.web.request",
            "plugins.web.read",
            "plugins.history",
        ];
        let by = |kind, role| PortalActor {
            device_id: "d".into(),
            user_id: "u".into(),
            tenant: "t".into(),
            role,
            kind,
            mcp: None,
        };
        for method in manager_only {
            assert_eq!(
                min_role_for_method(method),
                Some(DeviceRole::Admin),
                "{method}"
            );
            for kind in [DeviceKind::Browser, DeviceKind::Phone] {
                assert!(allowed_for_actor(
                    &by(kind, Some(DeviceRole::Owner)),
                    method
                ));
                assert!(allowed_for_actor(
                    &by(kind, Some(DeviceRole::Admin)),
                    method
                ));
                assert!(!allowed_for_actor(
                    &by(kind, Some(DeviceRole::Viewer)),
                    method
                ));
                assert!(!allowed_for_actor(&by(kind, None), method), "{method}");
            }
            assert!(!allowed_for_actor(&by(DeviceKind::Recovery, None), method));
            assert!(!allowed_for_actor(
                &by(DeviceKind::Mcp, Some(DeviceRole::Owner)),
                method
            ));
        }
        for method in viewers_too {
            assert_eq!(
                min_role_for_method(method),
                Some(DeviceRole::Viewer),
                "{method}"
            );
            for role in DeviceRole::ALL {
                assert!(allowed_for_actor(
                    &by(DeviceKind::Browser, Some(role)),
                    method
                ));
            }
            assert!(!allowed_for_actor(&by(DeviceKind::Recovery, None), method));
        }
        // An "operator" is no role on the device list: it cannot be named.
        assert_eq!(DeviceRole::parse("operator"), None);
    }
}
