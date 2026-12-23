//! Which program is at the other end of a local plugin connection, and where
//! it was installed from.
//!
//! NeuroWatch's own plugins, NeuroWatch Motion (`nw.motion`, program
//! `nw-motion`) and NeuroWatch Detect (`nw.detect`, program `nw-detect`), can
//! be approved without asking only when the program that answered on a local
//! connection is the official one, run by the recorder's own user, from a place
//! it is installed to. This module reads those facts and decides; it approves
//! nothing itself.
//!
//! What is read, from the very connection the plugin's signed hello then
//! travels over (`session::inspect_local`):
//!
//! - **Linux** ([`read_unix_peer`]): the peer's process and user ids from
//!   `SO_PEERCRED`; the user must be the recorder's effective user. The process
//!   is pinned by a pidfd (`SO_PEERPIDFD`, Linux 6.5 and later) where the
//!   kernel gives one, and always by its start time (`/proc/<pid>/stat`, field
//!   22) read before and after. The program is the file `/proc/<pid>/exe`
//!   opens, the exact file the process runs: its path, owner, mode and SHA-256
//!   all come from that one open file. A file deleted or replaced since the
//!   process started is reported as such (the plugin needs a restart).
//! - **Windows** ([`read_pipe_peer`]): the pipe server's process id
//!   (`GetNamedPipeServerProcessId`; the pipe holds a handle to that process,
//!   so the id cannot be reused meanwhile), the user of its token compared with
//!   the recorder's (`EqualSid`), and its program path
//!   (`QueryFullProcessImageNameW`) normalised through the opened file
//!   (`GetFinalPathNameByHandleW`), with that file's SHA-256.
//!
//! Where it was installed from ([`classify`], a pure function):
//!
//! - **Recorder-managed copy.** Linux:
//!   `<data dir>/neurowatch/plugins/<program>/<version>/<program>/bin/<program>`
//!   (`$XDG_DATA_HOME`, else `~/.local/share`), whose SHA-256 equals the one
//!   NeuroWatch recorded when it installed that version (a [`Receipt`],
//!   read from `install.json` by `official::receipt`).
//!   Windows: `%LOCALAPPDATA%\Programs\NeuroWatch Motion\bin\nw-motion.exe`
//!   or `%LOCALAPPDATA%\Programs\NeuroWatch Detect\bin\nw-detect.exe` (where
//!   NeuroWatch runs the plugin's signed installer), whose SHA-256 equals the
//!   one in the receipt NeuroWatch wrote when it installed it.
//! - **Linux package.** `/opt/nw-motion/bin/nw-motion` or
//!   `/opt/nw-detect/bin/nw-detect`: the running file is the file at that path,
//!   and it and every directory above it are owned by root and writable by
//!   neither group nor others.
//! - Anything else: approval stays manual, with the reason. That includes a
//!   copy in the Windows install folder without a receipt whose hash matches
//!   (installed with the plugin's own installer, or changed since NeuroWatch
//!   installed it): that folder is writable by the user, so where a program
//!   runs from there tells nothing about its contents. Also a copy run by hand
//!   from a download or a build folder, or the other plugin's program.
//!
//! Not checked: the libraries a program loads, its environment (for example
//! preloaded libraries) and command line, ACLs beyond the owner and mode bits,
//! and on Windows whether the file at the program's path was renamed and
//! replaced after the process started. On Linux kernels without
//! `SO_PEERPIDFD`, a listening process that ended and whose id was reused by
//! another program of the same user cannot be told apart. A program run by the
//! recorder's own user can do whatever that user can, so these checks tell an
//! installed official copy from other copies; they are not a defence against
//! that user.
use sha2::{Digest, Sha256};
use std::ffi::OsStr;
use std::io::{self, Read};
use std::path::{Component, Path, PathBuf};

#[cfg(target_os = "linux")]
mod linux;
// Each returns its platform's `Pin`; callers only call `still_same` on it and
// never name the type, so it is not re-exported.
#[cfg(target_os = "linux")]
pub(crate) use linux::read_unix_peer;
#[cfg(windows)]
mod windows;
#[cfg(all(unix, not(target_os = "linux")))]
pub(crate) use other::read_unix_peer;
#[cfg(windows)]
pub(crate) use windows::read_pipe_peer;

/// Programs larger than this are not hashed (and so match no receipt).
pub(crate) const MAX_IMAGE_BYTES: u64 = 1 << 30;

pub(crate) const NOT_OFFICIAL: &str =
    "Only NeuroWatch Motion and NeuroWatch Detect can be approved automatically";
