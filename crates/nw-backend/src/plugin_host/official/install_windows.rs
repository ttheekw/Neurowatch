//! NeuroWatch's own copy of a plugin on Windows: the plugin's own per-user
//! installer (Inno Setup, `PrivilegesRequired=lowest`), run silently.
//!
//! It installs into `%LOCALAPPDATA%\Programs\<name>`, adds the Startup
//! shortcut to `bin\<program>-launcher.exe` and starts that launcher when it
//! ends (even when silent). NeuroWatch then records the installed program's
//! SHA-256 in its receipt (`receipt.rs`): that copy is NeuroWatch's as long
//! as its program still matches.
//!
//! **The downloaded file is protected between its check and its run**: it is
//! written into the job's own folder under `%LOCALAPPDATA%` with a handle
//! that lets others only read it; once written, that handle is closed and the
//! file opened again for reading only, sharing reading only (no writing, no
//! deleting), and hashed again *through that handle*: the hash compared with
//! the signed digest is of the bytes nothing else can change any more. That
//! handle is held until the installer process has been created. (The short
//! moment between the two handles is covered by hashing again; it is not
//! closed.)
//!
//! **Uninstall** runs the installer's own uninstaller (`unins000.exe` in the
//! install folder) silently and waits until the program is gone.
use super::catalogue;
use super::environment;
use super::release::ASSET_LIMIT;
use super::Failure;
use crate::plugin_host::provenance::{self, OfficialPlugin};
use std::fs::{File, OpenOptions};
use std::io::{Read, Seek};
use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

pub(crate) const INSTALL_FAILED: &str = "install_failed";
pub(crate) const BLOCKED_BY_WINDOWS: &str = "blocked_by_windows";

/// The installer's uninstaller, in the install folder.
pub(crate) const UNINSTALLER: &str = "unins000.exe";
/// The installer's flags: silent, no message boxes, no restart, no "Do you
/// want to install" prompt, close a running copy so its files can be
/// replaced, and a log in the job's folder.
const INSTALL_FLAGS: [&str; 5] = [
    "/VERYSILENT",
    "/SUPPRESSMSGBOXES",
    "/NORESTART",
    "/SP-",
    "/CLOSEAPPLICATIONS",
];
const UNINSTALL_FLAGS: [&str; 3] = ["/VERYSILENT", "/SUPPRESSMSGBOXES", "/NORESTART"];
const INSTALLER_LIMIT: Duration = Duration::from_secs(10 * 60);
/// How long the uninstaller may take to remove the program after it ended
/// (it finishes from a copy of itself).
const GONE_LIMIT: Duration = Duration::from_secs(60);

/// `FILE_SHARE_READ`.
const SHARE_READ: u32 = 0x0000_0001;
/// `CREATE_NO_WINDOW`.
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// Windows refused to start a program: access denied, a virus found, a
/// policy (AppLocker, Smart App Control, WDAC).
const BLOCKED_ERRORS: [i32; 5] = [5, 225, 226, 1260, 4551];

fn failed(message: impl Into<String>) -> Failure {
    Failure::new(INSTALL_FAILED, message)
}

/// The installer's folder for `plugin` under `programs`
/// (`%LOCALAPPDATA%\Programs`).
pub(crate) fn install_folder(programs: &Path, plugin: OfficialPlugin) -> PathBuf {
    programs.join(catalogue::entry(plugin).windows_folder())
}

pub(crate) fn program(programs: &Path, plugin: OfficialPlugin) -> PathBuf {
    install_folder(programs, plugin)
        .join("bin")
        .join(format!("{}.exe", plugin.binary()))
}

/// The download's file: new, others may only read it while it is written.
pub(crate) fn create_download(path: &Path) -> std::io::Result<File> {
    OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .share_mode(SHARE_READ)
        .open(path)
}

/// Close the written download and open it again read-only, shared for
/// reading only; its SHA-256 read through that handle.
pub(crate) fn protect(written: File, path: &Path) -> std::io::Result<(File, [u8; 32])> {
    drop(written);
    let mut protected = OpenOptions::new()
        .read(true)
        .share_mode(SHARE_READ)
        .open(path)?;
    let hash = provenance::sha256_limited(&mut protected, ASSET_LIMIT)?
        .ok_or_else(|| std::io::Error::other("the download grew"))?;
    protected.rewind()?;
    Ok((protected, hash))
}

/// What an Inno Setup exit code means.
fn exit_meaning(code: i32) -> &'static str {
    match code {
        1 => "it could not start",
        2 | 5 => "it was cancelled",
        3 | 4 => "it failed while installing",
        6 => "it was stopped",
        7 | 8 => "it cannot install now; restart Windows and try again",
        _ => "it failed",
    }
}

