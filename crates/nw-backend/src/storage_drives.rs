//! Drives a recording location can be chosen from, for remote configuration.
//!
//! The web portal never names a path: it picks one of the mounted drives this
//! scan reports, and recordings go to `<drive>/nw-storage`. On the drive that
//! holds the user's home folder, when its top cannot be written (`/` on Linux),
//! they go to `~/Videos/neurowatch` instead (2026-11-15: choosing the system
//! drive failed with "cannot create /nw-storage: permission denied"). Each
//! listed drive says where it would record (`folder`) and whether NeuroWatch
//! can write there (`writable`). Listed are disk partitions, ZFS datasets and
//! network shares (NFS, SMB), each with its `kind`; never pseudo, loop, boot,
//! FUSE or read-only filesystems.
//!
//! [`prepare_folder`] instead takes a folder that already exists, for the
//! command line of a headless recorder (`storage.use_folder`); it must be on a
//! filesystem of the same kinds.

use std::path::{Path, PathBuf};
#[cfg(not(windows))]
use std::time::Duration;

use serde::Serialize;

/// Drives at least this large are offered by default; smaller ones only when
/// the operator asks to see every drive.
pub const RECOMMENDED_MIN_BYTES: u64 = 128_000_000_000;
/// Folder created at the top of the chosen drive for recordings.
pub const STORAGE_FOLDER: &str = "nw-storage";

#[cfg(any(not(windows), test))]
const DISK_FILESYSTEMS: &[&str] = &[
    "ext2", "ext3", "ext4", "xfs", "btrfs", "f2fs", "jfs", "vfat", "exfat", "ntfs", "ntfs3",
    "fuseblk",
];
/// Network shares. FUSE filesystems (sshfs, rclone, desktop helpers) are left
/// out: many cannot take a growing video file or hang without a timeout.
const NETWORK_FILESYSTEMS: &[&str] = &["nfs", "nfs4", "cifs", "smb3"];
/// ZFS datasets and network shares mounted in these operating-system folders
/// are not listed (a ZFS root file system mounts a dataset at many of them).
#[cfg(any(not(windows), test))]
const SYSTEM_FOLDERS: &[&str] = &["/etc", "/opt", "/root", "/tmp", "/usr", "/var"];
#[cfg(any(not(windows), test))]
const SYSTEM_MOUNTS: &[&str] = &[
    "/boot",
    "/efi",
    "/snap",
    "/var/snap",
    "/proc",
    "/sys",
    "/dev",
];