pub(crate) const OTHER_USER: &str = "Another user on this computer runs this plugin";
pub(crate) const REPLACED: &str =
    "This plugin's program was replaced or removed while it was running: restart the plugin";
pub(crate) const UNREADABLE: &str = "The recorder could not read which program runs this plugin";
pub(crate) const NOT_INSTALLED: &str = "This copy was not installed by NeuroWatch or its package";
pub(crate) const NO_RECEIPT: &str = "NeuroWatch has no record of installing this copy";
pub(crate) const CHANGED: &str = "This copy has changed since NeuroWatch installed it";
/// Windows: a receipt is there, but the program in the install folder is not
/// the one it records: changed since, or installed over another way (such as
/// the plugin's own installer).
pub(crate) const NOT_THE_COPY_INSTALLED: &str =
    "This program is not the copy NeuroWatch installed: it was changed or installed over since";
pub(crate) const NOT_SYSTEM_OWNED: &str =
    "This plugin's installed files are not owned by the system (root)";
pub(crate) const WRITABLE: &str = "Other users can change this plugin's installed files";
pub(crate) const LINKED: &str =
    "This plugin's install folder holds a link or an unexpected kind of file";
pub(crate) const NOT_THE_INSTALLED_FILE: &str =
    "The running program is not the installed file: restart the plugin";
pub(crate) const UNSUPPORTED: &str =
    "Checking which program runs a plugin is not supported on this system";

/// NeuroWatch's own plugins.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum OfficialPlugin {
    Motion,
    Detect,
}

impl OfficialPlugin {
    pub(crate) const ALL: [Self; 2] = [Self::Motion, Self::Detect];

    pub(crate) fn from_manifest_id(id: &str) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|plugin| plugin.manifest_id() == id)
    }

    pub(crate) fn manifest_id(self) -> &'static str {
        match self {
            Self::Motion => "nw.motion",
            Self::Detect => "nw.detect",
        }
    }

    /// The program's name, without `.exe`.
    pub(crate) fn binary(self) -> &'static str {
        match self {
            Self::Motion => "nw-motion",
            Self::Detect => "nw-detect",
        }
    }

    /// The product name, which is also its Windows install folder.
    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Motion => "NeuroWatch Motion",
            Self::Detect => "NeuroWatch Detect",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FileKind {
    File,
    Directory,
    Symlink,
    Other,
}

/// What the ownership checks need to know about a file (Unix).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct FileFacts {
    pub kind: FileKind,
    pub owner: u32,
    pub mode: u32,
    pub device: u64,
    pub inode: u64,
}

impl FileFacts {
    #[cfg(unix)]
    pub(crate) fn of(metadata: &std::fs::Metadata) -> Self {
        use std::os::unix::fs::MetadataExt;
        let kind = metadata.file_type();
        Self {
            kind: if kind.is_symlink() {
                FileKind::Symlink
            } else if kind.is_dir() {
                FileKind::Directory
            } else if kind.is_file() {
                FileKind::File
            } else {
                FileKind::Other
            },
            owner: metadata.uid(),
            mode: metadata.mode(),
            device: metadata.dev(),
            inode: metadata.ino(),
        }
    }
}

/// Facts about files by path, without following a final symbolic link.
pub(crate) trait Files {
    fn facts(&self, path: &Path) -> Option<FileFacts>;
}

/// The real file system.
pub(crate) struct SystemFiles;

impl Files for SystemFiles {
    fn facts(&self, path: &Path) -> Option<FileFacts> {
        #[cfg(unix)]
        {
            std::fs::symlink_metadata(path)
                .ok()
                .map(|metadata| FileFacts::of(&metadata))
        }
        #[cfg(not(unix))]
        {
            let _ = path;
            None
        }
    }
}

/// The process at the other end of a local connection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PeerProcess {
    pub pid: u32,
    /// Runs as the recorder's own user (Linux: effective uid; Windows: token SID).
    pub same_user: bool,
    /// The program it runs, as the system names it (resolved; on Windows in
    /// the `\\?\` form). `None` when it could not be read, as for another
    /// user's process.
    pub image: Option<PathBuf>,
    /// SHA-256 of that program file (`None`: unreadable or over [`MAX_IMAGE_BYTES`]).
    pub image_sha256: Option<[u8; 32]>,
    /// The running file was deleted or replaced since the process started (Linux).
    pub deleted: bool,
    /// Owner, mode and identity of the running file (Linux).
    pub image_file: Option<FileFacts>,
}

