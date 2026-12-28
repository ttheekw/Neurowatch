//! NeuroWatch's own plugins, NeuroWatch Motion and NeuroWatch Detect: which
//! are installed on this computer, and **Enable**, which adds one and
//! approves it without asking, but only when every check passes.
//!
//! - [`catalogue`]: what NeuroWatch knows about each before connecting (its
//!   address on this computer, minimum version, the permissions it needs).
//! - [`trust`]: the pure decision. Approved automatically only when the
//!   address is its default one on this computer, its signed hello on one
//!   connection names it at its minimum version or later, the program behind
//!   that same connection is its installed copy run by the recorder's user
//!   (`provenance`), and it asks for nothing more than it needs.
//! - [`adopt`]: Enable. Starts an installed copy that is not running, adds it
//!   (or reuses the server already at its address, whatever its id), checks,
//!   waits for the recorder's own connection to show the key that was
//!   checked, and approves that key. When a check fails, the plugin stays
//!   added and waits for an administrator, as any plugin does, with the
//!   reason.
//! - [`start`]: installed copies and how a stopped one is started.
//! - [`jobs`]: actions run as jobs, one at a time.
//! - [`manage`]: **Install**, **Update** and **Uninstall** from the plugin's
//!   signed GitHub release ([`release`], [`download_dir`], [`untar`],
//!   `install_linux`, `install_windows`, [`receipt`]), and the check for an
//!   update. Install and Update end with Enable; Uninstall ends by removing
//!   the plugin's server at its default address, with its approval and
//!   bindings, from the settings.
//!
//! Remote plugins (`quic:`, `tls:`) and other plugins are added and approved
//! by an administrator as before; nothing here changes that.
pub(crate) mod adopt;
pub(crate) mod catalogue;
pub(crate) mod download_dir;
mod environment;
#[cfg(unix)]
pub(crate) mod install_linux;
#[cfg(windows)]
pub(crate) mod install_windows;
pub(crate) mod jobs;
pub(crate) mod manage;
pub(crate) mod receipt;
pub(crate) mod release;
pub(crate) mod start;
#[cfg(test)]
pub(crate) mod test_server;
#[cfg(all(test, unix))]
mod tests;
pub(crate) mod trust;
#[cfg(unix)]
pub(crate) mod untar;

use super::provenance::{
    self, Files, InstallPlaces, OfficialPlugin, PeerProcess, Provenance, ReceiptLookup,
};
use super::session::{self, LocalInspection};
use crate::app_state::AppState;
use crate::audit::Caller;
use catalogue::{Os, Platform};
use jobs::{JobView, Jobs};
use manage::Installer;
use nw_analytics_protocol::{address::Address, messages::Manifest};
use serde::Serialize;
use start::{Installed, Services};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::RwLock;

pub(crate) const UNSUPPORTED_PLATFORM: &str = "unsupported_platform";
pub(crate) const NO_USER_SERVICES: &str = "no_user_services";
pub(crate) const NOT_INSTALLED: &str = "not_installed";
pub(crate) const DID_NOT_START: &str = "did_not_start";
pub(crate) const ADDED_ELSEWHERE: &str = "added_elsewhere";
pub(crate) const ADD_FAILED: &str = "add_failed";
pub(crate) const APPROVE_FAILED: &str = "approve_failed";
pub(crate) const SAVE_FAILED: &str = "save_failed";
/// Uninstall: the settings were saved, but a stored credential is left.
pub(crate) const CREDENTIAL_NOT_REMOVED: &str = "credential_not_removed";
pub(crate) const BUSY: &str = "busy";
pub(crate) const NOT_FOUND: &str = "not_found";
pub(crate) const NOT_AVAILABLE: &str = "not_available";
pub(crate) const INVALID_ACTION: &str = "invalid_action";
pub(crate) const CANCELLED: &str = "cancelled";
pub(crate) const STOPPED: &str = "stopped";

/// Add and approve an installed copy. (Install, Update and Uninstall:
/// [`manage::Action`].)
pub(crate) const ENABLE: &str = "enable";