/// What a drive is, for the picker's label.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum DriveKind {
    /// A disk partition (Windows: a fixed or removable volume).
    Disk,
    /// A ZFS dataset.
    Zfs,
    /// An NFS or SMB share.
    Network,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Drive {
    pub mount_point: String,
    pub device: String,
    pub filesystem: String,
    pub kind: DriveKind,
    pub total_bytes: u64,
    pub available_bytes: u64,
    /// At least [`RECOMMENDED_MIN_BYTES`].
    pub recommended: bool,
    /// The current recording location is on this drive.
    pub selected: bool,
    /// Where recordings go if this drive is chosen.
    pub folder: String,
    /// NeuroWatch can create and write that folder.
    pub writable: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Mount {
    pub device: String,
    pub mount_point: String,
    pub filesystem: String,
    pub read_only: bool,
}

/// `/proc/mounts` escapes spaces, tabs, newlines and backslashes as octal.
#[cfg(any(not(windows), test))]
fn unescape(field: &str) -> String {
    let mut out = String::with_capacity(field.len());
    let mut rest = field;
    while let Some(index) = rest.find('\\') {
        out.push_str(&rest[..index]);
        let code = rest.get(index + 1..index + 4);
        match code.and_then(|digits| u8::from_str_radix(digits, 8).ok()) {
            Some(byte) => {
                out.push(byte as char);
                rest = &rest[index + 4..];
            }
            None => {
                out.push('\\');
                rest = &rest[index + 1..];
            }
        }
    }
    out.push_str(rest);
    out
}

#[cfg(any(not(windows), test))]
pub(crate) fn parse_mounts(text: &str) -> Vec<Mount> {
    text.lines()
        .filter_map(|line| {
            let mut fields = line.split_whitespace();
            let device = unescape(fields.next()?);
            let mount_point = unescape(fields.next()?);
            let filesystem = fields.next()?.to_owned();
            let read_only = fields.next()?.split(',').any(|option| option == "ro");
            Some(Mount {
                device,
                mount_point,
                filesystem,
                read_only,
            })
        })
        .collect()
}

#[cfg(any(not(windows), test))]
fn is_system_mount(mount_point: &str) -> bool {
    SYSTEM_MOUNTS
        .iter()
        .any(|prefix| mount_point == *prefix || mount_point.starts_with(&format!("{prefix}/")))
}

/// `zfs` is a ZFS dataset, [`NETWORK_FILESYSTEMS`] a share, anything else a disk.
fn kind_of(filesystem: &str) -> DriveKind {
    if NETWORK_FILESYSTEMS.contains(&filesystem) {
        DriveKind::Network
    } else if filesystem == "zfs" {
        DriveKind::Zfs
    } else {
        DriveKind::Disk
    }
}

/// Whether recordings may go on `mount`: a writable disk partition, ZFS
/// dataset or network share outside the boot and pseudo file systems.
#[cfg(any(not(windows), test))]
fn recordable(mount: &Mount) -> bool {
    if mount.read_only || is_system_mount(&mount.mount_point) {
        return false;
    }
    let filesystem = mount.filesystem.as_str();
    if DISK_FILESYSTEMS.contains(&filesystem) {
        return mount.device.starts_with("/dev/") && !mount.device.starts_with("/dev/loop");
    }
    filesystem == "zfs" || NETWORK_FILESYSTEMS.contains(&filesystem)
}

/// Whether the list offers `mount`: [`recordable`], and for ZFS datasets and
/// shares also not in an operating-system or hidden folder.
#[cfg(any(not(windows), test))]
fn listed(mount: &Mount) -> bool {
    if !recordable(mount) {
        return false;
    }
    if kind_of(&mount.filesystem) == DriveKind::Disk {
        return true;
    }
    let path = Path::new(&mount.mount_point);
    let hidden = path.components().any(|part| {
        matches!(part, std::path::Component::Normal(name)
            if name.to_string_lossy().starts_with('.'))
    });
    !hidden && !SYSTEM_FOLDERS.iter().any(|folder| path.starts_with(folder))
}

/// Writable disk partitions, ZFS datasets and network shares, one per device
/// (a device mounted twice, e.g. by a bind mount, is listed at its shortest
/// mount point).
#[cfg(any(not(windows), test))]
pub(crate) fn disk_mounts(mounts: Vec<Mount>) -> Vec<Mount> {
    let mut kept: Vec<Mount> = Vec::new();
    for mount in mounts {
        if !listed(&mount) {
            continue;
        }
        match kept.iter_mut().find(|seen| seen.device == mount.device) {
            Some(seen) if mount.mount_point.len() < seen.mount_point.len() => *seen = mount,
            Some(_) => {}
            None => kept.push(mount),
        }
    }
    kept.sort_by(|a, b| a.mount_point.cmp(&b.mount_point));
    kept
}

/// `(total, available)` bytes of the filesystem at `path`.
#[cfg(unix)]
// The statvfs field types are 32-bit on some platforms and 64-bit on others.
#[allow(clippy::useless_conversion)]
pub(crate) fn space(path: &str) -> Option<(u64, u64)> {
    let path = std::ffi::CString::new(path).ok()?;
    let mut stat = std::mem::MaybeUninit::<libc::statvfs>::uninit();
    // SAFETY: `path` is a valid NUL-terminated string and `stat` is a valid
    // out-pointer that statvfs fully initializes when it returns 0.
    let stat = unsafe {
        if libc::statvfs(path.as_ptr(), stat.as_mut_ptr()) != 0 {
            return None;
        }
        stat.assume_init()
    };
    let fragment = u64::from(stat.f_frsize);
    Some((
        u64::from(stat.f_blocks).saturating_mul(fragment),
        u64::from(stat.f_bavail).saturating_mul(fragment),
    ))
}

/// `(total, available)` bytes of the volume holding `path`.
#[cfg(windows)]
pub(crate) fn space(path: &str) -> Option<(u64, u64)> {
    use windows_sys::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;

    let _error_mode = VolumeErrorMode::new()?;
    let wide: Vec<u16> = path.encode_utf16().chain(std::iter::once(0)).collect();
    let mut available = 0_u64;
    let mut total = 0_u64;
    // SAFETY: `wide` is NUL-terminated and the out-pointers are valid u64s;
    // the free-bytes total is optional and may be null.
    let ok = unsafe {
        GetDiskFreeSpaceExW(
            wide.as_ptr(),
            &mut available,
            &mut total,
            std::ptr::null_mut(),
        )
    };
    (ok != 0).then_some((total, available))
}

#[cfg(not(any(unix, windows)))]
pub(crate) fn space(_path: &str) -> Option<(u64, u64)> {
    None
}

/// Free space of a listed mount. A network share that stopped answering
/// blocks `statvfs` until it answers again (a hard NFS mount: for ever), so
/// shares are asked on a helper thread for at most
/// [`crate::storage_guard::CHECK_TIMEOUT`]; while that thread still waits,
/// the share is left out without asking again.
fn mount_space(mount: &Mount) -> Option<(u64, u64)> {
    #[cfg(not(windows))]
    if kind_of(&mount.filesystem) == DriveKind::Network {
        static WAITING: std::sync::Mutex<std::collections::BTreeSet<String>> =
            std::sync::Mutex::new(std::collections::BTreeSet::new());
        return bounded_space(
            &mount.mount_point,
            &WAITING,
            crate::storage_guard::CHECK_TIMEOUT,
            space,
        );
    }
    space(&mount.mount_point)
}

/// `query(path)` on a helper thread, given at most `timeout`. `None` when it
/// does not answer in time, or an earlier query of `path` still waits.
#[cfg(not(windows))]
fn bounded_space(
    path: &str,
    waiting: &'static std::sync::Mutex<std::collections::BTreeSet<String>>,
    timeout: Duration,
    query: impl FnOnce(&str) -> Option<(u64, u64)> + Send + 'static,
) -> Option<(u64, u64)> {
    let lock = || {
        waiting
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    };
    if !lock().insert(path.to_owned()) {
        return None;
    }
    let (done, answer) = std::sync::mpsc::channel();
    let owned = path.to_owned();
    let spawned = std::thread::Builder::new()
        .name("drive-space".into())
        .spawn(move || {
            let answer = query(&owned);
            // Done before answering, so the next query is not refused.
            waiting
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .remove(&owned);
            let _ = done.send(answer);
        });
    if spawned.is_err() {
        lock().remove(path);
        return None;
    }
    answer.recv_timeout(timeout).ok().flatten()
}

#[cfg(not(windows))]
fn mounted_disks() -> Result<Vec<Mount>, String> {
    std::fs::read_to_string("/proc/mounts")
        .map(|text| disk_mounts(parse_mounts(&text)))
        .map_err(|_| "listing drives is only supported on Linux".to_owned())
}

/// Win32 drive-type values are part of the API ABI; kept here so filtering is
/// also testable on Linux without linking Windows APIs.
#[cfg(any(windows, test))]
fn windows_disks(volumes: Vec<(u32, Mount)>) -> Vec<Mount> {
    const DRIVE_REMOVABLE: u32 = 2;
    const DRIVE_FIXED: u32 = 3;
    let mut mounts: Vec<_> = volumes
        .into_iter()
        .filter(|(kind, mount)| matches!(*kind, DRIVE_FIXED | DRIVE_REMOVABLE) && !mount.read_only)
        .map(|(_, mount)| mount)
        .collect();
    mounts.sort_by(|a, b| a.mount_point.cmp(&b.mount_point));
    mounts
}

/// Empty removable media must fail without opening a Windows dialog in the
/// background service. The error mode belongs to this thread, not the process.
#[cfg(windows)]
struct VolumeErrorMode(u32);

#[cfg(windows)]
impl VolumeErrorMode {
    fn new() -> Option<Self> {
        use windows_sys::Win32::System::Diagnostics::Debug::{
            GetThreadErrorMode, SetThreadErrorMode, SEM_FAILCRITICALERRORS, SEM_NOOPENFILEERRORBOX,
        };

        let mut previous = 0;
        // SAFETY: these calls affect only the current thread; previous is a
        // writable output. Preserve existing flags and restore them on Drop.
        let ok = unsafe {
            SetThreadErrorMode(
                GetThreadErrorMode() | SEM_FAILCRITICALERRORS | SEM_NOOPENFILEERRORBOX,
                &mut previous,
            )
        };
        (ok != 0).then(|| Self(previous))
    }
}

#[cfg(windows)]
impl Drop for VolumeErrorMode {
    fn drop(&mut self) {
        // SAFETY: restoring the saved error mode on the same thread. The
        // optional previous-mode output is unused.
        unsafe {
            windows_sys::Win32::System::Diagnostics::Debug::SetThreadErrorMode(
                self.0,
                std::ptr::null_mut(),
            );
        }
    }
}

#[cfg(windows)]
fn mounted_disks() -> Result<Vec<Mount>, String> {
    use windows_sys::Win32::Storage::FileSystem::{
        GetDriveTypeW, GetLogicalDriveStringsW, GetVolumeInformationW,
    };

    let _error_mode = VolumeErrorMode::new()
        .ok_or_else(|| "cannot safely check removable drives without Windows dialogs".to_owned())?;
    // FILE_READ_ONLY_VOLUME from GetVolumeInformationW's filesystem flags.
    const FILE_READ_ONLY_VOLUME: u32 = 0x0008_0000;
    // SAFETY: a null buffer with length zero queries the required buffer size.
    let required = unsafe { GetLogicalDriveStringsW(0, std::ptr::null_mut()) };
    if required == 0 {
        return Err(format!(
            "cannot list drives: {}",
            std::io::Error::last_os_error()
        ));
    }
    let mut buffer = vec![0_u16; required as usize + 1];
    // SAFETY: buffer is writable for the advertised number of UTF-16 units.
    let written = unsafe { GetLogicalDriveStringsW(buffer.len() as u32, buffer.as_mut_ptr()) };
    if written == 0 || written as usize >= buffer.len() {
        return Err("cannot list drives: the drive list changed; try again".to_owned());
    }
    let mut volumes = Vec::new();
    for root in buffer[..written as usize].split(|unit| *unit == 0) {
        if root.is_empty() {
            continue;
        }
        let wide: Vec<u16> = root.iter().copied().chain(std::iter::once(0)).collect();
        // SAFETY: wide holds a NUL-terminated drive root.
        let kind = unsafe { GetDriveTypeW(wide.as_ptr()) };
        if !matches!(kind, 2 | 3) {
            continue; // Never probe CD-ROMs, network shares or RAM disks.
        }
        let mut filesystem = [0_u16; 261];
        let mut flags = 0_u32;
        // SAFETY: input is NUL-terminated; output buffers and their sizes are
        // valid. Unneeded volume label, serial and component length are null.
        let ok = unsafe {
            GetVolumeInformationW(
                wide.as_ptr(),
                std::ptr::null_mut(),
                0,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                &mut flags,
                filesystem.as_mut_ptr(),
                filesystem.len() as u32,
            )
        };
        if ok == 0 {
            continue; // Includes removable drives with no media inserted.
        }
        let end = filesystem
            .iter()
            .position(|unit| *unit == 0)
            .unwrap_or(filesystem.len());
        let mount_point = String::from_utf16_lossy(root);
        volumes.push((
            kind,
            Mount {
                device: mount_point.trim_end_matches('\\').to_owned(),
                mount_point,
                filesystem: String::from_utf16_lossy(&filesystem[..end]),
                read_only: flags & FILE_READ_ONLY_VOLUME != 0,
            },
        ));
    }
    Ok(windows_disks(volumes))
}

/// Compare Windows paths without the host's std::path semantics. Require a
/// component boundary so C:\\recordings never matches C:\\recordings-old.
#[cfg(any(windows, test))]
fn windows_path_under(path: &str, mount: &str) -> bool {
    let path = path.replace('\\', "/").to_lowercase();
    let mount = mount.replace('\\', "/").to_lowercase();
    let mount = mount.trim_end_matches('/');
    (path == mount && !mount.ends_with(':')) || path.starts_with(&format!("{mount}/"))
}

#[cfg(any(windows, test))]
fn windows_drive_of<'a>(drives: &'a [Drive], path: &str) -> Option<&'a Drive> {
    drives
        .iter()
        .filter(|drive| windows_path_under(path, &drive.mount_point))
        .max_by_key(|drive| drive.mount_point.len())
}

