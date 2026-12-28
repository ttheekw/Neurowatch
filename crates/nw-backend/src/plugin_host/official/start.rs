//! Where an official plugin is installed on this computer, and how to start
//! an installed copy that is not running. The recorder never stops one.
//!
//! - **Linux**: the package installs `/opt/<program>/bin/<program>` and a
//!   systemd unit that runs it as the signed-in user. A stopped copy is
//!   started with `systemctl --user start <unit>`. A unit installed as a
//!   system service is not started (that needs an administrator: the reason
//!   names the command); nor is anything started without a systemd user
//!   session (containers, minimal hosts).
//! - **Windows**: the per-user installer installs
//!   `%LOCALAPPDATA%\Programs\<name>\bin\<program>.exe` and the launcher it
//!   starts at sign-in; a stopped copy is started through that launcher.
use super::catalogue::{self, Os, Platform};
use super::environment;
use super::Failure;
use crate::plugin_host::provenance::{InstallPlaces, OfficialPlugin, WindowsPlaces};
use serde::Serialize;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// How long `systemctl --user start` may take.
const START_COMMAND_LIMIT: Duration = Duration::from_secs(20);

/// Where a systemd unit is installed, if anywhere.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum UnitKind {
    /// A user unit: started as the signed-in user.
    User,
    /// A system unit only.
    System,
    Missing,
}

/// The system's service manager and program starter (faked in tests).
///
/// The methods with a default are used by Install, Update and Uninstall
/// only; by default they do nothing and say so.
pub(crate) trait Services: Send + Sync {
    /// A systemd user session runs for the recorder's user (Linux).
    fn user_services(&self) -> bool;
    /// Where `unit` is installed (Linux).
    fn unit(&self, unit: &str) -> UnitKind;
    /// `systemctl --user start <unit>`, bounded (Linux).
    fn start_user_unit(&self, unit: &str) -> Result<(), String>;
    /// Start `program` detached from the recorder (Windows).
    fn launch(&self, program: &Path) -> Result<(), String>;
    /// `systemctl --user daemon-reload`, bounded (Linux).
    fn reload_user_units(&self) -> Result<(), String> {
        Err(NOT_HERE.into())
    }
    /// `systemctl --user enable <unit>`, bounded (Linux).
    fn enable_user_unit(&self, _unit: &str) -> Result<(), String> {
        Err(NOT_HERE.into())
    }
    /// `systemctl --user restart <unit>`, bounded (Linux).
    fn restart_user_unit(&self, _unit: &str) -> Result<(), String> {
        Err(NOT_HERE.into())
    }
    /// `systemctl --user disable --now <unit>`, bounded (Linux).
    fn remove_user_unit(&self, _unit: &str) -> Result<(), String> {
        Err(NOT_HERE.into())
    }
    /// `<program> --check`, bounded: the program can run here (its own
    /// libraries load). Its output when it fails.
    fn check_program(&self, _program: &Path) -> Result<(), String> {
        Err(NOT_HERE.into())
    }
}

const NOT_HERE: &str = "not available on this computer";

/// How long `<program> --check` may take.
const CHECK_LIMIT: Duration = Duration::from_secs(60);
/// The most of its output kept for the message.
const CHECK_OUTPUT: usize = 2000;

/// An installed copy of an official plugin.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct Installed {
    /// `linux_package`, `windows_installer` or `recorder_managed`.
    pub source: &'static str,
    /// The installed program.
    pub path: String,
    /// The version of the copy answering at its default address, when one does.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
}

/// The Linux package's program under `package_root` (`/`):
/// `/opt/<program>/bin/<program>`.
fn package_program(package_root: &Path, plugin: OfficialPlugin) -> PathBuf {
    let folder = catalogue::entry(plugin).linux_package_dir();
    package_root
        .join(folder.trim_start_matches('/'))
        .join("bin")
        .join(plugin.binary())
}

/// The Windows installer's `bin` folder under `programs`.
fn installer_bin(programs: &str, plugin: OfficialPlugin) -> PathBuf {
    Path::new(programs)
        .join(catalogue::entry(plugin).windows_folder())
        .join("bin")
}

/// The program of the copy NeuroWatch installed on Linux, through its
/// `current` link: `<managed root>/<program>/current/<program>/bin/<program>`.
pub(crate) fn managed_program(managed_root: &Path, plugin: OfficialPlugin) -> PathBuf {
    managed_root
        .join(plugin.binary())
        .join("current")
        .join(plugin.binary())
        .join("bin")
        .join(plugin.binary())
}

