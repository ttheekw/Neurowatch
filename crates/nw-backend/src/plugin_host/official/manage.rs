//! **Install**, **Update** and **Uninstall** of NeuroWatch's own plugins,
//! and **check for an update**. Each change runs as a job (`jobs.rs`):
//!
//! - Install / Update: **Resolving** (the latest release tag, its checksums
//!   and their signature: `release.rs`), **Downloading** (the release file
//!   for this computer into the job's own folder: `download_dir.rs`, with
//!   byte progress), **Verifying** (its SHA-256 against the signed one),
//!   **Installing** (Linux `install_linux.rs`, Windows
//!   `install_windows.rs`; a receipt `receipt.rs`), **Starting** (the new
//!   copy answers), then Enable's own steps (`adopt.rs`: adding, checking,
//!   approving): approved without asking only when every check passes, as
//!   for any installed copy.
//! - Update needs a copy NeuroWatch installed and a newer release (never a
//!   downgrade). A copy installed by the Linux package or the plugin's own
//!   Windows installer is updated the way it was installed.
//! - Uninstall removes only NeuroWatch's copy (a copy installed another way
//!   is left alone). Once that copy is gone, the recorder's server at the
//!   plugin's default address (whatever its id, a bundled-era one too), its
//!   approval and its camera bindings are removed from the settings as
//!   `plugins.set` removes a server, so it no longer shows as not answering.
//!   A server for the plugin at another address, hosted plugins and other
//!   plugins stay. When removing the copy fails, or another copy stays
//!   installed (the Linux package, which listens at the same address), the
//!   settings are left as they were.
//!
//! Cancel is honoured between steps and during the download; once a copy is
//! being installed, it is finished first. The download folder is removed
//! when the job ends, whatever the outcome. Each install, update and
//! uninstall is audited as the user who started it (`by`:
//! [`BY_INSTALL`]); what Enable adds and approves is audited by Enable. The
//! settings Uninstall removes are audited after its own entry, as a
//! `plugins.set` request's changes are, also as that user and marked
//! [`BY_INSTALL`].
use super::catalogue::{self, Os};
use super::download_dir::{self, DownloadDir, DownloadPlaces, LEFTOVER_AGE};
use super::jobs::{JobHandle, Jobs, Outcome, Step};
use super::receipt::{InstallReceipt, ReceiptStore};
use super::release::{self, Endpoints, Fetch, Release, SumsCheck};
use super::{adopt, start, Failure, Host};
use crate::app_state::AppState;
use crate::audit::{hook::record_config_change, Action as AuditAction, Caller, NewEntry};
use crate::ipc::plugins_handler::{replace_plugins, ReplaceFailed};
use crate::plugin_host::discovery::address_key;
use crate::plugin_host::provenance::{self, InstallPlaces, OfficialPlugin};
use crate::plugin_host::PluginServer;
use nw_core::ipc::RpcError;
use serde::Serialize;
use serde_json::json;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};
use tokio::sync::RwLock;

#[cfg(unix)]
use super::install_linux::LinuxTarget;

pub(crate) const ALREADY_INSTALLED: &str = "already_installed";
pub(crate) const NOT_MANAGED: &str = "not_managed";
pub(crate) const UP_TO_DATE: &str = "up_to_date";
pub(crate) const INSTALL_FAILED: &str = "install_failed";

/// The audit entries' `by` for an install, update or uninstall.
pub(crate) const BY_INSTALL: &str = "official_plugin_install";

/// How long the free space may take to read (a stuck network disk).
const SPACE_LIMIT: Duration = Duration::from_secs(5);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Action {
    Install,
    Update,
    Uninstall,
}

impl Action {
    pub(crate) const ALL: [Self; 3] = [Self::Install, Self::Update, Self::Uninstall];

    pub(crate) fn parse(text: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|action| action.name() == text)
    }

    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Install => "install",
            Self::Update => "update",
            Self::Uninstall => "uninstall",
        }
    }
}

fn failed(message: impl Into<String>) -> Failure {
    Failure::new(INSTALL_FAILED, message)
}

/// What Install, Update and Uninstall need besides [`Host`].
pub(crate) struct Installer {
    pub endpoints: Endpoints,
    pub sums: Arc<dyn SumsCheck>,
    /// Where job download folders are made.
    pub downloads: Option<DownloadPlaces>,
    pub receipts: ReceiptStore,
    /// Linux: the user's systemd unit folder (`$XDG_CONFIG_HOME/systemd/user`).
    pub unit_dir: Option<PathBuf>,
    /// Windows: `%LOCALAPPDATA%\Programs`, as given (programs are run from it).
    pub programs: Option<PathBuf>,
    /// Free bytes of the disk holding a folder.
    pub free_space: fn(&Path) -> Option<u64>,
    /// Programs hashed lately.
    hashes: Mutex<Vec<KnownHash>>,
}