/// The drive that holds `path`: the longest mount point it lies under.
fn drive_of<'a>(drives: &'a [Drive], path: &Path) -> Option<&'a Drive> {
    #[cfg(windows)]
    {
        windows_drive_of(drives, &path.to_string_lossy())
    }
    #[cfg(not(windows))]
    {
        drives
            .iter()
            .filter(|drive| path.starts_with(&drive.mount_point))
            .max_by_key(|drive| drive.mount_point.len())
    }
}

#[cfg(test)]
pub(crate) fn drives_from(
    mounts: Vec<Mount>,
    space: impl Fn(&str) -> Option<(u64, u64)>,
    current_storage: &Path,
) -> Vec<Drive> {
    drives_on(
        disk_mounts(mounts),
        |mount| space(&mount.mount_point),
        current_storage,
    )
}

fn drives_on(
    mounts: Vec<Mount>,
    space: impl Fn(&Mount) -> Option<(u64, u64)>,
    current_storage: &Path,
) -> Vec<Drive> {
    let mut drives: Vec<Drive> = mounts
        .into_iter()
        .filter_map(|mount| {
            let (total_bytes, available_bytes) = space(&mount)?;
            Some(Drive {
                kind: kind_of(&mount.filesystem),
                recommended: total_bytes >= RECOMMENDED_MIN_BYTES,
                folder: Path::new(&mount.mount_point)
                    .join(STORAGE_FOLDER)
                    .to_string_lossy()
                    .into_owned(),
                writable: true,
                mount_point: mount.mount_point,
                device: mount.device,
                filesystem: mount.filesystem,
                total_bytes,
                available_bytes,
                selected: false,
            })
        })
        .collect();
    if let Some(current) = drive_of(&drives, current_storage).map(|d| d.mount_point.clone()) {
        for drive in &mut drives {
            drive.selected = drive.mount_point == current;
        }
    }
    drives
}

/// Where recordings go on `drive`, and whether NeuroWatch can write there:
/// `<drive>/nw-storage` when it exists writable or the drive's top can be
/// written; else, on the drive holding `home`, `home/Videos/neurowatch` (the
/// default location). A drive whose top only an administrator can write has
/// no usable folder otherwise.
pub(crate) fn folder_on(
    drives: &[Drive],
    drive: &Drive,
    home: Option<&Path>,
    can_write: &dyn Fn(&Path) -> bool,
) -> (PathBuf, bool) {
    let top = Path::new(&drive.mount_point).join(STORAGE_FOLDER);
    if if top.is_dir() {
        can_write(&top)
    } else {
        can_write(Path::new(&drive.mount_point))
    } {
        return (top, true);
    }
    if let Some(home) = home {
        if drive_of(drives, home).is_some_and(|d| d.mount_point == drive.mount_point) {
            let folder = home.join("Videos").join("neurowatch");
            let nearest = folder.ancestors().find(|p| p.exists()).unwrap_or(home);
            return (folder.clone(), can_write(nearest));
        }
    }
    (top, false)
}

