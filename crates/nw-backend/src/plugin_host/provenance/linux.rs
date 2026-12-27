//! Linux: the process behind a Unix socket, from `SO_PEERCRED` and `/proc`.
use super::{sha256_limited, FileFacts, PeerProcess, MAX_IMAGE_BYTES};
use std::ffi::OsString;
use std::fs::File;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::MetadataExt;
use std::os::unix::net::UnixStream;
use std::path::PathBuf;

const ENDED: &str = "The plugin's process has ended";
const CHANGED: &str = "The plugin's process changed while it was being checked; try again";
const HIDDEN: &str =
    "The plugin runs where the recorder cannot see its process (another container or namespace)";

/// `SO_PEERPIDFD` (Linux 6.5): a pidfd for the socket's peer. 77 on the
/// architectures that take the generic socket option numbers; elsewhere the
/// start time alone pins the process.
#[cfg(any(
    target_arch = "x86",
    target_arch = "x86_64",
    target_arch = "arm",
    target_arch = "aarch64",
    target_arch = "riscv64",
    target_arch = "loongarch64",
    target_arch = "powerpc64",
    target_arch = "s390x"
))]
const SO_PEERPIDFD: Option<libc::c_int> = Some(77);
#[cfg(not(any(
    target_arch = "x86",
    target_arch = "x86_64",
    target_arch = "arm",
    target_arch = "aarch64",
    target_arch = "riscv64",
    target_arch = "loongarch64",
    target_arch = "powerpc64",
    target_arch = "s390x"
)))]
const SO_PEERPIDFD: Option<libc::c_int> = None;

/// Holds on to the process read, to tell later whether it is still the same.
pub(crate) struct Pin {
    pid: i32,
    starttime: u64,
    pidfd: Option<OwnedFd>,
    /// Device and inode of the program read, when it could be read.
    image: Option<(u64, u64)>,
}

impl Pin {
    /// `Ok` while the process read is still running under the same id, the
    /// same program (an `exec` of another program since is a change).
    pub(crate) fn still_same(&self) -> Result<(), String> {
        if self.pidfd.as_ref().is_some_and(has_exited) {
            return Err(ENDED.to_owned());
        }
        if read_starttime(self.pid) != Some(self.starttime) {
            return Err(CHANGED.to_owned());
        }
        if let Some(image) = self.image {
            let now = std::fs::metadata(format!("/proc/{}/exe", self.pid))
                .ok()
                .map(|metadata| (metadata.dev(), metadata.ino()));
            if now != Some(image) {
                return Err(CHANGED.to_owned());
            }
        }
        Ok(())
    }
}

/// The process at the other end of `stream`: the one that listened (for a
/// connection the recorder made) or connected.
pub(crate) fn read_unix_peer(stream: &UnixStream) -> Result<(PeerProcess, Pin), String> {
    let fd = stream.as_raw_fd();
    let credentials = peer_credentials(fd)
        .map_err(|error| format!("Could not tell which process runs this plugin: {error}"))?;
    let pidfd = peer_pidfd(fd)?;
    // SAFETY: geteuid has no preconditions and cannot fail.
    let euid = unsafe { libc::geteuid() };
    read_process(credentials.pid, credentials.uid, euid, pidfd)
}

/// Reads process `pid`, which runs as `uid`, for a recorder running as `euid`.
fn read_process(
    pid: i32,
    uid: u32,
    euid: u32,
    pidfd: Option<OwnedFd>,
) -> Result<(PeerProcess, Pin), String> {
    let id = u32::try_from(pid)
        .ok()
        .filter(|id| *id > 0)
        .ok_or_else(|| HIDDEN.to_owned())?;
    if let Some(pidfd) = &pidfd {
        // The pidfd names the process the socket recorded; `-1` once it ended.
        let named = std::fs::read_to_string(format!("/proc/self/fdinfo/{}", pidfd.as_raw_fd()))
            .ok()
            .and_then(|text| pid_from_fdinfo(&text));
        if named.is_some_and(|named| named != pid) {
            return Err(ENDED.to_owned());
        }
    }
    let starttime = read_starttime(pid).ok_or_else(|| ENDED.to_owned())?;
    let mut peer = PeerProcess {
        pid: id,
        same_user: uid == euid,
        image: None,
        image_sha256: None,
        deleted: false,
        image_file: None,
    };
    let mut image = None;
    if peer.same_user {
        // The exact file the process runs, even when its path now names
        // another file or none; everything below reads this one open file.
        if let Ok(file) = File::open(format!("/proc/{pid}/exe")) {
            if let Ok(metadata) = file.metadata() {
                let deleted = metadata.nlink() == 0;
                image = Some((metadata.dev(), metadata.ino()));
                peer.deleted = deleted;
                peer.image_file = Some(FileFacts::of(&metadata));
                peer.image = std::fs::read_link(format!("/proc/self/fd/{}", file.as_raw_fd()))
                    .ok()
                    .map(|path| without_deleted_suffix(path, deleted));
                peer.image_sha256 = sha256_limited(file, MAX_IMAGE_BYTES).ok().flatten();
            }
        }
    }
    let pin = Pin {
        pid,
        starttime,
        pidfd,
        image,
    };
    pin.still_same()?;
    Ok((peer, pin))
}