/// A program's SHA-256, valid while its modified time and size are unchanged.
struct KnownHash {
    path: PathBuf,
    modified: SystemTime,
    size: u64,
    sha256: [u8; 32],
}

impl Installer {
    /// For the user the recorder runs as, from GitHub.
    pub(crate) fn for_this_computer(host: &Host) -> Self {
        Self::new(
            Endpoints::github(),
            Arc::new(release::Sigstore),
            DownloadPlaces::for_this_user(),
            ReceiptStore::for_this_user(&host.places),
            dirs::config_dir().map(|dir| dir.join("systemd").join("user")),
            if cfg!(windows) {
                dirs::data_local_dir().map(|dir| dir.join("Programs"))
            } else {
                None
            },
            download_dir::free_space,
        )
    }

    pub(crate) fn new(
        endpoints: Endpoints,
        sums: Arc<dyn SumsCheck>,
        downloads: Option<DownloadPlaces>,
        receipts: ReceiptStore,
        unit_dir: Option<PathBuf>,
        programs: Option<PathBuf>,
        free_space: fn(&Path) -> Option<u64>,
    ) -> Self {
        Self {
            endpoints,
            sums,
            downloads,
            receipts,
            unit_dir,
            programs,
            free_space,
            hashes: Mutex::default(),
        }
    }

    /// Where NeuroWatch's own copies go on Linux.
    #[cfg(unix)]
    pub(crate) fn linux(&self, places: &InstallPlaces) -> Option<LinuxTarget> {
        let InstallPlaces::Linux(places) = places else {
            return None;
        };
        Some(LinuxTarget {
            root: places.managed_root.clone()?,
            unit_dir: self.unit_dir.clone()?,
            package_root: places.package_root.clone(),
        })
    }

    /// SHA-256 of the program at `path`; reused while its time and size are
    /// unchanged unless `fresh`.
    fn hash(&self, path: &Path, fresh: bool) -> Option<[u8; 32]> {
        let metadata = std::fs::metadata(path).ok()?;
        let modified = metadata.modified().ok()?;
        let size = metadata.len();
        let hashes = self
            .hashes
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if !fresh {
            if let Some(known) = hashes.iter().find(|known| {
                known.path == path && known.modified == modified && known.size == size
            }) {
                return Some(known.sha256);
            }
        }
        drop(hashes);
        let file = std::fs::File::open(path).ok()?;
        let hash = provenance::sha256_limited(file, provenance::MAX_IMAGE_BYTES).ok()??;
        let mut hashes = self
            .hashes
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        hashes.retain(|known| known.path != path);
        hashes.push(KnownHash {
            path: path.to_owned(),
            modified,
            size,
            sha256: hash,
        });
        Some(hash)
    }

    /// What is installed of `plugin` on a computer running `os` with
    /// `places` (blocking: it may hash a program).
    pub(crate) fn here(
        &self,
        os: Os,
        places: &InstallPlaces,
        plugin: OfficialPlugin,
        fresh: bool,
    ) -> Here {
        match os {
            Os::Linux => self.here_linux(places, plugin, fresh),
            Os::Windows => self.here_windows(plugin, fresh),
            Os::Other => Here::default(),
        }
    }

    #[cfg(unix)]
    fn here_linux(&self, places: &InstallPlaces, plugin: OfficialPlugin, fresh: bool) -> Here {
        let Some(target) = self.linux(places) else {
            return Here::default();
        };
        let managed = target.managed(plugin).map(|copy| {
            let expected = copy.receipt.as_ref().and_then(InstallReceipt::binary_hash);
            let intact = expected.is_some() && expected == self.hash(&copy.program, fresh);
            Managed {
                version: copy.version,
                program: copy.program,
                intact,
            }
        });
        Here {
            package: target.package_installed(plugin),
            managed,
            installer: false,
        }
    }

    #[cfg(not(unix))]
    fn here_linux(&self, _: &InstallPlaces, _: OfficialPlugin, _: bool) -> Here {
        Here::default()
    }

    fn here_windows(&self, plugin: OfficialPlugin, fresh: bool) -> Here {
        let Some(programs) = &self.programs else {
            return Here::default();
        };
        let program = windows_program(programs, plugin);
        if !program.is_file() {
            return Here::default();
        }
        let receipt = self.receipts.read(plugin, None);
        let hash = self.hash(&program, fresh);
        match receipt {
            Some(receipt) if hash.is_some() && receipt.binary_hash() == hash => Here {
                managed: Some(Managed {
                    version: receipt.version,
                    program,
                    intact: true,
                }),
                ..Here::default()
            },
            _ => Here {
                installer: true,
                ..Here::default()
            },
        }
    }
}

/// `%LOCALAPPDATA%\Programs\<name>\bin\<program>.exe`.
pub(crate) fn windows_program(programs: &Path, plugin: OfficialPlugin) -> PathBuf {
    programs
        .join(catalogue::entry(plugin).windows_folder())
        .join("bin")
        .join(format!("{}.exe", plugin.binary()))
}