/// Fill each drive's `folder` and `writable` (see [`folder_on`]).
fn with_folders(mut drives: Vec<Drive>) -> Vec<Drive> {
    let home = dirs::home_dir();
    let snapshot = drives.clone();
    for drive in &mut drives {
        let (folder, writable) = folder_on(&snapshot, drive, home.as_deref(), &writable_by_us);
        drive.folder = folder.to_string_lossy().into_owned();
        drive.writable = writable;
    }
    drives
}

/// Whether this process may create entries in `path`.
#[cfg(not(windows))]
fn writable_by_us(path: &Path) -> bool {
    use std::os::unix::ffi::OsStrExt;
    let Ok(path) = std::ffi::CString::new(path.as_os_str().as_bytes()) else {
        return false;
    };
    // SAFETY: `path` is a valid NUL-terminated string; access() only reads it.
    unsafe { libc::access(path.as_ptr(), libc::W_OK | libc::X_OK) == 0 }
}

/// Windows lets ordinary users create folders at a fixed drive's top; the
/// write test in [`prepare_on`] reports the rare drive that refuses.
#[cfg(windows)]
fn writable_by_us(_path: &Path) -> bool {
    true
}

/// Mounted drives a recording location can be put on. Unless `all`, only
/// drives of at least [`RECOMMENDED_MIN_BYTES`] (and the current one).
pub fn list(all: bool, current_storage: &Path) -> Result<Vec<Drive>, String> {
    let drives = with_folders(drives_on(mounted_disks()?, mount_space, current_storage));
    Ok(drives
        .into_iter()
        .filter(|drive| all || drive.recommended || drive.selected)
        .collect())
}

/// Create `<mount_point>/nw-storage` on a drive the scan reports and check it
/// can be written. Any other path is refused.
pub fn prepare(mount_point: &str) -> Result<PathBuf, String> {
    let drives = with_folders(drives_on(mounted_disks()?, mount_space, Path::new("")));
    prepare_on(&drives, mount_point)
}

pub(crate) fn prepare_on(drives: &[Drive], mount_point: &str) -> Result<PathBuf, String> {
    let Some(drive) = drives.iter().find(|drive| drive.mount_point == mount_point) else {
        return Err("that drive is not available on this recorder".to_owned());
    };
    let folder = PathBuf::from(&drive.folder);
    let denied = |error: std::io::Error| {
        if error.kind() == std::io::ErrorKind::PermissionDenied {
            format!(
                "cannot create {}: permission denied (give the user running NeuroWatch write access to this drive)",
                folder.display()
            )
        } else {
            format!("cannot use {}: {error}", folder.display())
        }
    };
    std::fs::create_dir_all(&folder).map_err(denied)?;
    write_test(&folder).map_err(denied)?;
    Ok(folder)
}

/// The start of the test file's name when a drive or folder is chosen.
const WRITE_TEST_PREFIX: &str = ".nw-write-test";

/// Write and remove a small file in `folder`.
fn write_test(folder: &Path) -> std::io::Result<()> {
    write_probe(folder, WRITE_TEST_PREFIX)
}

/// How many names a write probe tries. A random name that is taken means
/// something put an entry there on purpose; the probe then gives up rather
/// than touch any of them.
const PROBE_ATTEMPTS: usize = 8;

/// Write a small new file, `<prefix>-<random>`, in `folder` and remove it.
///
/// The file is created exclusively and never through a link: an entry already
/// at the name (a file, a folder or a link, even a dangling one) is neither
/// opened, truncated nor removed, and another name is tried. Only the file
/// this probe created is removed, even if something else is put at its name
/// meanwhile. When it cannot be removed it is left, and the probe still
/// passes: the folder could be written.
pub(crate) fn write_probe(folder: &Path, prefix: &str) -> std::io::Result<()> {
    write_probe_named(folder, || {
        format!("{prefix}-{}", uuid::Uuid::new_v4().simple())
    })
}

/// [`write_probe`] with the names to try.
fn write_probe_named(folder: &Path, mut name: impl FnMut() -> String) -> std::io::Result<()> {
    use std::io::Write as _;
    for _ in 0..PROBE_ATTEMPTS {
        let path = folder.join(name());
        let mut file = match create_probe(&path) {
            Ok(file) => file,
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error),
        };
        let written = file.write_all(b"ok\n");
        remove_probe(&path, file);
        return written;
    }
    Err(std::io::Error::new(
        std::io::ErrorKind::AlreadyExists,
        "every test file name tried was already taken",
    ))
}

/// A new file at `path`, opened for writing only, as a plain file creation
/// would be. `create_new` is `O_CREAT | O_EXCL` on Unix, which fails on any
/// existing entry and never follows a link (`O_NOFOLLOW` says so again), and
/// `CREATE_NEW` on Windows, which fails on any existing entry, links and
/// other reparse points included.
fn create_probe(path: &Path) -> std::io::Result<std::fs::File> {
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW);
    }
    options.open(path)
}

/// Remove `path` only if it is still the file `file` created. The file stays
/// open while its name is checked, so no other file can have its device and
/// inode numbers by then.
#[cfg(unix)]
fn remove_probe(path: &Path, file: std::fs::File) {
    use std::os::unix::fs::MetadataExt;
    let at_path = match std::fs::symlink_metadata(path) {
        Ok(found) => found,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return,
        Err(error) => {
            tracing::warn!(path = %path.display(), %error, "write test file left in place: cannot check it");
            return;
        }
    };
    let ours = file
        .metadata()
        .is_ok_and(|ours| ours.dev() == at_path.dev() && ours.ino() == at_path.ino());
    if !ours {
        tracing::warn!(path = %path.display(), "write test file was replaced; the new entry is left in place");
        return;
    }
    if let Err(error) = std::fs::remove_file(path) {
        tracing::warn!(path = %path.display(), %error, "cannot remove a write test file");
    }
    drop(file);
}