/// Where an official plugin's running copy came from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum InstallSource {
    /// Installed by NeuroWatch itself; the program matches its receipt.
    RecorderManaged { version: String },
    /// The Linux package's files under `/opt`, owned by root.
    LinuxPackage,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Provenance {
    Official {
        plugin: OfficialPlugin,
        source: InstallSource,
    },
    /// Approval stays with an administrator; `reason` says why, in plain words.
    Manual { reason: String },
}

/// What NeuroWatch recorded when it installed a plugin version itself.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Receipt {
    pub version: String,
    pub binary_sha256: [u8; 32],
}

/// The receipts NeuroWatch keeps. `version`: the version folder the program
/// runs from (Linux); `None` where the path names none (Windows).
pub(crate) trait ReceiptLookup {
    fn receipt(&self, plugin: OfficialPlugin, version: Option<&str>) -> Option<Receipt>;
}

/// No plugin installed by NeuroWatch.
pub(crate) struct NoReceipts;

impl ReceiptLookup for NoReceipts {
    fn receipt(&self, _: OfficialPlugin, _: Option<&str>) -> Option<Receipt> {
        None
    }
}

/// Where official plugins are installed on Linux.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct LinuxPlaces {
    /// `<data dir>/neurowatch/plugins`, resolved as `resolved` does.
    pub managed_root: Option<PathBuf>,
    /// `/`; packages are under `<package_root>/opt/<program>/bin/<program>`.
    pub package_root: PathBuf,
    /// The owner the package's files must have (root).
    pub trusted_owner: u32,
}

impl LinuxPlaces {
    /// The places for a user whose data folder (`$XDG_DATA_HOME`, else
    /// `~/.local/share`) is `data_dir`.
    pub(crate) fn under(data_dir: Option<PathBuf>) -> Self {
        Self {
            managed_root: data_dir.map(managed_root),
            package_root: PathBuf::from("/"),
            trusted_owner: 0,
        }
    }
}

fn managed_root(data_dir: PathBuf) -> PathBuf {
    resolved(data_dir.join("neurowatch").join("plugins"))
}

/// Where official plugins are installed on Windows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct WindowsPlaces {
    /// `%LOCALAPPDATA%\Programs`, resolved as `resolved` does.
    pub programs: Option<String>,
}

impl WindowsPlaces {
    /// The places for a user whose local application data folder is
    /// `local_app_data`.
    pub(crate) fn under(local_app_data: Option<PathBuf>) -> Self {
        Self {
            programs: local_app_data.map(programs_folder),
        }
    }
}