/// The installed copy of `plugin`, found where its package or installer puts
/// it, else (Linux) where NeuroWatch installs it. On Windows NeuroWatch
/// installs with the plugin's own installer, into its folder: which copy is
/// NeuroWatch's is told by its receipt (`official::manage`).
pub(crate) fn installed(
    plugin: OfficialPlugin,
    platform: &Platform,
    places: &InstallPlaces,
) -> Option<Installed> {
    let (source, path) = match (platform.os, places) {
        (Os::Linux, InstallPlaces::Linux(places)) => {
            let package = package_program(&places.package_root, plugin);
            let managed = places
                .managed_root
                .as_deref()
                .map(|root| managed_program(root, plugin))
                .filter(|program| !package.is_file() && program.is_file());
            match managed {
                Some(program) => ("recorder_managed", program),
                None => ("linux_package", package),
            }
        }
        (Os::Windows, InstallPlaces::Windows(places)) => (
            "windows_installer",
            installer_bin(places.programs.as_deref()?, plugin)
                .join(format!("{}.exe", plugin.binary())),
        ),
        _ => return None,
    };
    path.is_file().then(|| Installed {
        source,
        path: path.to_string_lossy().into_owned(),
        version: None,
    })
}

/// How a stopped copy is started.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum StartAction {
    /// `systemctl --user start <unit>`.
    UserUnit(&'static str),
    /// The Windows installer's launcher.
    Launch(PathBuf),
}

/// How to start `plugin`'s installed copy, or why it cannot be.
pub(crate) fn plan(
    plugin: OfficialPlugin,
    platform: &Platform,
    places: &InstallPlaces,
    services: &dyn Services,
) -> Result<StartAction, Failure> {
    let entry = catalogue::entry(plugin);
    let name = plugin.name();
    if installed(plugin, platform, places).is_none() {
        return Err(Failure::new(
            super::NOT_INSTALLED,
            format!("{name} is not installed on this computer; install it, then try again"),
        ));
    }
    match (platform.os, places) {
        (Os::Linux, InstallPlaces::Linux(_)) => {
            if !services.user_services() {
                return Err(no_user_services(plugin));
            }
            match services.unit(entry.linux_unit) {
                UnitKind::User => Ok(StartAction::UserUnit(entry.linux_unit)),
                UnitKind::System => Err(Failure::new(
                    super::DID_NOT_START,
                    format!(
                        "{name} is installed as a system service, which NeuroWatch does not start. Start it with: sudo systemctl start {}",
                        entry.linux_unit
                    ),
                )),
                UnitKind::Missing => Err(Failure::new(
                    super::DID_NOT_START,
                    format!(
                        "{name}'s package has no service to start it with; install the package again, or start {} yourself",
                        plugin.binary()
                    ),
                )),
            }
        }
        (
            Os::Windows,
            InstallPlaces::Windows(WindowsPlaces {
                programs: Some(programs),
            }),
        ) => {
            let launcher = installer_bin(programs, plugin).join(entry.windows_launcher);
            if launcher.is_file() {
                Ok(StartAction::Launch(launcher))
            } else {
                Err(Failure::new(
                    super::DID_NOT_START,
                    format!("{name} is installed but its launcher is missing; install it again"),
                ))
            }
        }
        _ => Err(Failure::new(
            super::UNSUPPORTED_PLATFORM,
            format!("NeuroWatch cannot start {name} on this computer"),
        )),
    }
}

pub(crate) fn no_user_services(plugin: OfficialPlugin) -> Failure {
    Failure::new(
        super::NO_USER_SERVICES,
        format!(
            "This computer has no user service manager (systemd) to run {} as your account; start {} yourself, then try again",
            plugin.name(),
            plugin.binary()
        ),
    )
}

/// Run `action` (blocking; call it off the async threads).
pub(crate) fn run(action: &StartAction, services: &dyn Services) -> Result<(), String> {
    match action {
        StartAction::UserUnit(unit) => services.start_user_unit(unit),
        StartAction::Launch(program) => services.launch(program),
    }
}

/// The real system.
pub(crate) struct SystemServices;

/// Where systemd looks for user units and for system units.
const USER_UNIT_DIRS: [&str; 4] = [
    "/etc/systemd/user",
    "/usr/local/lib/systemd/user",
    "/usr/lib/systemd/user",
    "/lib/systemd/user",
];
const SYSTEM_UNIT_DIRS: [&str; 4] = [
    "/etc/systemd/system",
    "/usr/local/lib/systemd/system",
    "/usr/lib/systemd/system",
    "/lib/systemd/system",
];