/// Why an action could not be done: a stable `code` and a plain message.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct Failure {
    pub code: &'static str,
    pub message: String,
}

impl Failure {
    pub(crate) fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }

    pub(crate) fn cancelled() -> Self {
        Self::new(CANCELLED, "Cancelled")
    }
}

/// Where the program behind a plugin connection was installed from.
pub(crate) trait Witness: Send + Sync {
    fn provenance(&self, peer: &Result<PeerProcess, String>, manifest_id: &str) -> Provenance;
}

/// The installed copies on this computer ([`provenance::provenance`]).
pub(crate) struct InstalledCopies {
    pub places: InstallPlaces,
    pub receipts: Box<dyn ReceiptLookup + Send + Sync>,
    pub files: Box<dyn Files + Send + Sync>,
}

impl Witness for InstalledCopies {
    fn provenance(&self, peer: &Result<PeerProcess, String>, manifest_id: &str) -> Provenance {
        provenance::provenance(
            peer,
            manifest_id,
            &self.places,
            self.receipts.as_ref(),
            self.files.as_ref(),
        )
    }
}

/// Each official plugin's default address on this computer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Addresses {
    pub motion: String,
    pub detect: String,
}

impl Addresses {
    pub(crate) fn of(&self, plugin: OfficialPlugin) -> &str {
        match plugin {
            OfficialPlugin::Motion => &self.motion,
            OfficialPlugin::Detect => &self.detect,
        }
    }
}

/// How long each wait may take.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Timing {
    /// One signed hello to tell whether a plugin answers.
    pub probe: Duration,
    /// The check of the program and its hello.
    pub inspect: Duration,
    /// A started plugin to answer.
    pub start: Duration,
    /// The recorder's own connection to show the checked key.
    pub live_key: Duration,
    /// Between looks while waiting.
    pub poll: Duration,
}

impl Default for Timing {
    fn default() -> Self {
        Self {
            probe: Duration::from_secs(2),
            inspect: Duration::from_secs(12),
            start: Duration::from_secs(15),
            live_key: Duration::from_secs(15),
            poll: Duration::from_millis(250),
        }
    }
}

/// This computer, as the official plugin actions see it.
pub(crate) struct Host {
    pub platform: Platform,
    pub places: InstallPlaces,
    pub addresses: Addresses,
    pub witness: Arc<dyn Witness>,
    pub services: Arc<dyn Services>,
    pub timing: Timing,
}

impl Host {
    pub(crate) fn for_this_computer() -> Self {
        let platform = Platform::this();
        let runtime = catalogue::runtime_dir();
        let address = |plugin| catalogue::default_address(plugin, platform.os, &runtime);
        let places = InstallPlaces::for_this_user();
        Self {
            addresses: Addresses {
                motion: address(OfficialPlugin::Motion),
                detect: address(OfficialPlugin::Detect),
            },
            witness: Arc::new(InstalledCopies {
                places: places.clone(),
                // The copies NeuroWatch installed itself (`manage`).
                receipts: Box::new(receipt::ReceiptStore::for_this_user(&places)),
                files: Box::new(provenance::SystemFiles),
            }),
            services: Arc::new(start::SystemServices),
            places,
            platform,
            timing: Timing::default(),
        }
    }

    /// Whether `plugin` can be enabled here; why not, in plain words. On
    /// Linux a stopped copy is started by the user's service manager, so
    /// without one only a copy that already runs can be.
    fn support(&self, plugin: OfficialPlugin, running: bool) -> Result<(), String> {
        self.platform.supported(plugin)?;
        if self.platform.os == Os::Linux && !running && !self.services.user_services() {
            return Err(start::no_user_services(plugin).message);
        }
        Ok(())
    }
}