fn programs_folder(local_app_data: PathBuf) -> String {
    resolved(local_app_data.join("Programs"))
        .to_string_lossy()
        .into_owned()
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum InstallPlaces {
    Linux(LinuxPlaces),
    Windows(WindowsPlaces),
    Unsupported,
}

impl InstallPlaces {
    /// The places for the user the recorder runs as.
    pub(crate) fn for_this_user() -> Self {
        #[cfg(target_os = "linux")]
        {
            Self::Linux(LinuxPlaces::under(dirs::data_dir()))
        }
        #[cfg(windows)]
        {
            Self::Windows(WindowsPlaces::under(dirs::data_local_dir()))
        }
        #[cfg(not(any(target_os = "linux", windows)))]
        {
            Self::Unsupported
        }
    }
}

/// The path in the form the system names a running program by: its deepest
/// existing part resolved (`canonicalize`: symbolic links on Linux; on Windows
/// links, junctions and 8.3 short names, in the `\\?\` form of
/// `GetFinalPathNameByHandleW`, the call that names the peer's program), with
/// the parts not created yet appended as given. So a data folder reached
/// through a link still matches a plugin installed after the places were read.
/// As given when no part of it can be resolved, or a missing part is `..`.
fn resolved(path: PathBuf) -> PathBuf {
    let mut missing: Vec<std::ffi::OsString> = Vec::new();
    let mut existing = path.as_path();
    loop {
        if let Ok(mut found) = std::fs::canonicalize(existing) {
            found.extend(missing.iter().rev());
            return found;
        }
        match (existing.parent(), existing.file_name()) {
            (Some(parent), Some(name)) => {
                missing.push(name.to_owned());
                existing = parent;
            }
            _ => return path,
        }
    }
}

/// The decision for what `session::inspect_local` read: a peer that could not
/// be read leaves approval manual, with the reason.
pub(crate) fn provenance(
    peer: &Result<PeerProcess, String>,
    manifest_id: &str,
    places: &InstallPlaces,
    receipts: &dyn ReceiptLookup,
    files: &dyn Files,
) -> Provenance {
    match peer {
        Ok(peer) => classify(peer, manifest_id, places, receipts, files),
        Err(reason) => manual(reason),
    }
}

/// Whether `peer`, which proved it is the plugin `manifest_id`, is an
/// official plugin's installed copy run by the recorder's user.
pub(crate) fn classify(
    peer: &PeerProcess,
    manifest_id: &str,
    places: &InstallPlaces,
    receipts: &dyn ReceiptLookup,
    files: &dyn Files,
) -> Provenance {
    let Some(plugin) = OfficialPlugin::from_manifest_id(manifest_id) else {
        return manual(NOT_OFFICIAL);
    };
    if !peer.same_user {
        return manual(OTHER_USER);
    }
    if peer.deleted {
        return manual(REPLACED);
    }
    let Some(image) = peer.image.as_deref() else {
        return manual(UNREADABLE);
    };
    let source = match places {
        InstallPlaces::Linux(places) => linux_source(peer, image, plugin, places, receipts, files),
        InstallPlaces::Windows(places) => windows_source(peer, image, plugin, places, receipts),
        InstallPlaces::Unsupported => Err(UNSUPPORTED.to_owned()),
    };
    match source {
        Ok(source) => Provenance::Official { plugin, source },
        Err(reason) => Provenance::Manual { reason },
    }
}

fn manual(reason: &str) -> Provenance {
    Provenance::Manual {
        reason: reason.to_owned(),
    }
}

/// The program belongs to the other official plugin.
fn wrong_plugin(plugin: OfficialPlugin) -> String {
    format!("The program behind this plugin is not {}", plugin.name())
}

fn linux_source(
    peer: &PeerProcess,
    image: &Path,
    plugin: OfficialPlugin,
    places: &LinuxPlaces,
    receipts: &dyn ReceiptLookup,
    files: &dyn Files,
) -> Result<InstallSource, String> {
    let file_name = image.file_name();
    if file_name != Some(OsStr::new(plugin.binary())) {
        let other = OfficialPlugin::ALL
            .into_iter()
            .any(|other| other != plugin && file_name == Some(OsStr::new(other.binary())));
        return Err(if other {
            wrong_plugin(plugin)
        } else {
            NOT_INSTALLED.to_owned()
        });
    }
    if let Some(version) = places
        .managed_root
        .as_deref()
        .and_then(|root| managed_version(image, root, plugin))
    {
        let receipt = receipts
            .receipt(plugin, Some(version))
            .filter(|receipt| receipt.version == version)
            .ok_or_else(|| NO_RECEIPT.to_owned())?;
        return match peer.image_sha256 {
            Some(hash) if hash == receipt.binary_sha256 => Ok(InstallSource::RecorderManaged {
                version: version.to_owned(),
            }),
            Some(_) => Err(CHANGED.to_owned()),
            None => Err(UNREADABLE.to_owned()),
        };
    }
    let package = places
        .package_root
        .join("opt")
        .join(plugin.binary())
        .join("bin")
        .join(plugin.binary());
    if image != package.as_path() {
        return Err(NOT_INSTALLED.to_owned());
    }
    package_is_sound(
        &places.package_root,
        &package,
        peer.image_file,
        places.trusted_owner,
        files,
    )?;
    Ok(InstallSource::LinuxPackage)
}

/// The version folder of `<root>/<program>/<version>/<program>/bin/<program>`.
fn managed_version<'a>(image: &'a Path, root: &Path, plugin: OfficialPlugin) -> Option<&'a str> {
    let rest = image.strip_prefix(root).ok()?;
    let parts = rest
        .components()
        .map(|part| match part {
            Component::Normal(part) => Some(part),
            _ => None,
        })
        .collect::<Option<Vec<&OsStr>>>()?;
    let [first, version, again, bin, file] = parts.as_slice() else {
        return None;
    };
    let binary = OsStr::new(plugin.binary());
    if *first != binary || *again != binary || *bin != OsStr::new("bin") || *file != binary {
        return None;
    }
    let version = version.to_str()?;
    valid_version(version).then_some(version)
}

/// A version folder name: `0.2.3`, `1.0.0-rc.1`, `0.3.0+build.5`.
pub(crate) fn valid_version(version: &str) -> bool {
    !version.is_empty()
        && version.len() <= 64
        && version.starts_with(|c: char| c.is_ascii_alphanumeric())
        && version
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '+' | '_'))
}

