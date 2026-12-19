//! The lowest role each relayed method needs. The recorder decides roles
//! from its own device list; a method that is not listed is refused.

use super::{DeviceKind, DeviceRole, PortalActor};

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
    "plugins.pages",
    "plugins.web.request",
    "plugins.web.read",
    "plugins.history",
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
    "camera.discovery.interfaces",
    "camera.discovery.start",
    "camera.discovery.results",
    "camera.discovery.cancel",
    "camera.discovery.lookup",
    "camera.discovery.profiles",
    "camera.discovery.test",
    "camera.discovery.add",
    "recording.status_all",
    "recording.set_config",
    "storage.list",
    "storage.select",
    "alerts.get",
    "alerts.set",
    "alerts.test",
    "alerts.history",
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
    "events.bookmark",
    "events.update_bookmark",
    "events.delete_bookmark",
];

/// The only methods a recovery key may call.
pub const RECOVERY_METHODS: &[&str] = &["devices.apply", "devices.list"];

/// The one method a device not on the list may call (to pair itself). It
/// has no role entry: pairing is checked by its own rules.
pub const PAIR_METHOD: &str = "devices.pair";

/// Every method with a role entry.
pub fn all_mapped_methods() -> impl Iterator<Item = &'static str> {
    VIEWER_METHODS.iter().chain(ADMIN_METHODS.iter()).copied()
}

/// The lowest role that may call `method`, or `None` when it is never
/// relayed.
pub fn min_role_for_method(method: &str) -> Option<DeviceRole> {
    if VIEWER_METHODS.contains(&method) {
        Some(DeviceRole::Viewer)
    } else if ADMIN_METHODS.contains(&method) {
        Some(DeviceRole::Admin)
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