/// One official plugin, for `plugins.official.list`.
#[derive(Debug, Clone, Serialize)]
pub(crate) struct PluginView {
    /// Its manifest id.
    pub id: &'static str,
    pub name: &'static str,
    pub summary: &'static str,
    /// `owner/name` on GitHub.
    pub repository: &'static str,
    pub supported: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unsupported_reason: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub installed: Option<Installed>,
    /// It answers at its default address on this computer.
    pub running: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub server_id: Option<String>,
    /// `not_installed`, `installed` (installed or running, not added),
    /// `added_pending`, `approved`, `other_computer` (added from another
    /// computer).
    pub state: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub job: Option<JobView>,
    /// The copy NeuroWatch installed itself, when there is one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub managed: Option<ManagedView>,
    /// Two copies are installed (the Linux package's and NeuroWatch's): what
    /// that means, in plain words.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub notice: Option<String>,
    /// The latest release, when `plugins.official.check_update` (or an
    /// Install or Update) asked GitHub since the recorder started. The list
    /// itself never asks.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub latest: Option<String>,
    /// `latest` is newer than the installed copy (only when both are known).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub update_available: Option<bool>,
}

/// The copy NeuroWatch installed.
#[derive(Debug, Clone, Serialize)]
pub(crate) struct ManagedView {
    pub version: String,
    /// Its program.
    pub path: String,
    /// Its program no longer matches what NeuroWatch installed.
    pub changed: bool,
}

/// The official plugins and where each stands. Reads only this computer:
/// at most one signed hello per default address, bounded by `timing.probe`,
/// and none for a plugin whose recorder connection is up.
#[cfg(all(test, unix))]
pub(crate) async fn list(host: &Host, state: &RwLock<AppState>, jobs: &Jobs) -> Vec<PluginView> {
    list_with(host, None, state, jobs).await
}

/// The official plugins and where each stands, with the copies `installer`
/// (when given) installed. Reads only this computer: at most one signed
/// hello per default address, bounded by `timing.probe`, none for a plugin
/// whose recorder connection is up, and a program's SHA-256 when it changed.
pub(crate) async fn list_with(
    host: &Host,
    installer: Option<&Arc<Installer>>,
    state: &RwLock<AppState>,
    jobs: &Jobs,
) -> Vec<PluginView> {
    let (servers, statuses) = {
        let st = state.read().await;
        let servers = st.config.plugins.servers.clone();
        let statuses = st.plugins.status(&servers);
        (servers, statuses)
    };
    let mut views = Vec::new();
    for plugin in OfficialPlugin::ALL {
        let entry = catalogue::entry(plugin);
        let address = host.addresses.of(plugin);
        let found = adopt::find(plugin, address, &servers, &statuses);
        let server = match &found {
            adopt::Found::AtDefault(server) | adopt::Found::Elsewhere(server) => Some(server),
            adopt::Found::None => None,
        };
        let live = match &found {
            adopt::Found::AtDefault(server) => statuses
                .iter()
                .find(|status| status.id == server.id)
                .filter(|status| {
                    matches!(
                        status.state,
                        "connected" | "authorizing" | "pending_approval"
                    )
                }),
            _ => None,
        };
        let manifest = match live.and_then(|status| status.manifest.clone()) {
            Some(manifest) => Some(manifest),
            None => hello(address, host.timing.probe).await,
        };
        let manifest = manifest.filter(|manifest| manifest.id == plugin.manifest_id());
        let running = manifest.is_some();
        let here = match installer {
            Some(installer) => manage::here(installer, host, plugin, false).await,
            None => manage::Here::default(),
        };
        let managed = here.managed.as_ref().map(|managed| ManagedView {
            version: managed.version.clone(),
            path: managed.program.to_string_lossy().into_owned(),
            changed: !managed.intact,
        });
        let installed =
            start::installed(plugin, &host.platform, &host.places).map(|copy| Installed {
                version: manifest.as_ref().map(|manifest| manifest.version.clone()),
                // On Windows NeuroWatch's copy is in the installer's folder.
                source: if managed.is_some() && copy.source == "windows_installer" {
                    "recorder_managed"
                } else {
                    copy.source
                },
                ..copy
            });
        let notice = (here.package && here.managed.is_some()).then(|| {
            format!(
                "{} is installed twice: by its Linux package and by NeuroWatch. NeuroWatch's copy is the one its service runs; choose Uninstall to remove it and use the package's",
                plugin.name()
            )
        });
        let latest = jobs.known_latest(plugin);
        let current = managed
            .as_ref()
            .map(|managed| managed.version.clone())
            .or_else(|| installed.as_ref().and_then(|copy| copy.version.clone()));
        let update_available = match (&latest, &current) {
            (Some(latest), Some(current)) => Some(catalogue::newer(latest, current)),
            _ => None,
        };
        let standing = match &found {
            adopt::Found::Elsewhere(server) if !adopt::local(&server.address) => "other_computer",
            adopt::Found::AtDefault(server) | adopt::Found::Elsewhere(server) => {
                let waiting = live.is_some_and(|status| status.state == "pending_approval");
                if server.approval.is_some() && !waiting {
                    "approved"
                } else {
                    "added_pending"
                }
            }
            adopt::Found::None if installed.is_some() || running => "installed",
            adopt::Found::None => "not_installed",
        };
        let support = host.support(plugin, running);
        views.push(PluginView {
            id: plugin.manifest_id(),
            name: plugin.name(),
            summary: entry.summary,
            repository: entry.repository,
            supported: support.is_ok(),
            unsupported_reason: support.err(),
            installed,
            running,
            server_id: server.map(|server| server.id.clone()),
            state: standing,
            job: jobs.latest(plugin),
            managed,
            notice,
            latest,
            update_available,
        });
    }
    views
}