fn peer_credentials(fd: RawFd) -> io::Result<libc::ucred> {
    let mut credentials = libc::ucred {
        pid: 0,
        uid: 0,
        gid: 0,
    };
    let mut length = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
    // SAFETY: `credentials` and `length` are valid for the call and `length`
    // is its size; `fd` is open for the borrow of the socket.
    let result = unsafe {
        libc::getsockopt(
            fd,
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            std::ptr::from_mut(&mut credentials).cast(),
            &raw mut length,
        )
    };
    if result != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(credentials)
}

/// A pidfd for the peer, where the kernel gives one (Linux 6.5 and later).
fn peer_pidfd(fd: RawFd) -> Result<Option<OwnedFd>, String> {
    let Some(option) = SO_PEERPIDFD else {
        return Ok(None);
    };
    let mut pidfd: libc::c_int = -1;
    let mut length = std::mem::size_of::<libc::c_int>() as libc::socklen_t;
    // SAFETY: `pidfd` and `length` are valid for the call and `length` is its
    // size; `fd` is open for the borrow of the socket.
    let result = unsafe {
        libc::getsockopt(
            fd,
            libc::SOL_SOCKET,
            option,
            std::ptr::from_mut(&mut pidfd).cast(),
            &raw mut length,
        )
    };
    if result != 0 {
        return match io::Error::last_os_error().raw_os_error() {
            // The process that listened has ended (EINVAL on 6.5 to 6.8).
            Some(libc::ESRCH | libc::EINVAL) => Err(ENDED.to_owned()),
            // Older kernels (ENOPROTOOPT), no peer process recorded (ENODATA).
            _ => Ok(None),
        };
    }
    if pidfd < 0 {
        return Ok(None);
    }
    // SAFETY: the kernel just made this descriptor (close-on-exec) for us and
    // nothing else owns it.
    Ok(Some(unsafe { OwnedFd::from_raw_fd(pidfd) }))
}