impl Services for SystemServices {
    fn user_services(&self) -> bool {
        #[cfg(target_os = "linux")]
        {
            // The user manager's private socket: present while it runs.
            let runtime = std::env::var_os("XDG_RUNTIME_DIR")
                .filter(|dir| !dir.is_empty())
                .map(PathBuf::from)
                // SAFETY: geteuid has no preconditions and cannot fail.
                .unwrap_or_else(|| {
                    PathBuf::from(format!("/run/user/{}", unsafe { libc::geteuid() }))
                });
            std::fs::symlink_metadata(runtime.join("systemd").join("private")).is_ok()
        }
        #[cfg(not(target_os = "linux"))]
        {
            false
        }
    }

    fn unit(&self, unit: &str) -> UnitKind {
        fn found(dirs: impl IntoIterator<Item = PathBuf>, unit: &str) -> bool {
            dirs.into_iter()
                .any(|dir| std::fs::symlink_metadata(dir.join(unit)).is_ok())
        }
        let user = USER_UNIT_DIRS
            .iter()
            .map(PathBuf::from)
            .chain(dirs::config_dir().map(|dir| dir.join("systemd").join("user")));
        if found(user, unit) {
            return UnitKind::User;
        }
        if found(SYSTEM_UNIT_DIRS.iter().map(PathBuf::from), unit) {
            return UnitKind::System;
        }
        UnitKind::Missing
    }

    fn start_user_unit(&self, unit: &str) -> Result<(), String> {
        let mut command = std::process::Command::new("systemctl");
        command.args(["--user", "start", unit]);
        match run_bounded(command, START_COMMAND_LIMIT)? {
            status if status.success() => Ok(()),
            status => Err(format!(
                "systemctl --user start {unit} did not work ({status}); see: systemctl --user status {unit}"
            )),
        }
    }

    fn reload_user_units(&self) -> Result<(), String> {
        systemctl(&["daemon-reload"])
    }

    fn enable_user_unit(&self, unit: &str) -> Result<(), String> {
        systemctl(&["enable", unit])
    }

    fn restart_user_unit(&self, unit: &str) -> Result<(), String> {
        systemctl(&["restart", unit])
    }

    fn remove_user_unit(&self, unit: &str) -> Result<(), String> {
        systemctl(&["disable", "--now", unit])
    }

    fn check_program(&self, program: &Path) -> Result<(), String> {
        run_check(program)
    }

    fn launch(&self, program: &Path) -> Result<(), String> {
        let mut command = std::process::Command::new(program);
        command
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null());
        if let Some(folder) = program.parent() {
            command.current_dir(folder);
        }
        environment::separate(&mut command);
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            const DETACHED_PROCESS: u32 = 0x0000_0008;
            const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            command.creation_flags(DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP | CREATE_NO_WINDOW);
        }
        // Not waited for: it runs on its own, and the recorder never stops it.
        command
            .spawn()
            .map(drop)
            .map_err(|error| format!("Could not start {}: {error}", program.display()))
    }
}

/// `systemctl --user <args>`, bounded.
fn systemctl(args: &[&str]) -> Result<(), String> {
    let mut command = std::process::Command::new("systemctl");
    command.arg("--user").args(args);
    let shown = args.join(" ");
    match run_bounded(command, START_COMMAND_LIMIT)? {
        status if status.success() => Ok(()),
        status => Err(format!("systemctl --user {shown} did not work ({status})")),
    }
}