/// What is installed of one plugin.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Here {
    /// Its Linux package (`/opt/<program>`).
    pub package: bool,
    /// The copy NeuroWatch installed.
    pub managed: Option<Managed>,
    /// Windows: a copy in the installer's folder that is not (or no longer)
    /// the one NeuroWatch installed.
    pub installer: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Managed {
    pub version: String,
    pub program: PathBuf,
    /// Its program still matches its receipt.
    pub intact: bool,
}

/// [`Installer::here`] off the async threads.
pub(crate) async fn here(
    installer: &Arc<Installer>,
    host: &Host,
    plugin: OfficialPlugin,
    fresh: bool,
) -> Here {
    let installer = Arc::clone(installer);
    let (os, places) = (host.platform.os, host.places.clone());
    tokio::task::spawn_blocking(move || installer.here(os, &places, plugin, fresh))
        .await
        .unwrap_or_default()
}

/// One running job's world.
struct Job<'a> {
    host: &'a Arc<Host>,
    installer: &'a Arc<Installer>,
    state: &'a RwLock<AppState>,
    jobs: &'a Jobs,
    plugin: OfficialPlugin,
    job: &'a JobHandle,
    caller: &'a Caller,
}

/// Start `action` for `plugin` as a job; its id. Refused at once when
/// another job runs or the plugin is not published for this computer.
pub(crate) fn run(
    host: Arc<Host>,
    installer: Arc<Installer>,
    state: Arc<RwLock<AppState>>,
    jobs: &Arc<Jobs>,
    plugin: OfficialPlugin,
    action: Action,
    caller: Caller,
) -> Result<String, Failure> {
    host.platform
        .supported(plugin)
        .map_err(|reason| Failure::new(super::UNSUPPORTED_PLATFORM, reason))?;
    let job = jobs.begin(plugin, action.name())?;
    let id = job.id().to_owned();
    let jobs = Arc::clone(jobs);
    tokio::spawn(async move {
        let context = Job {
            host: &host,
            installer: &installer,
            state: &state,
            jobs: &jobs,
            plugin,
            job: &job,
            caller: &caller,
        };
        let result = match action {
            Action::Install | Action::Update => install(&context, action == Action::Update).await,
            Action::Uninstall => uninstall(&context).await.map(|()| Outcome {
                server_id: String::new(),
                approved: false,
                reason: None,
            }),
        };
        match &result {
            Ok(_) => tracing::info!(
                plugin = plugin.manifest_id(),
                action = action.name(),
                "Official plugin action done"
            ),
            Err(failure) => tracing::warn!(plugin = plugin.manifest_id(), action = action.name(),
                code = failure.code, reason = %failure.message, "Official plugin action not done"),
        }
        match action {
            Action::Uninstall => job.finish_plain(result.map(drop)),
            Action::Install | Action::Update => job.finish(result),
        }
    });
    Ok(id)
}

/// What `plugins.official.check_update` answers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct UpdateCheck {
    /// The latest release's version.
    pub latest: String,
    /// The installed copy's version, when known.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub installed: Option<String>,
    /// `latest` is newer than the installed copy.
    pub newer: bool,
}

/// Ask GitHub for `plugin`'s latest release (the redirect only) and compare
/// it with the installed copy. Remembered for the list.
pub(crate) async fn check_update(
    host: &Host,
    installer: &Arc<Installer>,
    jobs: &Jobs,
    plugin: OfficialPlugin,
) -> Result<UpdateCheck, Failure> {
    host.platform
        .supported(plugin)
        .map_err(|reason| Failure::new(super::UNSUPPORTED_PLATFORM, reason))?;
    let name = plugin.name();
    let entry = catalogue::entry(plugin);
    let client = release::client(&installer.endpoints, name).await?;
    let tag = release::latest_tag(&client, &installer.endpoints, entry.repository, name).await?;
    let latest = tag.trim_start_matches('v').to_owned();
    jobs.remember_latest(plugin, &latest);
    let installed = installed_version(host, installer, plugin).await;
    let newer = installed
        .as_deref()
        .is_some_and(|installed| catalogue::newer(&latest, installed));
    Ok(UpdateCheck {
        latest,
        installed,
        newer,
    })
}

/// The installed copy's version: NeuroWatch's receipt, else what the copy
/// answering at its default address says.
pub(crate) async fn installed_version(
    host: &Host,
    installer: &Arc<Installer>,
    plugin: OfficialPlugin,
) -> Option<String> {
    if let Some(managed) = here(installer, host, plugin, false).await.managed {
        return Some(managed.version);
    }
    super::hello(host.addresses.of(plugin), host.timing.probe)
        .await
        .filter(|manifest| manifest.id == plugin.manifest_id())
        .map(|manifest| manifest.version)
}