/// Delete the file `file` created, through its own handle: `ReOpenFile` asks
/// for delete access to that same open file (not to whatever has its name
/// now), and the reopened handle marks it for deletion, done when both
/// handles are closed. Where the file may not be deleted it is left in place.
#[cfg(windows)]
fn remove_probe(path: &Path, file: std::fs::File) {
    use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
    use windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;
    use windows_sys::Win32::Storage::FileSystem::{
        FileDispositionInfo, ReOpenFile, SetFileInformationByHandle, DELETE, FILE_DISPOSITION_INFO,
        FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE,
    };
    // The probe's handle has write access, so the new one must share writing.
    let share = FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE;
    // SAFETY: `file` is an open handle for the whole call; ReOpenFile only
    // opens the file it refers to again.
    let raw = unsafe { ReOpenFile(file.as_raw_handle(), DELETE, share, 0) };
    if raw.is_null() || raw == INVALID_HANDLE_VALUE {
        let error = std::io::Error::last_os_error();
        tracing::warn!(path = %path.display(), %error, "cannot remove a write test file");
        return;
    }
    // SAFETY: `raw` is a new, valid handle that nothing else owns.
    let deleting = unsafe { OwnedHandle::from_raw_handle(raw) };
    let info = FILE_DISPOSITION_INFO { DeleteFile: true };
    let size = u32::try_from(std::mem::size_of::<FILE_DISPOSITION_INFO>()).unwrap_or(u32::MAX);
    // SAFETY: `deleting` is open with delete access, and `info` outlives the
    // call and is `size` bytes long.
    let marked = unsafe {
        SetFileInformationByHandle(
            deleting.as_raw_handle(),
            FileDispositionInfo,
            std::ptr::from_ref(&info).cast(),
            size,
        )
    };
    if marked == 0 {
        let error = std::io::Error::last_os_error();
        tracing::warn!(path = %path.display(), %error, "cannot remove a write test file");
    }
    drop(deleting);
    drop(file);
}

/// Record straight into `path`, a folder that already exists on a disk
/// partition, ZFS dataset or network share, once NeuroWatch has written a
/// test file there. Returns the folder with links resolved. Refused under an
/// `/etc/fstab` mount point that is not mounted (that folder is on the wrong
/// disk).
#[cfg(not(windows))]
pub fn prepare_folder(path: &str) -> Result<PathBuf, String> {
    let text = std::fs::read_to_string("/proc/mounts")
        .map_err(|_| "choosing a folder by path is only supported on Linux".to_owned())?;
    let folder = check_folder(
        Path::new(path),
        &parse_mounts(&text),
        crate::storage_guard::unmounted_mount_point,
    )?;
    write_test(&folder).map_err(|error| {
        if error.kind() == std::io::ErrorKind::PermissionDenied {
            format!(
                "cannot write to {}: permission denied (give the user running NeuroWatch write access to it)",
                folder.display()
            )
        } else {
            format!("cannot write to {}: {error}", folder.display())
        }
    })?;
    Ok(folder)
}

#[cfg(windows)]
pub fn prepare_folder(_path: &str) -> Result<PathBuf, String> {
    Err("choosing a folder by path is only supported on Linux; choose it in Settings".to_owned())
}

/// The checks of [`prepare_folder`] before its write test, given the mount
/// table and how to find an unmounted `/etc/fstab` mount point.
#[cfg(not(windows))]
pub(crate) fn check_folder(
    path: &Path,
    mounts: &[Mount],
    unmounted: impl Fn(&Path) -> Option<PathBuf>,
) -> Result<PathBuf, String> {
    if path.as_os_str().is_empty() {
        return Err("give the folder to record to".to_owned());
    }
    if !path.is_absolute() {
        return Err(format!(
            "{} is not a full path; give one that starts with /",
            path.display()
        ));
    }
    let folder = std::fs::canonicalize(path).map_err(|error| match error.kind() {
        std::io::ErrorKind::NotFound => format!("{} does not exist", path.display()),
        _ => format!("cannot open {}: {error}", path.display()),
    })?;
    if !folder.is_dir() {
        return Err(format!("{} is not a folder", folder.display()));
    }
    // The last of equally long mount points is the one on top.
    let holding = mounts
        .iter()
        .enumerate()
        .filter(|(_, mount)| folder.starts_with(&mount.mount_point))
        .max_by_key(|(index, mount)| (mount.mount_point.len(), *index))
        .map(|(_, mount)| mount);
    let Some(mount) = holding.filter(|mount| recordable(mount)) else {
        let on = holding.map_or_else(String::new, |mount| {
            format!(" ({} at {})", mount.filesystem, mount.mount_point)
        });
        return Err(format!(
            "{} is not on a drive NeuroWatch records to{on}; choose a folder on a local disk, a ZFS dataset or a network share (NFS or SMB)",
            folder.display()
        ));
    };
    if let Some(mount_point) = unmounted(&folder) {
        return Err(format!(
            "{} is not mounted: connect its drive or network share",
            mount_point.display()
        ));
    }
    if mount_space(mount).is_none() {
        return Err(format!(
            "cannot read the free space of {}",
            mount.mount_point
        ));
    }
    Ok(folder)
}

#[cfg(test)]
mod tests {
    use super::*;

    const MOUNTS: &str = "\
sysfs /sys sysfs rw,nosuid 0 0
proc /proc proc rw 0 0
/dev/nvme0n1p2 / ext4 rw,relatime 0 0
/dev/nvme0n1p1 /boot/efi vfat rw 0 0
/dev/loop3 /snap/core/1 squashfs ro 0 0
tmpfs /run tmpfs rw 0 0
/dev/sdb1 /media/nw/Big\\040Disk ext4 rw 0 0
/dev/sdc1 /mnt/usb exfat rw 0 0
/dev/sdd1 /mnt/cdrom iso9660 ro 0 0
/dev/sdb1 /media/nw/Big\\040Disk/bind ext4 rw 0 0
server:/share /mnt/nas nfs4 rw 0 0
/dev/sde1 /mnt/readonly ext4 ro 0 0
tank/media /mnt/tank/media zfs rw,xattr,noacl 0 0
//nas/cctv /mnt/smb cifs rw,vers=3.1.1 0 0
tank/backup /mnt/tank/backup zfs ro 0 0
";

    fn space(mount: &str) -> Option<(u64, u64)> {
        match mount {
            "/" => Some((500_000_000_000, 200_000_000_000)),
            "/media/nw/Big Disk" => Some((2_000_000_000_000, 1_500_000_000_000)),
            "/mnt/usb" => Some((64_000_000_000, 60_000_000_000)),
            "/mnt/nas" | "/mnt/smb" => Some((4_000_000_000_000, 3_000_000_000_000)),
            "/mnt/tank/media" => Some((8_000_000_000_000, 6_000_000_000_000)),
            "/mnt/tank/backup" => Some((8_000_000_000_000, 6_000_000_000_000)),
            _ => None,
        }
    }

    #[test]
    fn only_writable_disk_partitions_are_listed_once_each() {
        let drives = drives_from(parse_mounts(MOUNTS), space, Path::new("/home/nw/Videos"));
        let disks: Vec<_> = drives
            .iter()
            .filter(|d| d.kind == DriveKind::Disk)
            .collect();
        let mounts: Vec<_> = disks.iter().map(|d| d.mount_point.as_str()).collect();
        assert_eq!(mounts, ["/", "/media/nw/Big Disk", "/mnt/usb"]);
        assert_eq!(
            disks.iter().map(|d| d.recommended).collect::<Vec<_>>(),
            [true, true, false]
        );
        // The current location (under /home on the root drive) is marked.
        assert_eq!(
            drives.iter().map(|d| d.selected).collect::<Vec<_>>(),
            [true, false, false, false, false, false]
        );
    }