/// The end of the installer's log, for the message.
fn log_tail(log: &Path) -> String {
    let Ok(mut file) = File::open(log) else {
        return String::new();
    };
    let length = file.metadata().map(|metadata| metadata.len()).unwrap_or(0);
    let _ = file.seek(std::io::SeekFrom::Start(length.saturating_sub(1500)));
    let mut text = Vec::new();
    let _ = file.take(1500).read_to_end(&mut text);
    String::from_utf8_lossy(&text).trim().to_owned()
}

/// Run `program` with `args` silently; its exit code, within `limit`. While
/// it is being created, `protected` (when given) is held.
fn run(
    program: &Path,
    args: &[String],
    limit: Duration,
    protected: Option<File>,
    name: &str,
) -> Result<i32, Failure> {
    let mut command = std::process::Command::new(program);
    command
        .args(args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .creation_flags(CREATE_NO_WINDOW);
    if let Some(folder) = program.parent() {
        command.current_dir(folder);
    }
    // The installer starts the plugin when it ends, which inherits this.
    environment::separate(&mut command);
    let spawned = command.spawn();
    // The process exists (or never will): the file may be let go.
    drop(protected);
    let mut child = match spawned {
        Ok(child) => child,
        Err(error) if error.raw_os_error().is_some_and(|code| BLOCKED_ERRORS.contains(&code)) => {
            return Err(Failure::new(
                BLOCKED_BY_WINDOWS,
                format!(
                    "Windows blocked {name}'s installer (a security policy, Smart App Control or antivirus): {error}. Allow it, or install {name} yourself from its download page"
                ),
            ))
        }
        Err(error) => return Err(failed(format!("{name}'s installer could not be run: {error}"))),
    };
    let deadline = Instant::now() + limit;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return Ok(status.code().unwrap_or(-1)),
            Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(200)),
            Ok(None) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(failed(format!("{name}'s installer did not finish in time")));
            }
            Err(error) => return Err(failed(format!("{name}'s installer: {error}"))),
        }
    }
}

/// Run the verified installer at `installer` (held open by `protected`)
/// silently, logging into `log`. The installed program's SHA-256. When
/// `replacing` is the hash of the copy installed before, a program still
/// equal to it means the update did not happen.
pub(crate) fn install(
    programs: &Path,
    plugin: OfficialPlugin,
    installer: &Path,
    protected: File,
    log: &Path,
    replacing: Option<[u8; 32]>,
) -> Result<[u8; 32], Failure> {
    let name = plugin.name();
    let mut args: Vec<String> = INSTALL_FLAGS
        .iter()
        .map(|flag| (*flag).to_owned())
        .collect();
    args.push(format!("/LOG={}", log.display()));
    let code = run(installer, &args, INSTALLER_LIMIT, Some(protected), name)?;
    if code != 0 {
        let tail = log_tail(log);
        let detail = if tail.is_empty() {
            String::new()
        } else {
            format!(". Its log ends: {tail}")
        };
        return Err(failed(format!(
            "{name}'s installer ended with code {code}: {}{detail}",
            exit_meaning(code)
        )));
    }
    let installed = program(programs, plugin);
    let file = File::open(&installed).map_err(|error| {
        failed(format!(
            "{name}'s installer ended, but {} is not there: {error}",
            installed.display()
        ))
    })?;
    let hash = provenance::sha256_limited(file, provenance::MAX_IMAGE_BYTES)
        .ok()
        .flatten()
        .ok_or_else(|| failed(format!("{} could not be read", installed.display())))?;
    if replacing == Some(hash) {
        return Err(failed(format!(
            "{name} was not replaced: its old copy is still in use. Restart Windows, then choose Update again"
        )));
    }
    Ok(hash)
}

/// Run the installer's uninstaller silently and wait until the program is
/// gone.
pub(crate) fn uninstall(programs: &Path, plugin: OfficialPlugin) -> Result<(), Failure> {
    let name = plugin.name();
    let uninstaller = install_folder(programs, plugin).join(UNINSTALLER);
    if !uninstaller.is_file() {
        return Err(failed(format!(
            "{name}'s uninstaller is missing ({}); remove it in Windows Settings, Apps",
            uninstaller.display()
        )));
    }
    let args: Vec<String> = UNINSTALL_FLAGS
        .iter()
        .map(|flag| (*flag).to_owned())
        .collect();
    let code = run(&uninstaller, &args, INSTALLER_LIMIT, None, name)?;
    if code != 0 {
        return Err(failed(format!(
            "{name}'s uninstaller ended with code {code}: {}",
            exit_meaning(code)
        )));
    }
    let installed = program(programs, plugin);
    let deadline = Instant::now() + GONE_LIMIT;
    while installed.exists() {
        if Instant::now() >= deadline {
            return Err(failed(format!(
                "{name} is still there after its uninstaller ran (it may still be running); restart Windows, then choose Uninstall again"
            )));
        }
        std::thread::sleep(Duration::from_millis(500));
    }
    Ok(())
}
