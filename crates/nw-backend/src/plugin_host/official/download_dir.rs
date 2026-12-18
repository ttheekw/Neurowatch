//! Where an Install or Update job keeps its download: a folder of its own,
//! private to the recorder's user, removed when the job ends whatever the
//! outcome. Never a shared temporary folder.
//!
//! - **Linux**: `$XDG_CACHE_HOME/neurowatch/plugin-downloads/<job>/` (else
//!   `~/.cache/…`). The cache folder must be the user's own (it may be a
//!   link to another disk); `neurowatch` and `plugin-downloads` must be real
//!   folders (no links) owned by the recorder's effective user, and are made
//!   0700; each job's folder is made new, 0700.
//! - **Windows**: `%LOCALAPPDATA%\NeuroWatch\plugin-downloads\<job>\`, which
//!   only the user (and administrators) can reach.
//!
//! Folders left by a job that ended without cleaning up (the recorder
//! stopped meanwhile) are removed once over [`LEFTOVER_AGE`] old, when the
//! next job starts.
//!
//! **Free space**: before a release file is written, the download folder's
//! disk (and the install folder's, when known) must have at least four times
//! its size plus [`MARGIN`] free. When the free space cannot be read, the
//! download goes ahead, and a disk that fills up meanwhile is reported as
//! `disk_full` from the failed write.
use super::release::ASSET_LIMIT;
use super::Failure;
use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

pub(crate) const DISK_FULL: &str = "disk_full";
/// Leftovers of older jobs are removed past this age.
pub(crate) const LEFTOVER_AGE: Duration = Duration::from_secs(60 * 60);
/// Free space kept beyond four times the download.
pub(crate) const MARGIN: u64 = 100 * 1024 * 1024;

#[cfg(windows)]
const PARTS: [&str; 2] = ["NeuroWatch", "plugin-downloads"];
#[cfg(not(windows))]
const PARTS: [&str; 2] = ["neurowatch", "plugin-downloads"];

/// The folder job folders are made in: `<base>/neurowatch/plugin-downloads`
/// (`<base>\NeuroWatch\plugin-downloads` on Windows).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DownloadPlaces {
    /// The user's cache folder (Linux) or local application data (Windows).
    pub base: PathBuf,
}

impl DownloadPlaces {
    pub(crate) fn for_this_user() -> Option<Self> {
        #[cfg(windows)]
        let base = dirs::data_local_dir();
        #[cfg(not(windows))]
        let base = dirs::cache_dir();
        base.map(|base| Self { base })
    }

    pub(crate) fn root(&self) -> PathBuf {
        PARTS
            .iter()
            .fold(self.base.clone(), |path, part| path.join(part))
    }

    /// Make the folders down to the root, checking each.
    fn prepare(&self) -> io::Result<PathBuf> {
        #[cfg(unix)]
        {
            use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
            // SAFETY: geteuid has no preconditions and cannot fail.
            let me = unsafe { libc::geteuid() };
            if !self.base.exists() {
                std::fs::DirBuilder::new()
                    .recursive(true)
                    .mode(0o700)
                    .create(&self.base)?;
            }
            // The cache folder itself may be a link (to another disk).
            let base = std::fs::metadata(&self.base)?;
            if !base.is_dir() || base.uid() != me {
                return Err(io::Error::other(format!(
                    "{} is not a folder of this user's",
                    self.base.display()
                )));
            }
            let mut path = self.base.clone();
            for part in PARTS {
                path.push(part);
                match std::fs::symlink_metadata(&path) {
                    Ok(found) => {
                        if !found.file_type().is_dir() || found.uid() != me {
                            return Err(io::Error::other(format!(
                                "{} is not a private folder of this user's",
                                path.display()
                            )));
                        }
                        if found.mode() & 0o077 != 0 {
                            std::fs::set_permissions(
                                &path,
                                std::fs::Permissions::from_mode(0o700),
                            )?;
                        }
                    }
                    Err(error) if error.kind() == io::ErrorKind::NotFound => {
                        std::fs::DirBuilder::new().mode(0o700).create(&path)?;
                    }
                    Err(error) => return Err(error),
                }
            }
            Ok(path)
        }
        #[cfg(not(unix))]
        {
            let root = self.root();
            std::fs::create_dir_all(&root)?;
            Ok(root)
        }
    }

    /// Remove job folders older than `age` (not the running job's: it is
    /// made after this).
    pub(crate) fn clean_leftovers(&self, age: Duration) {
        let Ok(entries) = std::fs::read_dir(self.root()) else {
            return;
        };
        for entry in entries.flatten() {
            let name = entry.file_name();
            let is_job = name.to_str().is_some_and(|name| {
                name.len() == 32 && name.bytes().all(|b| b.is_ascii_hexdigit())
            });
            let old = entry
                .metadata()
                .and_then(|metadata| metadata.modified())
                .ok()
                .and_then(|modified| modified.elapsed().ok())
                .is_some_and(|elapsed| elapsed >= age);
            let folder = entry.file_type().is_ok_and(|kind| kind.is_dir());
            if is_job && old && folder {
                let _ = std::fs::remove_dir_all(entry.path());
            }
        }
    }
}

/// One job's download folder; removed with everything in it when dropped.
#[derive(Debug)]
pub(crate) struct DownloadDir {
    path: PathBuf,
}