    #[test]
    fn zfs_datasets_and_network_shares_are_listed_with_their_kind() {
        let drives = drives_from(parse_mounts(MOUNTS), space, Path::new("/mnt/smb/nw"));
        let listed: Vec<_> = drives
            .iter()
            .map(|d| (d.mount_point.as_str(), d.kind, d.device.as_str()))
            .collect();
        assert_eq!(
            listed,
            [
                ("/", DriveKind::Disk, "/dev/nvme0n1p2"),
                ("/media/nw/Big Disk", DriveKind::Disk, "/dev/sdb1"),
                ("/mnt/nas", DriveKind::Network, "server:/share"),
                ("/mnt/smb", DriveKind::Network, "//nas/cctv"),
                ("/mnt/tank/media", DriveKind::Zfs, "tank/media"),
                ("/mnt/usb", DriveKind::Disk, "/dev/sdc1"),
            ]
        );
        // Read-only datasets are left out; a share can be the current one.
        assert!(drives.iter().all(|d| d.mount_point != "/mnt/tank/backup"));
        let selected: Vec<_> = drives.iter().filter(|d| d.selected).collect();
        assert_eq!(selected.len(), 1);
        assert_eq!(selected[0].mount_point, "/mnt/smb");
        assert_eq!(drives[4].folder, "/mnt/tank/media/nw-storage");
        // The picker reads `kind` from the drive list.
        let json = serde_json::to_value(&drives).unwrap();
        assert_eq!(json[0]["kind"], "disk");
        assert_eq!(json[2]["kind"], "network");
        assert_eq!(json[4]["kind"], "zfs");
    }