/// Added elsewhere: Enable would refuse at the end, so nothing is downloaded.
async fn refuse_if_added_elsewhere(cx: &Job<'_>) -> Result<(), Failure> {
    let st = cx.state.read().await;
    let servers = &st.config.plugins.servers;
    let statuses = st.plugins.status(servers);
    match adopt::find(
        cx.plugin,
        cx.host.addresses.of(cx.plugin),
        servers,
        &statuses,
    ) {
        adopt::Found::Elsewhere(server) => Err(adopt::added_elsewhere(cx.plugin, &server)),
        adopt::Found::AtDefault(_) | adopt::Found::None => Ok(()),
    }
}

/// Install (or, with `update`, Update) then Enable.
async fn install(cx: &Job<'_>, update: bool) -> Result<Outcome, Failure> {
    let (host, installer, plugin, job) = (cx.host, cx.installer, cx.plugin, cx.job);
    let name = plugin.name();
    let entry = catalogue::entry(plugin);
    let asset = entry.asset(&host.platform).ok_or_else(|| {
        Failure::new(
            super::UNSUPPORTED_PLATFORM,
            format!("{name} is not published for this computer"),
        )
    })?;
    refuse_if_added_elsewhere(cx).await?;
    if host.platform.os == Os::Linux && !host.services.user_services() {
        return Err(start::no_user_services(plugin));
    }
    let found = here(installer, host, plugin, true).await;
    if found.package {
        return Err(if update {
            Failure::new(
                NOT_MANAGED,
                format!("{name} was installed by its Linux package; update it with your package manager"),
            )
        } else {
            Failure::new(
                ALREADY_INSTALLED,
                format!(
                    "{name} is already installed by its Linux package; choose Enable to use it"
                ),
            )
        });
    }
    if found.installer {
        return Err(if update {
            Failure::new(
                NOT_MANAGED,
                format!("{name} was installed outside NeuroWatch (or changed since); update it the same way, with its installer"),
            )
        } else {
            Failure::new(
                ALREADY_INSTALLED,
                format!("{name} is already installed on this computer; choose Enable to use it"),
            )
        });
    }
    let installed = found
        .managed
        .as_ref()
        .map(|managed| managed.version.clone());
    if update && installed.is_none() {
        return Err(Failure::new(
            super::NOT_INSTALLED,
            format!("{name} is not installed by NeuroWatch; choose Install"),
        ));
    }

    job.step(Step::Resolving)?;
    let client = release::client(&installer.endpoints, name).await?;
    let tag = release::latest_tag(&client, &installer.endpoints, entry.repository, name).await?;
    let version = tag.trim_start_matches('v').to_owned();
    job.version(&version);
    cx.jobs.remember_latest(plugin, &version);
    if !catalogue::at_least(&version, entry.min_version) {
        return Err(failed(format!(
            "The latest release of {name} ({version}) is older than NeuroWatch can use ({} or later)",
            entry.min_version
        )));
    }
    if let Some(installed) = &installed {
        let latest_is_newer = catalogue::newer(&version, installed);
        if update && !latest_is_newer {
            return Err(Failure::new(
                UP_TO_DATE,
                format!("{name} {installed} is up to date (the latest release is {version})"),
            ));
        }
        let same = !latest_is_newer && !catalogue::newer(installed, &version);
        let intact = found.managed.as_ref().is_some_and(|managed| managed.intact);
        if !latest_is_newer && !(same && !intact) {
            // Installed already: nothing to download.
            job.step(Step::Starting)?;
            prepare_service(cx).await?;
            return adopt::enable(host, cx.state, plugin, job, cx.caller).await;
        }
    }

    // The job's own folder, for this download only.
    let places = installer
        .downloads
        .clone()
        .ok_or_else(|| failed("NeuroWatch has no folder to download into for this user"))?;
    let job_id = job.id().to_owned();
    let dir = tokio::task::spawn_blocking(move || {
        places.clean_leftovers(LEFTOVER_AGE);
        DownloadDir::create(&places, &job_id)
    })
    .await
    .map_err(|_| failed("Preparing the download stopped"))?
    .map_err(|error| {
        failed(format!(
            "NeuroWatch could not make a folder for the download: {error}"
        ))
    })?;

    let fetch = Fetch {
        client: &client,
        endpoints: &installer.endpoints,
        name,
        limit: release::ASSET_LIMIT,
        job: Some(job),
    };
    let release = release::resolve(
        &fetch,
        installer.sums.as_ref(),
        entry.repository,
        &tag,
        &asset,
    )
    .await?;

    job.step(Step::Downloading)?;
    let free = free_space(installer, host, dir.path()).await;
    let path = dir.path().join(&release.asset);
    let mut file = open_download(&path).map_err(|error| release::write_failure(name, &error))?;
    let downloaded = release::download(&fetch, &release.url, &mut file, &mut |length| {
        let needed = download_dir::needed(length);
        free.iter()
            .try_for_each(|free| download_dir::enough(name, *free, needed))
    })
    .await?;

    job.step(Step::Verifying)?;
    if downloaded.sha256 != release.digest {
        return Err(Failure::new(
            release::VERIFY_FAILED,
            format!("The download of {name} {version} does not match its signed checksum; it was not installed"),
        ));
    }

    job.step(Step::Installing)?;
    let installed_now = install_copy(cx, &release, file, &dir, &found).await;
    audit(
        cx,
        if update {
            Action::Update
        } else {
            Action::Install
        },
        Some(&version),
        installed.as_deref(),
        installed_now.as_ref().map(drop),
    )
    .await;
    let previous = installed_now?;
    drop(dir);

    // What was installed is started before anything else, even if the job
    // was cancelled meanwhile.
    job.enter(Step::Starting);
    start_new(cx, &version, previous).await?;
    adopt::enable(host, cx.state, plugin, job, cx.caller).await
}