/// A pidfd is readable once its process has ended.
fn has_exited(pidfd: &OwnedFd) -> bool {
    let mut poll = libc::pollfd {
        fd: pidfd.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    for _ in 0..3 {
        // SAFETY: one valid `pollfd`, and no waiting.
        let ready = unsafe { libc::poll(&raw mut poll, 1, 0) };
        if ready == 0 {
            return false;
        }
        if ready > 0 || io::Error::last_os_error().kind() != io::ErrorKind::Interrupted {
            return true;
        }
    }
    true
}

fn read_starttime(pid: i32) -> Option<u64> {
    std::fs::read_to_string(format!("/proc/{pid}/stat"))
        .ok()
        .and_then(|stat| starttime_from_stat(&stat))
}

/// Field 22 of `/proc/<pid>/stat`, the start time in clock ticks after boot.
/// The program name (field 2) is in parentheses and may hold spaces and `)`.
fn starttime_from_stat(stat: &str) -> Option<u64> {
    let (_, after_name) = stat.rsplit_once(')')?;
    // Field 3 is the first after the name.
    after_name.split_whitespace().nth(22 - 3)?.parse().ok()
}

/// The `Pid:` line of a pidfd's `fdinfo`.
fn pid_from_fdinfo(text: &str) -> Option<i32> {
    text.lines()
        .find_map(|line| line.strip_prefix("Pid:"))
        .and_then(|pid| pid.trim().parse().ok())
}

/// The kernel names a deleted file's path with ` (deleted)` after it.
fn without_deleted_suffix(path: PathBuf, deleted: bool) -> PathBuf {
    if !deleted {
        return path;
    }
    let kept = path
        .as_os_str()
        .as_bytes()
        .strip_suffix(b" (deleted)")
        .map(<[u8]>::to_vec);
    kept.map_or(path, |kept| PathBuf::from(OsString::from_vec(kept)))
}

#[cfg(test)]
mod tests {
    #![allow(
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::panic,
        clippy::indexing_slicing
    )] // test code
    use super::super::{classify, InstallPlaces, NoReceipts, SystemFiles, REPLACED};
    use super::*;

    fn euid() -> u32 {
        // SAFETY: geteuid has no preconditions and cannot fail.
        unsafe { libc::geteuid() }
    }

    fn sha256_of(path: &std::path::Path) -> Option<[u8; 32]> {
        sha256_limited(File::open(path).unwrap(), MAX_IMAGE_BYTES).unwrap()
    }

    #[test]
    fn the_start_time_is_field_22_whatever_the_program_is_called() {
        let rest = "S 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15 16 17 18 987654 20 21";
        assert_eq!(
            starttime_from_stat(&format!("42 (nw-motion) {rest}")),
            Some(987_654)
        );
        // A name with spaces and parentheses cannot shift the fields.
        assert_eq!(
            starttime_from_stat(&format!("42 (a) b (c d) {rest}")),
            Some(987_654)
        );
        assert_eq!(starttime_from_stat("42 (short) S 1 2"), None);
        assert_eq!(starttime_from_stat("no name here"), None);
    }

    #[test]
    fn a_pidfd_names_its_process_in_fdinfo() {
        let text = "pos:\t0\nflags:\t02000002\nmnt_id:\t15\nino:\t1057\nPid:\t4242\nNSpid:\t4242\n";
        assert_eq!(pid_from_fdinfo(text), Some(4242));
        assert_eq!(pid_from_fdinfo("Pid:\t-1\n"), Some(-1));
        assert_eq!(pid_from_fdinfo("pos:\t0\n"), None);
    }

    #[test]
    fn the_deleted_suffix_goes_only_from_a_deleted_file() {
        let path = PathBuf::from("/opt/nw-motion/bin/nw-motion (deleted)");
        assert_eq!(
            without_deleted_suffix(path.clone(), true),
            PathBuf::from("/opt/nw-motion/bin/nw-motion")
        );
        assert_eq!(without_deleted_suffix(path.clone(), false), path);
    }

    #[test]
    fn a_socket_peer_in_this_process_is_this_user_and_this_program() {
        let (ours, theirs) = UnixStream::pair().unwrap();
        let (peer, pin) = read_unix_peer(&ours).unwrap();
        assert_eq!(peer.pid, std::process::id());
        assert!(peer.same_user);
        assert!(!peer.deleted);
        let exe = std::env::current_exe().unwrap();
        assert_eq!(peer.image.as_deref(), Some(exe.as_path()));
        assert_eq!(peer.image_sha256, sha256_of(&exe));
        let file = peer.image_file.unwrap();
        let metadata = std::fs::metadata(&exe).unwrap();
        assert_eq!((file.device, file.inode), (metadata.dev(), metadata.ino()));
        pin.still_same().unwrap();
        drop(theirs);
    }

    #[test]
    fn another_users_process_is_neither_read_nor_the_same_user() {
        // The recorder as some other user: this process is "theirs".
        let pid = i32::try_from(std::process::id()).unwrap();
        let (peer, _) = read_process(pid, euid(), euid().wrapping_add(1), None).unwrap();
        assert!(!peer.same_user);
        assert_eq!(peer.image, None);
        assert_eq!(peer.image_sha256, None);
        assert_eq!(
            classify(
                &peer,
                "nw.motion",
                &InstallPlaces::for_this_user(),
                &NoReceipts,
                &SystemFiles
            ),
            super::super::Provenance::Manual {
                reason: super::super::OTHER_USER.into()
            }
        );
    }

    #[test]
    fn a_process_that_is_not_visible_is_refused() {
        assert!(read_process(0, euid(), euid(), None).is_err());
    }

    /// A new private folder, its path resolved.
    fn private_dir() -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("nw-provenance-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::canonicalize(&dir).unwrap()
    }

    /// Copies the shell to `copy` and starts it, waiting for input until it is
    /// killed (or its `Child` dropped). Not `sleep`: where the coreutils are
    /// one program (uutils), a copy under another name refuses to run.
    fn start_sleeping_copy(copy: &std::path::Path) -> std::process::Child {
        std::fs::copy("/bin/sh", copy).unwrap();
        // Another test thread may fork while the copy is still open for
        // writing ("text file busy"): try again for a moment.
        let mut tries = 0;
        loop {
            let started = std::process::Command::new(copy)
                .args(["-c", "read _"])
                .stdin(std::process::Stdio::piped())
                .spawn();
            match started {
                Ok(child) => break child,
                Err(error) if error.raw_os_error() == Some(libc::ETXTBSY) && tries < 50 => {
                    tries += 1;
                    std::thread::sleep(std::time::Duration::from_millis(20));
                }
                Err(error) => panic!("could not start the copy: {error}"),
            }
        }
    }

    /// Starts a waiting program from a private folder.
    fn sleeping_copy() -> (std::process::Child, PathBuf, PathBuf) {
        let dir = private_dir();
        let copy = dir.join("nw-motion");
        let child = start_sleeping_copy(&copy);
        (child, dir, copy)
    }

    /// One receipt, for any version asked.
    struct OneReceipt(super::super::Receipt);

    impl super::super::ReceiptLookup for OneReceipt {
        fn receipt(
            &self,
            _: super::super::OfficialPlugin,
            _: Option<&str>,
        ) -> Option<super::super::Receipt> {
            Some(self.0.clone())
        }
    }

    #[test]
    fn a_managed_copy_under_a_linked_data_folder_is_told_by_its_real_path() {
        use super::super::{InstallSource, LinuxPlaces, OfficialPlugin, Provenance, Receipt};
        // `~/.local/share` reached through a link, as when the home folder
        // or the data folder is a link to another disk.
        let dir = private_dir();
        let real = dir.join("real");
        std::fs::create_dir_all(&real).unwrap();
        let link = dir.join("link");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let layout = "nw-motion/0.2.3/nw-motion/bin/nw-motion";
        let real_root = real.join("share/neurowatch/plugins");

        // The recorder reads its places before any plugin is installed: the
        // plugins folder does not exist yet, but its existing part resolves.
        std::fs::create_dir_all(real.join("share")).unwrap();
        let before = LinuxPlaces::under(Some(link.join("share")));
        assert_eq!(before.managed_root.as_deref(), Some(real_root.as_path()));

        // Installed afterwards, through the link.
        let installed = link.join("share/neurowatch/plugins").join(layout);
        std::fs::create_dir_all(installed.parent().unwrap()).unwrap();
        let mut child = start_sleeping_copy(&installed);
        let pid = i32::try_from(child.id()).unwrap();
        let (peer, _pin) = read_process(pid, euid(), euid(), None).unwrap();
        // The system names the running program by its real path.
        let real_program = real_root.join(layout);
        assert_eq!(peer.image.as_deref(), Some(real_program.as_path()));

        let receipts = OneReceipt(Receipt {
            version: "0.2.3".into(),
            binary_sha256: sha256_of(&real_program).unwrap(),
        });
        let expected = Provenance::Official {
            plugin: OfficialPlugin::Motion,
            source: InstallSource::RecorderManaged {
                version: "0.2.3".into(),
            },
        };
        // Read once the plugins folder exists, the places are the same.
        let after = LinuxPlaces::under(Some(link.join("share")));
        assert_eq!(after, before);
        for places in [before, after] {
            let decided = classify(
                &peer,
                "nw.motion",
                &InstallPlaces::Linux(places),
                &receipts,
                &SystemFiles,
            );
            assert_eq!(decided, expected);
        }
        child.kill().unwrap();
        child.wait().unwrap();
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_program_deleted_after_it_started_needs_a_restart() {
        let (mut child, dir, copy) = sleeping_copy();
        let pid = i32::try_from(child.id()).unwrap();
        let (peer, pin) = read_process(pid, euid(), euid(), None).unwrap();
        assert!(!peer.deleted);
        assert_eq!(peer.image.as_deref(), Some(copy.as_path()));
        assert_eq!(peer.image_sha256, sha256_of(&copy));
        pin.still_same().unwrap();

        std::fs::remove_file(&copy).unwrap();
        let (peer, _) = read_process(pid, euid(), euid(), None).unwrap();
        assert!(peer.deleted);
        assert_eq!(
            peer.image.as_deref(),
            Some(copy.as_path()),
            "without the kernel's ' (deleted)'"
        );
        assert!(
            peer.image_sha256.is_some(),
            "the running file is still read"
        );
        assert_eq!(
            classify(
                &peer,
                "nw.motion",
                &InstallPlaces::for_this_user(),
                &NoReceipts,
                &SystemFiles
            ),
            super::super::Provenance::Manual {
                reason: REPLACED.into()
            }
        );

        // Once it ends, the pin no longer holds.
        child.kill().unwrap();
        child.wait().unwrap();
        assert!(pin.still_same().is_err());
        let _ = std::fs::remove_dir_all(dir);
    }
}