/// Start Enable for `plugin` as a job; its id. Refused at once when another
/// job runs or the plugin is not published for this computer. What it adds
/// and approves is audited as `caller`'s (who started it). The job runs on
/// its own task: it ends (each wait is bounded) or is cancelled whether or
/// not the client that started it is still there.
pub(crate) fn enable(
    host: Arc<Host>,
    state: Arc<RwLock<AppState>>,
    jobs: &Arc<Jobs>,
    plugin: OfficialPlugin,
    caller: Caller,
) -> Result<String, Failure> {
    host.platform
        .supported(plugin)
        .map_err(|reason| Failure::new(UNSUPPORTED_PLATFORM, reason))?;
    let job = jobs.begin(plugin, ENABLE)?;
    let id = job.id().to_owned();
    tokio::spawn(async move {
        let result = adopt::enable(&host, &state, plugin, &job, &caller).await;
        match &result {
            Ok(outcome) => tracing::info!(
                plugin = plugin.manifest_id(),
                server = %outcome.server_id,
                approved = outcome.approved,
                reason = outcome.reason.as_deref().unwrap_or(""),
                "Official plugin enabled"
            ),
            Err(failure) => tracing::warn!(
                plugin = plugin.manifest_id(),
                code = failure.code,
                reason = %failure.message,
                "Official plugin not enabled"
            ),
        }
        job.finish(result);
    });
    Ok(id)
}

/// One signed hello (no locality, no camera, nothing else), within `limit`.
pub(crate) async fn hello(address: &str, limit: Duration) -> Option<Manifest> {
    let address = Address::parse(address).ok()?;
    let inspected = tokio::time::timeout(
        limit,
        tokio::task::spawn_blocking(move || session::inspect(&address)),
    )
    .await;
    inspected.ok()?.ok()?.ok()
}

/// [`session::inspect_local`] within `limit`.
pub(crate) async fn inspect_local(
    address: &str,
    limit: Duration,
) -> Result<LocalInspection, String> {
    let address = Address::parse(address).map_err(|error| error.to_string())?;
    tokio::time::timeout(
        limit,
        tokio::task::spawn_blocking(move || session::inspect_local(&address)),
    )
    .await
    .map_err(|_| "The plugin did not answer in time".to_owned())?
    .map_err(|_| "The check of the plugin stopped".to_owned())?
}