/// The free bytes of the download's disk and the install folder's (each
/// `None` when unknown, as when it takes too long to read).
async fn free_space(installer: &Installer, host: &Host, download: &Path) -> Vec<Option<u64>> {
    let mut folders = vec![download.to_owned()];
    match &host.places {
        InstallPlaces::Linux(places) => folders.extend(places.managed_root.clone()),
        InstallPlaces::Windows(_) => folders.extend(installer.programs.clone()),
        InstallPlaces::Unsupported => {}
    }
    let read = installer.free_space;
    let count = folders.len();
    let reading = tokio::task::spawn_blocking(move || {
        folders
            .iter()
            .map(|folder| read(folder))
            .collect::<Vec<_>>()
    });
    match tokio::time::timeout(SPACE_LIMIT, reading).await {
        Ok(Ok(free)) => free,
        _ => vec![None; count],
    }
}

/// A new file for the download: only this user's (Linux), only readable by
/// others while written (Windows).
fn open_download(path: &Path) -> std::io::Result<std::fs::File> {
    #[cfg(windows)]
    {
        super::install_windows::create_download(path)
    }
    #[cfg(not(windows))]
    {
        let mut options = std::fs::OpenOptions::new();
        options.read(true).write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        options.open(path)
    }
}

/// Install the verified download; on Linux, the version `current` named
/// before (to go back to if the new one does not start).
async fn install_copy(
    cx: &Job<'_>,
    release: &Release,
    file: std::fs::File,
    dir: &DownloadDir,
    found: &Here,
) -> Result<Option<String>, Failure> {
    match cx.host.platform.os {
        Os::Linux => install_linux_copy(cx, release, file).await,
        Os::Windows => install_windows_copy(cx, release, file, dir, found).await,
        Os::Other => Err(failed("NeuroWatch cannot install plugins on this computer")),
    }
}

#[cfg(unix)]
async fn install_linux_copy(
    cx: &Job<'_>,
    release: &Release,
    file: std::fs::File,
) -> Result<Option<String>, Failure> {
    let target = cx
        .installer
        .linux(&cx.host.places)
        .ok_or_else(|| failed("NeuroWatch does not know where to install plugins for this user"))?;
    let services = Arc::clone(&cx.host.services);
    let release = release.clone();
    let plugin = cx.plugin;
    tokio::task::spawn_blocking(move || {
        let mut file = file;
        put_in_place(&target, plugin, &mut file, &release, services.as_ref())
    })
    .await
    .map_err(|_| failed("Installing stopped unexpectedly"))?
}

#[cfg(not(unix))]
async fn install_linux_copy(
    _: &Job<'_>,
    _: &Release,
    _: std::fs::File,
) -> Result<Option<String>, Failure> {
    Err(failed("NeuroWatch cannot install a Linux plugin here"))
}

/// Unpack, check, set up the service, then point `current` at the new
/// version (last, so a failure before leaves the running copy as it was).
#[cfg(unix)]
fn put_in_place(
    target: &LinuxTarget,
    plugin: OfficialPlugin,
    file: &mut std::fs::File,
    release: &Release,
    services: &dyn start::Services,
) -> Result<Option<String>, Failure> {
    target.unpack(plugin, file, release, services)?;
    let in_place = set_up_unit(target, plugin, services)
        .and_then(|()| target.activate(plugin, &release.version));
    if in_place.is_err()
        && target.current_version(plugin).as_deref() != Some(release.version.as_str())
    {
        // Not running: no version folder is left behind.
        let _ = std::fs::remove_dir_all(target.version_dir(plugin, &release.version));
    }
    in_place
}

/// The unit file written, the service manager told, the unit enabled.
#[cfg(unix)]
fn set_up_unit(
    target: &LinuxTarget,
    plugin: OfficialPlugin,
    services: &dyn start::Services,
) -> Result<(), Failure> {
    let unit = catalogue::entry(plugin).linux_unit;
    if target.write_unit(plugin)? {
        services
            .reload_user_units()
            .map_err(|why| failed(format!("The service manager did not take {unit}: {why}")))?;
    }
    services.enable_user_unit(unit).map_err(|why| {
        failed(format!(
            "{} could not be set to start when you sign in: {why}",
            plugin.name()
        ))
    })
}