impl DownloadDir {
    /// A new folder for job `job` (its id).
    pub(crate) fn create(places: &DownloadPlaces, job: &str) -> io::Result<Self> {
        let root = places.prepare()?;
        let path = root.join(job);
        let mut builder = std::fs::DirBuilder::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o700);
        }
        // New: fails when anything is there already.
        builder.create(&path)?;
        Ok(Self { path })
    }

    pub(crate) fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for DownloadDir {
    fn drop(&mut self) {
        if let Err(error) = std::fs::remove_dir_all(&self.path) {
            if error.kind() != io::ErrorKind::NotFound {
                tracing::warn!(path = %self.path.display(), %error,
                    "Could not remove a plugin download folder");
            }
        }
    }
}

/// The free space needed before writing a release file of `size` bytes
/// (when unknown: the largest accepted).
pub(crate) fn needed(size: Option<u64>) -> u64 {
    size.unwrap_or(ASSET_LIMIT)
        .saturating_mul(4)
        .saturating_add(MARGIN)
}

/// `free` bytes (`None`: unknown) are enough for `needed`.
pub(crate) fn enough(name: &str, free: Option<u64>, needed: u64) -> Result<(), Failure> {
    match free {
        Some(free) if free < needed => Err(Failure::new(
            DISK_FULL,
            format!(
                "There is not enough free disk space to install {name}: it needs {} MiB, {} MiB are free",
                needed.div_ceil(1024 * 1024),
                free / (1024 * 1024)
            ),
        )),
        _ => Ok(()),
    }
}

/// A write failed because the disk is full.
pub(crate) fn disk_full(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::StorageFull | io::ErrorKind::QuotaExceeded
    )
}

pub(crate) fn no_space(name: &str) -> Failure {
    Failure::new(
        DISK_FULL,
        format!("The disk filled up while installing {name}; free some space and try again"),
    )
}

/// The free bytes of the disk holding `path` (the deepest existing part of
/// it); `None` when they cannot be read.
pub(crate) fn free_space(path: &Path) -> Option<u64> {
    let existing = path.ancestors().find(|part| part.exists())?;
    let text = existing.to_str()?;
    crate::storage_drives::space(text).map(|(_, available)| available)
}

/// Platform-neutral: these run on Windows too.
#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)] // test code
mod tests {
    use super::*;

    fn places() -> DownloadPlaces {
        DownloadPlaces {
            base: std::env::temp_dir().join(format!("nw-dl-{}", uuid::Uuid::new_v4().simple())),
        }
    }

    #[test]
    fn a_job_folder_is_private_and_removed_when_dropped() {
        let places = places();
        let job = uuid::Uuid::new_v4().simple().to_string();
        let dir = DownloadDir::create(&places, &job).unwrap();
        assert_eq!(dir.path(), places.root().join(&job));
        assert!(dir.path().is_dir());
        std::fs::write(dir.path().join("file"), b"x").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            for path in [
                dir.path().to_owned(),
                places.root(),
                places.base.join(PARTS[0]),
            ] {
                let mode = std::fs::metadata(&path).unwrap().permissions().mode();
                assert_eq!(mode & 0o777, 0o700, "{}", path.display());
            }
        }
        // The same job cannot have two.
        assert!(DownloadDir::create(&places, &job).is_err());
        let path = dir.path().to_owned();
        drop(dir);
        assert!(!path.exists());
        let _ = std::fs::remove_dir_all(&places.base);
    }

    #[cfg(unix)]
    #[test]
    fn a_link_in_place_of_a_folder_is_refused() {
        let places = places();
        let elsewhere = places.base.with_extension("elsewhere");
        std::fs::create_dir_all(&places.base).unwrap();
        std::fs::create_dir_all(&elsewhere).unwrap();
        std::os::unix::fs::symlink(&elsewhere, places.base.join(PARTS[0])).unwrap();
        assert!(DownloadDir::create(&places, "0123").is_err());
        assert_eq!(std::fs::read_dir(&elsewhere).unwrap().count(), 0);
        let _ = std::fs::remove_dir_all(&places.base);
        let _ = std::fs::remove_dir_all(&elsewhere);
    }

    #[test]
    fn only_old_job_folders_are_cleaned_up() {
        let places = places();
        let old = DownloadDir::create(&places, &"a".repeat(32)).unwrap();
        let other = places.root().join("not-a-job");
        std::fs::create_dir_all(&other).unwrap();
        // Nothing is old enough yet.
        places.clean_leftovers(LEFTOVER_AGE);
        assert!(old.path().exists());
        places.clean_leftovers(Duration::ZERO);
        assert!(!old.path().exists());
        assert!(other.exists(), "only job folders are removed");
        drop(old);
        let _ = std::fs::remove_dir_all(&places.base);
    }

    #[test]
    fn four_times_the_file_and_a_margin_must_be_free() {
        let mib = 1024 * 1024;
        assert_eq!(needed(Some(10 * mib)), 140 * mib);
        assert_eq!(needed(None), 4 * ASSET_LIMIT + MARGIN);
        assert!(enough("NeuroWatch Motion", Some(140 * mib), 140 * mib).is_ok());
        let short = enough("NeuroWatch Motion", Some(139 * mib), 140 * mib).unwrap_err();
        assert_eq!(short.code, DISK_FULL);
        assert!(short.message.contains("140 MiB"), "{}", short.message);
        // Unknown: the download goes ahead.
        assert!(enough("NeuroWatch Motion", None, 140 * mib).is_ok());
        assert!(disk_full(&io::Error::from(io::ErrorKind::StorageFull)));
        assert!(!disk_full(&io::Error::from(
            io::ErrorKind::PermissionDenied
        )));
        assert!(free_space(&std::env::temp_dir().join("not/made/yet")).is_some());
    }
}