/// `<program> --check` in its own folder, within [`CHECK_LIMIT`]; its
/// output (shortened) when it fails.
pub(crate) fn run_check(program: &Path) -> Result<(), String> {
    use std::io::Read;
    let mut command = std::process::Command::new(program);
    command
        .arg("--check")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    if let Some(folder) = program.parent() {
        command.current_dir(folder);
    }
    environment::separate(&mut command);
    let mut child = command
        .spawn()
        .map_err(|error| format!("It could not be run: {error}"))?;
    // Read both outputs as they come (a full pipe would stall the program),
    // keeping the first part of each. Not waited for long: a process the
    // program left behind may hold them open.
    let keep = |stream: Option<Box<dyn Read + Send>>| {
        let (sender, receiver) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let mut kept = Vec::new();
            if let Some(mut stream) = stream {
                let mut buffer = [0u8; 4096];
                while let Ok(read) = stream.read(&mut buffer) {
                    if read == 0 {
                        break;
                    }
                    let room = CHECK_OUTPUT.saturating_sub(kept.len());
                    kept.extend_from_slice(buffer.get(..read.min(room)).unwrap_or_default());
                }
            }
            let _ = sender.send(kept);
        });
        receiver
    };
    let stdout = keep(
        child
            .stdout
            .take()
            .map(|out| Box::new(out) as Box<dyn Read + Send>),
    );
    let stderr = keep(
        child
            .stderr
            .take()
            .map(|err| Box::new(err) as Box<dyn Read + Send>),
    );
    let deadline = Instant::now() + CHECK_LIMIT;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Ok(status),
            Ok(None) if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(50));
            }
            Ok(None) => {
                let _ = child.kill();
                let _ = child.wait();
                break Err("It did not finish its check in time".to_owned());
            }
            Err(error) => break Err(error.to_string()),
        }
    };
    let collected = |receiver: std::sync::mpsc::Receiver<Vec<u8>>| {
        receiver
            .recv_timeout(Duration::from_secs(2))
            .unwrap_or_default()
    };
    let mut output = collected(stderr);
    output.extend(collected(stdout));
    let output = String::from_utf8_lossy(&output);
    let output: String = output.trim().chars().take(CHECK_OUTPUT).collect();
    match status? {
        status if status.success() => Ok(()),
        status if output.is_empty() => Err(format!("Its check failed ({status})")),
        status => Err(format!("Its check failed ({status}): {output}")),
    }
}

/// Run `command` with no input or output, killing it after `limit`.
fn run_bounded(
    mut command: std::process::Command,
    limit: Duration,
) -> Result<std::process::ExitStatus, String> {
    let mut child = command
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .map_err(|error| format!("Could not run systemctl: {error}"))?;
    let deadline = Instant::now() + limit;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return Ok(status),
            Ok(None) if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(50));
            }
            Ok(None) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err("systemctl did not answer in time".into());
            }
            Err(error) => return Err(error.to_string()),
        }
    }
}

/// Platform-neutral: these run on Windows too.
#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)] // test code
mod tests {
    use super::*;

    /// Never starts anything.
    struct NoServices;

    impl Services for NoServices {
        fn user_services(&self) -> bool {
            false
        }
        fn unit(&self, _: &str) -> UnitKind {
            UnitKind::Missing
        }
        fn start_user_unit(&self, _: &str) -> Result<(), String> {
            panic!("nothing is started while planning")
        }
        fn launch(&self, _: &Path) -> Result<(), String> {
            panic!("nothing is started while planning")
        }
    }

    #[test]
    fn the_windows_installers_copy_is_planned_through_its_launcher() {
        let programs =
            std::env::temp_dir().join(format!("nw-off-start-{}", uuid::Uuid::new_v4().simple()));
        let bin = programs.join("NeuroWatch Detect").join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let platform = Platform {
            os: Os::Windows,
            arch: "x86_64".into(),
        };
        let places = InstallPlaces::Windows(WindowsPlaces {
            programs: Some(programs.to_string_lossy().into_owned()),
        });
        let planned = || plan(OfficialPlugin::Detect, &platform, &places, &NoServices);

        assert_eq!(planned().unwrap_err().code, super::super::NOT_INSTALLED);
        std::fs::write(bin.join("nw-detect.exe"), b"").unwrap();
        let installed = installed(OfficialPlugin::Detect, &platform, &places).unwrap();
        assert_eq!(installed.source, "windows_installer");
        let failure = planned().unwrap_err();
        assert_eq!(failure.code, super::super::DID_NOT_START);
        assert!(failure.message.contains("launcher"), "{}", failure.message);
        std::fs::write(bin.join("nw-detect-launcher.exe"), b"").unwrap();
        assert_eq!(
            planned().unwrap(),
            StartAction::Launch(bin.join("nw-detect-launcher.exe"))
        );
        // Not where the Windows installer puts it: nothing to start.
        let elsewhere = InstallPlaces::Windows(WindowsPlaces { programs: None });
        assert_eq!(
            plan(OfficialPlugin::Detect, &platform, &elsewhere, &NoServices)
                .unwrap_err()
                .code,
            super::super::NOT_INSTALLED
        );
        let _ = std::fs::remove_dir_all(&programs);
    }
}