#[cfg(windows)]
async fn install_windows_copy(
    cx: &Job<'_>,
    release: &Release,
    file: std::fs::File,
    dir: &DownloadDir,
    found: &Here,
) -> Result<Option<String>, Failure> {
    use super::install_windows;
    let name = cx.plugin.name();
    let programs = cx.installer.programs.clone().ok_or_else(|| {
        failed("NeuroWatch does not know where programs are installed for this user")
    })?;
    let receipt_path = cx
        .installer
        .receipts
        .path(cx.plugin, None)
        .ok_or_else(|| failed("NeuroWatch has nowhere to record the install"))?;
    let installer_path = dir.path().join(&release.asset);
    let log = dir.path().join("install.log");
    let replacing = found
        .managed
        .as_ref()
        .and_then(|_| cx.installer.receipts.read(cx.plugin, None))
        .and_then(|receipt| receipt.binary_hash());
    let release = release.clone();
    let plugin = cx.plugin;
    tokio::task::spawn_blocking(move || {
        let (protected, hash) =
            install_windows::protect(file, &installer_path).map_err(|error| {
                failed(format!("The download of {name} could not be read: {error}"))
            })?;
        if hash != release.digest {
            return Err(Failure::new(
                release::VERIFY_FAILED,
                format!("The download of {name} changed before it was run; it was not installed"),
            ));
        }
        let binary = install_windows::install(
            &programs,
            plugin,
            &installer_path,
            protected,
            &log,
            replacing,
        )?;
        if let Some(folder) = receipt_path.parent() {
            std::fs::create_dir_all(folder).map_err(|error| {
                failed(format!("NeuroWatch could not record the install: {error}"))
            })?;
        }
        InstallReceipt::new(
            plugin,
            &release.version,
            &release.tag,
            &release.asset,
            &release.digest,
            &binary,
        )
        .write(&receipt_path)
        .map_err(|error| failed(format!("NeuroWatch could not record the install: {error}")))?;
        Ok(None)
    })
    .await
    .map_err(|_| failed("Installing stopped unexpectedly"))?
}

#[cfg(not(windows))]
async fn install_windows_copy(
    _: &Job<'_>,
    _: &Release,
    _: std::fs::File,
    _: &DownloadDir,
    _: &Here,
) -> Result<Option<String>, Failure> {
    Err(failed("NeuroWatch cannot run a Windows installer here"))
}

/// The copy installed already: its service ready to start (Linux), so
/// Enable can start it.
async fn prepare_service(cx: &Job<'_>) -> Result<(), Failure> {
    #[cfg(unix)]
    {
        if cx.host.platform.os == Os::Linux {
            let target = cx.installer.linux(&cx.host.places).ok_or_else(|| {
                failed("NeuroWatch does not know where plugins are installed for this user")
            })?;
            let services = Arc::clone(&cx.host.services);
            let plugin = cx.plugin;
            return tokio::task::spawn_blocking(move || {
                set_up_unit(&target, plugin, services.as_ref())
            })
            .await
            .map_err(|_| failed("Preparing the plugin's service stopped"))?;
        }
    }
    let _ = cx;
    Ok(())
}

/// The copy of `version` just installed answers at its address. On Linux
/// its service is restarted; if it does not answer, the version before is
/// put back (an update) and the failure reported.
async fn start_new(cx: &Job<'_>, version: &str, previous: Option<String>) -> Result<(), Failure> {
    let name = cx.plugin.name();
    let unit = catalogue::entry(cx.plugin).linux_unit;
    if cx.host.platform.os != Os::Linux {
        // Windows: its installer starts it; Enable starts it if not.
        let _ = answers(cx, version).await;
        return Ok(());
    }
    let services = Arc::clone(&cx.host.services);
    let restarted = tokio::task::spawn_blocking(move || services.restart_user_unit(unit))
        .await
        .unwrap_or_else(|_| Err("stopped".into()));
    let started = match restarted {
        Ok(()) => answers(cx, version).await,
        Err(why) => Err(why),
    };
    match started {
        Ok(()) => {
            tidy_versions(cx, version).await;
            Ok(())
        }
        Err(why) => {
            let back = match previous {
                Some(previous) => go_back(cx, version, &previous).await,
                None => String::new(),
            };
            Err(Failure::new(
                super::DID_NOT_START,
                format!("{name} {version} was installed but did not start ({why}){back}; see: systemctl --user status {unit}"),
            ))
        }
    }
}