/// The package's file and every directory from `root` down to it: plain (no
/// links), owned by `owner`, writable by neither group nor others; and the
/// file is the very one running.
fn package_is_sound(
    root: &Path,
    file: &Path,
    running: Option<FileFacts>,
    owner: u32,
    files: &dyn Files,
) -> Result<(), String> {
    let mut installed = None;
    for path in file.ancestors().take_while(|path| path.starts_with(root)) {
        let expected = if path == file {
            FileKind::File
        } else {
            FileKind::Directory
        };
        let facts = files.facts(path).ok_or_else(|| UNREADABLE.to_owned())?;
        if facts.kind != expected {
            return Err(LINKED.to_owned());
        }
        if facts.owner != owner {
            return Err(NOT_SYSTEM_OWNED.to_owned());
        }
        if facts.mode & 0o022 != 0 {
            return Err(WRITABLE.to_owned());
        }
        if path == file {
            installed = Some(facts);
        }
    }
    let (Some(installed), Some(running)) = (installed, running) else {
        return Err(UNREADABLE.to_owned());
    };
    if (installed.device, installed.inode) != (running.device, running.inode) {
        return Err(NOT_THE_INSTALLED_FILE.to_owned());
    }
    Ok(())
}

fn windows_source(
    peer: &PeerProcess,
    image: &Path,
    plugin: OfficialPlugin,
    places: &WindowsPlaces,
    receipts: &dyn ReceiptLookup,
) -> Result<InstallSource, String> {
    let image = windows_path_key(&image.to_string_lossy());
    let file_name = image.rsplit('\\').next().unwrap_or("");
    let exe = |plugin: OfficialPlugin| format!("{}.exe", plugin.binary());
    if file_name != exe(plugin) {
        let other = OfficialPlugin::ALL
            .into_iter()
            .any(|other| other != plugin && file_name == exe(other));
        return Err(if other {
            wrong_plugin(plugin)
        } else {
            NOT_INSTALLED.to_owned()
        });
    }
    let Some(programs) = places.programs.as_deref() else {
        return Err(NOT_INSTALLED.to_owned());
    };
    let installed = windows_path_key(&format!(
        "{programs}\\{}\\bin\\{}",
        plugin.name(),
        exe(plugin)
    ));
    if image != installed {
        return Err(NOT_INSTALLED.to_owned());
    }
    // This folder is the user's own (writable by them), so where the program
    // runs from says nothing about its contents. NeuroWatch installs into it
    // too, and only its receipt's hash, matching the running program, shows
    // the copy is the signed release NeuroWatch installed. A copy put there
    // any other way (the plugin's own installer run by hand, files copied
    // in) waits for an administrator's approval.
    let receipt = receipts
        .receipt(plugin, None)
        .ok_or_else(|| NO_RECEIPT.to_owned())?;
    match peer.image_sha256 {
        Some(hash) if hash == receipt.binary_sha256 => Ok(InstallSource::RecorderManaged {
            version: receipt.version,
        }),
        Some(_) => Err(NOT_THE_COPY_INSTALLED.to_owned()),
        None => Err(UNREADABLE.to_owned()),
    }
}

/// A Windows path for comparison: without the `\\?\` prefix, with
/// backslashes, without a trailing one, lower case (Windows paths ignore case).
pub(crate) fn windows_path_key(path: &str) -> String {
    let path = path.replace('/', "\\");
    let path = if let Some(rest) = path.strip_prefix(r"\\?\UNC\") {
        format!(r"\\{rest}")
    } else if let Some(rest) = path.strip_prefix(r"\\?\") {
        rest.to_owned()
    } else {
        path
    };
    path.trim_end_matches('\\').to_lowercase()
}

/// SHA-256 of everything `reader` gives; `None` past `limit` bytes.
pub(crate) fn sha256_limited(mut reader: impl Read, limit: u64) -> io::Result<Option<[u8; 32]>> {
    let mut hasher = Sha256::new();
    let mut buffer = vec![0u8; 64 * 1024];
    let mut total: u64 = 0;
    loop {
        let read = match reader.read(&mut buffer) {
            Ok(0) => break,
            Ok(read) => read,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error),
        };
        total = total.saturating_add(read as u64);
        if total > limit {
            return Ok(None);
        }
        hasher.update(buffer.get(..read).unwrap_or_default());
    }
    Ok(Some(hasher.finalize().into()))
}

/// Unix systems other than Linux: not supported (NeuroWatch builds for Linux
/// and Windows).
#[cfg(all(unix, not(target_os = "linux")))]
mod other {
    pub(crate) struct Pin;

    impl Pin {
        pub(crate) fn still_same(&self) -> Result<(), String> {
            Ok(())
        }
    }

    pub(crate) fn read_unix_peer(
        _: &std::os::unix::net::UnixStream,
    ) -> Result<(super::PeerProcess, Pin), String> {
        Err(super::UNSUPPORTED.to_owned())
    }
}

#[cfg(test)]
mod tests;