    #[test]
    fn system_hidden_fuse_and_read_only_mounts_are_not_listed() {
        let mounts = parse_mounts(
            "\
rpool/ROOT/ubuntu / zfs rw 0 0
rpool/ROOT/ubuntu/var/lib /var/lib zfs rw 0 0
rpool/ROOT/ubuntu/usr/local /usr/local zfs rw 0 0
rpool/USERDATA/home /home zfs rw 0 0
bpool/BOOT/ubuntu /boot zfs rw 0 0
tank /mnt/tank zfs rw 0 0
tank/.ix-apps /mnt/.ix-apps zfs rw 0 0
nas:/export/cctv /mnt/nfs nfs rw,vers=3 0 0
nas.local:/cctv /srv/cctv nfs4 rw,vers=4.2 0 0
//nas/new /mnt/smb3 smb3 rw 0 0
//nas/ro /mnt/smb-ro cifs ro 0 0
nas:/scratch /tmp/nfs nfs4 rw 0 0
nas:/snap /var/snap/nfs nfs4 rw 0 0
me@host: /mnt/ssh fuse.sshfs rw 0 0
gvfsd-fuse /run/user/1000/gvfs fuse.gvfsd-fuse rw 0 0
shfs /mnt/user fuse.shfs rw 0 0
overlay /var/lib/docker/overlay2/x/merged overlay rw 0 0
",
        );
        let kept: Vec<_> = disk_mounts(mounts)
            .into_iter()
            .map(|m| (m.mount_point, kind_of(&m.filesystem)))
            .collect();
        assert_eq!(
            kept,
            [
                ("/".to_owned(), DriveKind::Zfs),
                ("/home".to_owned(), DriveKind::Zfs),
                ("/mnt/nfs".to_owned(), DriveKind::Network),
                ("/mnt/smb3".to_owned(), DriveKind::Network),
                ("/mnt/tank".to_owned(), DriveKind::Zfs),
                ("/srv/cctv".to_owned(), DriveKind::Network),
            ]
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_share_that_does_not_answer_is_left_out_and_not_asked_again() {
        static WAITING: std::sync::Mutex<std::collections::BTreeSet<String>> =
            std::sync::Mutex::new(std::collections::BTreeSet::new());
        let asked = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let (release, hung) = std::sync::mpsc::channel::<()>();
        let counter = std::sync::Arc::clone(&asked);
        let first = bounded_space(
            "/mnt/hung",
            &WAITING,
            Duration::from_millis(50),
            move |_| {
                counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let _ = hung.recv();
                Some((1, 1))
            },
        );
        assert_eq!(first, None);
        // Still hanging: answered at once, without another query.
        let counter = std::sync::Arc::clone(&asked);
        let again = bounded_space("/mnt/hung", &WAITING, Duration::from_secs(5), move |_| {
            counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Some((2, 2))
        });
        assert_eq!(again, None);
        assert_eq!(asked.load(std::sync::atomic::Ordering::SeqCst), 1);
        // Once it answers, it is asked again normally.
        release.send(()).unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while WAITING.lock().unwrap().contains("/mnt/hung") {
            assert!(
                std::time::Instant::now() < deadline,
                "the query never ended"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
        let answered = bounded_space("/mnt/hung", &WAITING, Duration::from_secs(5), |_| {
            Some((3, 3))
        });
        assert_eq!(answered, Some((3, 3)));
        // An answered query never blocks the next one.
        for _ in 0..50 {
            let next = bounded_space("/mnt/hung", &WAITING, Duration::from_secs(5), |_| {
                Some((4, 4))
            });
            assert_eq!(next, Some((4, 4)));
        }
    }

    fn temp_folder(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("nw-folder-{name}-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::canonicalize(dir).unwrap()
    }

    #[cfg(unix)]
    fn mount(device: &str, mount_point: &Path, filesystem: &str) -> Mount {
        Mount {
            device: device.into(),
            mount_point: mount_point.to_string_lossy().into_owned(),
            filesystem: filesystem.into(),
            read_only: false,
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_folder_on_a_zfs_dataset_or_share_can_be_chosen() {
        let dir = temp_folder("ok");
        let cameras = dir.join("cameras");
        std::fs::create_dir_all(&cameras).unwrap();
        let link = dir.join("link");
        std::os::unix::fs::symlink(&cameras, &link).unwrap();
        let never = |_: &Path| None;
        for (device, filesystem) in [
            ("tank/cctv", "zfs"),
            ("nas:/cctv", "nfs4"),
            ("nas:/cctv", "nfs"),
            ("//nas/cctv", "cifs"),
            ("//nas/cctv", "smb3"),
            ("/dev/sdb1", "ext4"),
        ] {
            let mounts = [
                mount("overlay", Path::new("/"), "overlay"),
                mount(device, &dir, filesystem),
            ];
            assert_eq!(
                check_folder(&cameras, &mounts, never),
                Ok(cameras.clone()),
                "{filesystem}"
            );
            // Links are resolved: the folder saved is the real one.
            assert_eq!(check_folder(&link, &mounts, never), Ok(cameras.clone()));
        }
        // A ZFS dataset in an operating-system folder is not listed, but a
        // folder on it can still be named.
        let mounts = [mount("rpool/ROOT/ubuntu/var/lib", &dir, "zfs")];
        assert_eq!(check_folder(&cameras, &mounts, never), Ok(cameras.clone()));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[cfg(unix)]
    #[test]
    fn a_folder_that_is_missing_relative_a_file_or_on_another_filesystem_is_refused() {
        let dir = temp_folder("refused");
        let file = dir.join("file.txt");
        std::fs::write(&file, b"x").unwrap();
        let inner = dir.join("inner");
        std::fs::create_dir_all(&inner).unwrap();
        let never = |_: &Path| None;
        let on_zfs = [
            mount("overlay", Path::new("/"), "overlay"),
            mount("tank/cctv", &dir, "zfs"),
        ];
        let error = |path: &Path, mounts: &[Mount]| check_folder(path, mounts, never).unwrap_err();

        assert!(error(Path::new(""), &on_zfs).contains("give the folder"));
        assert!(error(Path::new("cctv/cameras"), &on_zfs).contains("not a full path"));
        assert!(error(&dir.join("nope"), &on_zfs).contains("does not exist"));
        assert!(error(&file, &on_zfs).contains("is not a folder"));
        // The container's own file system, a RAM disk, FUSE, read-only.
        let overlay = error(&std::env::temp_dir(), &on_zfs[..1]);
        assert!(
            overlay.contains("not on a drive NeuroWatch records to (overlay at /)"),
            "{overlay}"
        );
        for (device, filesystem) in [("tmpfs", "tmpfs"), ("me@host:", "fuse.sshfs")] {
            let mounts = [on_zfs[1].clone(), mount(device, &inner, filesystem)];
            assert!(error(&inner, &mounts).contains(filesystem));
        }
        let mut read_only = on_zfs[1].clone();
        read_only.read_only = true;
        assert!(error(&inner, &[read_only]).contains("not on a drive"));
        // Stacked on the same mount point, the last mount is the one in use.
        let stacked = [on_zfs[1].clone(), mount("tmpfs", &dir, "tmpfs")];
        assert!(error(&inner, &stacked).contains("tmpfs"));
        // An empty mount point of an unmounted fstab entry.
        let unmounted = check_folder(&inner, &on_zfs, |_: &Path| Some(dir.clone())).unwrap_err();
        assert!(unmounted.contains("is not mounted"), "{unmounted}");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[cfg(unix)]
    #[test]
    fn the_write_test_leaves_nothing_and_fails_where_nothing_can_be_written() {
        use std::os::unix::fs::PermissionsExt;

        let dir = temp_folder("write");
        write_test(&dir).unwrap();
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 0);
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o555)).unwrap();
        // SAFETY: geteuid has no preconditions.
        let root = unsafe { libc::geteuid() } == 0;
        if !root {
            assert_eq!(
                write_test(&dir).unwrap_err().kind(),
                std::io::ErrorKind::PermissionDenied
            );
        }
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();
        let _ = std::fs::remove_dir_all(dir);
    }

    fn names_in(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    #[test]
    fn the_write_test_leaves_a_file_with_the_old_test_name_alone() {
        let dir = temp_folder("write-existing");
        std::fs::write(dir.join(WRITE_TEST_PREFIX), b"someone's file").unwrap();
        for _ in 0..3 {
            write_test(&dir).unwrap();
        }
        assert_eq!(
            std::fs::read(dir.join(WRITE_TEST_PREFIX)).unwrap(),
            b"someone's file"
        );
        assert_eq!(names_in(&dir), [WRITE_TEST_PREFIX]);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[cfg(unix)]
    #[test]
    fn the_write_test_never_writes_through_or_removes_a_link() {
        let dir = temp_folder("write-link");
        let elsewhere = temp_folder("write-link-target");
        let target = elsewhere.join("important");
        std::fs::write(&target, b"keep me").unwrap();
        let link = dir.join(WRITE_TEST_PREFIX);

        std::os::unix::fs::symlink(&target, &link).unwrap();
        write_test(&dir).unwrap();
        assert_eq!(std::fs::read(&target).unwrap(), b"keep me");
        assert_eq!(std::fs::read_link(&link).unwrap(), target);
        assert_eq!(names_in(&dir), [WRITE_TEST_PREFIX]);

        // A dangling link is not created through either.
        std::fs::remove_file(&link).unwrap();
        let nowhere = elsewhere.join("not-there");
        std::os::unix::fs::symlink(&nowhere, &link).unwrap();
        write_test(&dir).unwrap();
        assert!(!nowhere.exists());
        assert_eq!(std::fs::read_link(&link).unwrap(), nowhere);
        assert_eq!(names_in(&dir), [WRITE_TEST_PREFIX]);
        assert_eq!(names_in(&elsewhere), ["important"]);
        let _ = std::fs::remove_dir_all(dir);
        let _ = std::fs::remove_dir_all(elsewhere);
    }

    #[test]
    fn a_taken_probe_name_is_left_alone_and_another_is_tried() {
        let dir = temp_folder("write-collide");
        // The first names tried are taken: by a file and (on Unix) a link.
        let taken: &[&str] = if cfg!(unix) {
            &["link", "taken"]
        } else {
            &["taken"]
        };
        std::fs::write(dir.join("taken"), b"someone's file").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(dir.join("taken"), dir.join("link")).unwrap();
        let mut names = taken.iter().map(|name| (*name).to_owned());
        let mut tried = 0;
        write_probe_named(&dir, || {
            tried += 1;
            names.next().unwrap_or_else(|| "free".to_owned())
        })
        .unwrap();
        assert_eq!(tried, taken.len() + 1, "one more name after each taken one");
        assert_eq!(std::fs::read(dir.join("taken")).unwrap(), b"someone's file");
        assert_eq!(names_in(&dir), taken, "the probe's own file is gone");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn the_write_test_gives_up_when_every_name_is_taken() {
        let dir = temp_folder("write-all-taken");
        std::fs::write(dir.join("taken"), b"someone's file").unwrap();
        let mut tried = 0;
        let error = write_probe_named(&dir, || {
            tried += 1;
            "taken".to_owned()
        })
        .unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::AlreadyExists);
        assert_eq!(tried, PROBE_ATTEMPTS);
        assert_eq!(std::fs::read(dir.join("taken")).unwrap(), b"someone's file");
        assert_eq!(names_in(&dir), ["taken"]);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[cfg(unix)]
    #[test]
    fn only_the_probes_own_file_is_removed() {
        let dir = temp_folder("write-swapped");
        let path = dir.join("probe");
        let file = create_probe(&path).unwrap();
        // Something moves the probe's file away and puts its own there.
        std::fs::rename(&path, dir.join("moved")).unwrap();
        std::fs::write(&path, b"someone's file").unwrap();
        remove_probe(&path, file);
        assert_eq!(std::fs::read(&path).unwrap(), b"someone's file");
        assert_eq!(names_in(&dir), ["moved", "probe"]);

        // Its own file at the name is removed.
        let path = dir.join("own");
        remove_probe(&path, create_probe(&path).unwrap());
        assert!(!path.exists());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn probes_at_the_same_time_all_pass_and_leave_nothing() {
        let dir = temp_folder("write-parallel");
        std::thread::scope(|scope| {
            for _ in 0..4 {
                scope.spawn(|| {
                    for _ in 0..25 {
                        write_test(&dir).unwrap();
                    }
                });
            }
        });
        assert_eq!(names_in(&dir), Vec::<String>::new());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn the_current_drive_is_the_longest_matching_mount() {
        let drives = drives_from(
            parse_mounts(MOUNTS),
            space,
            Path::new("/media/nw/Big Disk/nw-storage"),
        );
        let selected: Vec<_> = drives.iter().filter(|d| d.selected).collect();
        assert_eq!(selected.len(), 1);
        assert_eq!(selected[0].mount_point, "/media/nw/Big Disk");
    }

    #[test]
    fn only_a_listed_drive_can_be_chosen() {
        let dir = std::env::temp_dir().join(format!("nw-drive-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let mount = dir.to_string_lossy().into_owned();
        let drives = vec![Drive {
            mount_point: mount.clone(),
            device: "/dev/sdz1".into(),
            filesystem: "ext4".into(),
            kind: DriveKind::Disk,
            total_bytes: 1,
            available_bytes: 1,
            recommended: false,
            selected: false,
            folder: dir.join(STORAGE_FOLDER).to_string_lossy().into_owned(),
            writable: true,
        }];

        assert!(prepare_on(&drives, "/etc").is_err());
        assert!(prepare_on(&drives, &format!("{mount}/../..")).is_err());
        let folder = prepare_on(&drives, &mount).unwrap();
        assert_eq!(folder, dir.join(STORAGE_FOLDER));
        assert!(folder.is_dir());
        assert_eq!(
            std::fs::read_dir(&folder).unwrap().count(),
            0,
            "nothing left"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    fn drive(mount: &str) -> Drive {
        Drive {
            mount_point: mount.into(),
            device: "/dev/sdz1".into(),
            filesystem: "ext4".into(),
            kind: DriveKind::Disk,
            total_bytes: 1,
            available_bytes: 1,
            recommended: true,
            selected: false,
            folder: String::new(),
            writable: false,
        }
    }

    #[test]
    fn the_system_drive_records_under_home_when_its_top_is_not_writable() {
        let drives = vec![drive("/"), drive("/media/big")];
        let home = Path::new("/home/ubuntu");
        let only_home = |p: &Path| p.starts_with("/home") || p.starts_with("/media/big");
        let (folder, writable) = folder_on(&drives, &drives[0], Some(home), &only_home);
        assert_eq!(folder, Path::new("/home/ubuntu/Videos/neurowatch"));
        assert!(writable);
        let (folder, writable) = folder_on(&drives, &drives[1], Some(home), &only_home);
        assert_eq!(folder, Path::new("/media/big/nw-storage"));
        assert!(writable);
    }

    #[test]
    fn a_drive_only_root_can_write_is_marked_not_writable() {
        let drives = vec![drive("/"), drive("/mnt/locked")];
        let home = Path::new("/home/ubuntu");
        let (folder, writable) = folder_on(&drives, &drives[1], Some(home), &|_: &Path| false);
        assert_eq!(folder, Path::new("/mnt/locked/nw-storage"));
        assert!(!writable);
    }

    #[test]
    fn windows_lists_only_writable_fixed_and_removable_volumes() {
        let volume = |letter: &str, filesystem: &str, read_only| Mount {
            device: format!("{letter}:"),
            mount_point: format!("{letter}:\\"),
            filesystem: filesystem.to_owned(),
            read_only,
        };
        let mounts = windows_disks(vec![
            (2, volume("E", "exFAT", false)),
            (3, volume("C", "NTFS", false)),
            (3, volume("D", "ReFS", true)),
            (4, volume("N", "NTFS", false)), // network
            (5, volume("F", "UDF", false)),  // optical
            (6, volume("R", "NTFS", false)), // RAM disk
            (1, volume("X", "", false)),     // no media/root
        ]);
        let drives = drives_on(
            mounts,
            |mount| match mount.mount_point.as_str() {
                "C:\\" => Some((500_000_000_000, 120_000_000_000)),
                "E:\\" => Some((64_000_000_000, 40_000_000_000)),
                _ => None,
            },
            Path::new(""),
        );
        assert_eq!(
            drives
                .iter()
                .map(|d| d.mount_point.as_str())
                .collect::<Vec<_>>(),
            ["C:\\", "E:\\"]
        );
        assert_eq!(drives[0].device, "C:");
        assert_eq!(drives[0].filesystem, "NTFS");
        assert_eq!(drives[0].available_bytes, 120_000_000_000);
        assert!(drives[0].recommended);
        assert!(!drives[1].recommended);
        assert!(drives_on(
            windows_disks(vec![(3, volume("C", "NTFS", false))]),
            |_| None,
            Path::new("")
        )
        .is_empty());

        assert_eq!(
            windows_drive_of(&drives, "c:/Users/x/Videos"),
            Some(&drives[0])
        );
        assert_eq!(
            windows_drive_of(&drives, "e:\\nw-storage"),
            Some(&drives[1])
        );
        assert!(windows_drive_of(&drives, "Z:\\Videos").is_none());
    }

    #[test]
    fn windows_path_matching_accepts_either_slash_and_checks_component_boundaries() {
        assert!(windows_path_under("c:/Users/x/Videos", "C:\\"));
        assert!(windows_path_under("C:\\", "c:/"));
        assert!(windows_path_under(
            "d:\\Recordings\\Camera",
            "D:/recordings"
        ));
        assert!(!windows_path_under("D:/Recordings-old", "d:\\Recordings"));
        assert!(!windows_path_under("C:/Videos", "D:\\"));
        assert!(!windows_path_under("C:Videos", "C:\\"));
    }
}