/// Within `host.timing.start`, the plugin answers at its default address as
/// `version`.
async fn answers(cx: &Job<'_>, version: &str) -> Result<(), String> {
    let address = cx.host.addresses.of(cx.plugin);
    let deadline = Instant::now() + cx.host.timing.start;
    let mut heard = None;
    loop {
        if let Some(manifest) = super::hello(address, cx.host.timing.probe).await {
            if manifest.id == cx.plugin.manifest_id()
                && !catalogue::newer(&manifest.version, version)
                && !catalogue::newer(version, &manifest.version)
            {
                return Ok(());
            }
            heard = Some(manifest.version);
        }
        if Instant::now() >= deadline {
            return Err(match heard {
                Some(other) => format!("version {other} answers instead"),
                None => "it does not answer".to_owned(),
            });
        }
        tokio::time::sleep(cx.host.timing.poll).await;
    }
}

#[cfg(unix)]
async fn tidy_versions(cx: &Job<'_>, version: &str) {
    if let Some(target) = cx.installer.linux(&cx.host.places) {
        let (plugin, version) = (cx.plugin, version.to_owned());
        let _ = tokio::task::spawn_blocking(move || target.remove_other_versions(plugin, &version))
            .await;
    }
}

#[cfg(not(unix))]
async fn tidy_versions(_: &Job<'_>, _: &str) {}

/// Point `current` back at `previous`, restart, and remove `failed_version`.
/// Words for the message.
#[cfg(unix)]
async fn go_back(cx: &Job<'_>, failed_version: &str, previous: &str) -> String {
    let Some(target) = cx.installer.linux(&cx.host.places) else {
        return String::new();
    };
    let services = Arc::clone(&cx.host.services);
    let unit = catalogue::entry(cx.plugin).linux_unit;
    let (plugin, failed_version, previous) =
        (cx.plugin, failed_version.to_owned(), previous.to_owned());
    let restored = tokio::task::spawn_blocking(move || {
        target
            .activate(plugin, &previous)
            .map_err(|failure| failure.message)?;
        services.restart_user_unit(unit)?;
        let _ = std::fs::remove_dir_all(target.version_dir(plugin, &failed_version));
        Ok::<_, String>(previous)
    })
    .await
    .unwrap_or_else(|_| Err("stopped".into()));
    match restored {
        Ok(previous) => format!("; version {previous} runs again"),
        Err(why) => format!("; going back to the version before did not work either ({why})"),
    }
}

#[cfg(not(unix))]
async fn go_back(_: &Job<'_>, _: &str, _: &str) -> String {
    String::new()
}

/// Remove NeuroWatch's copy (only that), then, unless another copy stays
/// installed, the plugin's server at its default address
/// ([`remove_server`]).
async fn uninstall(cx: &Job<'_>) -> Result<(), Failure> {
    let name = cx.plugin.name();
    let found = here(cx.installer, cx.host, cx.plugin, true).await;
    let Some(managed) = found.managed.clone() else {
        return Err(if found.package {
            Failure::new(
                NOT_MANAGED,
                format!("{name} was installed by its Linux package; remove it with your package manager"),
            )
        } else if found.installer {
            Failure::new(
                NOT_MANAGED,
                format!(
                    "{name} was installed outside NeuroWatch; remove it in Windows Settings, Apps"
                ),
            )
        } else {
            Failure::new(
                super::NOT_INSTALLED,
                format!("NeuroWatch has not installed {name} on this computer"),
            )
        });
    };
    cx.job.step(Step::Removing)?;
    let removed = remove_copy(cx).await;
    audit(
        cx,
        Action::Uninstall,
        Some(&managed.version),
        None,
        removed.as_ref().map(drop),
    )
    .await;
    removed?;
    if found.package || found.installer {
        // Another copy stays installed here and answers at the same address:
        // its server, approval and bindings are still in use.
        return Ok(());
    }
    remove_server(cx).await
}

/// After the copy was removed: the recorder's server at the plugin's default
/// address (whatever its id, a bundled-era one too; never a hosted one), its
/// approval and its camera bindings, removed as `plugins.set` removes a
/// server ([`replace_plugins`]: saved, or put back when saving fails; the
/// approval's stored credential forgotten). The plugin at another address
/// and other plugins stay. Audited as the configuration change of a
/// `plugins.set` request is ([`record_config_change`]), as the user who
/// started the job, marked [`BY_INSTALL`].
async fn remove_server(cx: &Job<'_>) -> Result<(), Failure> {
    let name = cx.plugin.name();
    let Ok(default) = address_key(cx.host.addresses.of(cx.plugin)) else {
        return Ok(());
    };
    let mut st = cx.state.write().await;
    let at_default = |server: &PluginServer| {
        server.managed.is_none() && address_key(&server.address).ok().as_ref() == Some(&default)
    };
    let removed: Vec<String> = st
        .config
        .plugins
        .servers
        .iter()
        .filter(|server| at_default(server))
        .map(|server| server.id.clone())
        .collect();
    if removed.is_empty() {
        return Ok(());
    }
    let mut next = st.config.plugins.clone();
    next.servers.retain(|server| !at_default(server));
    next.bindings
        .retain(|binding| !removed.contains(&binding.server));
    // Compared as the audit hook compares a `plugins.set` request; under this
    // one lock, so only this removal is in it. Nothing below waits.
    let before = adopt::config_json(&st);
    let replaced = replace_plugins(&mut st, next);
    let after = match &replaced {
        Ok(()) | Err(ReplaceFailed::Forget(_)) => Ok(adopt::config_json(&st)),
        Err(ReplaceFailed::Save(why)) => Err(RpcError::internal(why.clone())),
    };
    record_config_change(
        &st.audit,
        cx.caller,
        "plugins.set",
        &before,
        after.as_ref(),
        BY_INSTALL,
    );
    drop(st);
    match replaced {
        Ok(()) => {
            tracing::info!(
                plugin = cx.plugin.manifest_id(),
                servers = ?removed,
                "Removed an uninstalled official plugin from the recorder's plugins"
            );
            Ok(())
        }
        Err(ReplaceFailed::Save(why)) => Err(Failure::new(
            super::SAVE_FAILED,
            format!("{name} was uninstalled, but NeuroWatch could not remove it from its plugins ({why}); remove it on the Plugins page"),
        )),
        Err(ReplaceFailed::Forget(why)) => Err(Failure::new(
            super::CREDENTIAL_NOT_REMOVED,
            format!("{name} was uninstalled. {why}"),
        )),
    }
}

async fn remove_copy(cx: &Job<'_>) -> Result<(), Failure> {
    match cx.host.platform.os {
        Os::Linux => remove_linux_copy(cx).await,
        Os::Windows => remove_windows_copy(cx).await,
        Os::Other => Err(failed("NeuroWatch cannot remove plugins on this computer")),
    }
}

#[cfg(unix)]
async fn remove_linux_copy(cx: &Job<'_>) -> Result<(), Failure> {
    let target = cx.installer.linux(&cx.host.places).ok_or_else(|| {
        failed("NeuroWatch does not know where plugins are installed for this user")
    })?;
    let services = Arc::clone(&cx.host.services);
    let plugin = cx.plugin;
    tokio::task::spawn_blocking(move || {
        let unit = catalogue::entry(plugin).linux_unit;
        let ours = target.unit_is_ours(plugin) == Some(true);
        if ours && services.user_services() {
            services.remove_user_unit(unit).map_err(|why| {
                failed(format!("{} could not be stopped: {why}", plugin.name()))
            })?;
        }
        if target.remove_unit(plugin)? && services.user_services() {
            // The unit is gone whatever the service manager says now.
            if let Err(why) = services.reload_user_units() {
                tracing::warn!(unit, reason = %why, "The service manager was not told a unit was removed");
            }
        }
        target.remove_all(plugin)
    })
    .await
    .map_err(|_| failed("Removing stopped unexpectedly"))?
}

#[cfg(not(unix))]
async fn remove_linux_copy(_: &Job<'_>) -> Result<(), Failure> {
    Err(failed("NeuroWatch cannot remove a Linux plugin here"))
}

#[cfg(windows)]
async fn remove_windows_copy(cx: &Job<'_>) -> Result<(), Failure> {
    let programs = cx.installer.programs.clone().ok_or_else(|| {
        failed("NeuroWatch does not know where programs are installed for this user")
    })?;
    let receipt = cx.installer.receipts.path(cx.plugin, None);
    let plugin = cx.plugin;
    tokio::task::spawn_blocking(move || {
        super::install_windows::uninstall(&programs, plugin)?;
        if let Some(receipt) = receipt {
            let _ = std::fs::remove_file(receipt);
        }
        Ok(())
    })
    .await
    .map_err(|_| failed("Removing stopped unexpectedly"))?
}

#[cfg(not(windows))]
async fn remove_windows_copy(_: &Job<'_>) -> Result<(), Failure> {
    Err(failed("NeuroWatch cannot run a Windows uninstaller here"))
}

/// One audit entry for an install, update or uninstall, as the user who
/// started it.
async fn audit(
    cx: &Job<'_>,
    action: Action,
    version: Option<&str>,
    previous: Option<&str>,
    result: Result<(), &Failure>,
) {
    let log = Arc::clone(&cx.state.read().await.audit);
    let details = json!({
        "by": BY_INSTALL,
        "plugin": cx.plugin.manifest_id(),
        "version": version,
        "previous_version": previous,
        "error": result.err().map(|failure| failure.code),
    });
    log.record(NewEntry::new(
        cx.caller,
        AuditAction::SettingChanged,
        format!("plugins.official.{}", action.name()),
        details,
        result.is_ok(),
    ));
}

#[cfg(all(test, target_os = "linux"))]
#[path = "manage_tests.rs"]
mod tests;
