//! Recording storage failover: a second folder recording continues in while a
//! recording location cannot be used.
//!
//! Off unless `recording.failover_path` is set; then nothing here runs and the
//! recorder behaves as before. With it set, each recording location (the
//! recording folder, a camera's own folder) is judged every
//! [`crate::storage_guard::RECHECK`] and whenever a recording starts. A
//! location cannot be used when:
//! - the storage guard says it is missing (its marker is gone or different, an
//!   unmounted mount point, not answering): an unmounted drive's empty mount
//!   point never counts as usable;
//! - a small test file ([`WRITE_TEST_PREFIX`]) cannot be written in it;
//! - its drive has less free space than [`free_floor`].
//!
//! Its cameras then record to `<failover>/<camera>/<day>/` (when the failover
//! folder passes the same tests), and go back once the location has passed
//! every check for [`RETURN_AFTER`] in a row (a full drive: with twice the
//! floor free), so a location at the edge does not make recording flap.
//! Nothing is moved or deleted between the folders; the index, cleanup and
//! the archive read both.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use crate::storage_guard::{Readiness, StorageGuard};

/// A failed-over location goes back after passing every check this long.
pub const RETURN_AFTER: Duration = Duration::from_secs(120);
/// The start of the name of the file written (and removed) to see whether a
/// location can be written; a random part follows, so a file already in the
/// folder is never overwritten or removed.
pub const WRITE_TEST_PREFIX: &str = ".neurowatch-write-test";
const MIB: u64 = 1024 * 1024;
const FLOOR_MIN: u64 = 256 * MIB;
const FLOOR_MAX: u64 = 1024 * MIB;

/// Less free space than this on a drive of `total` bytes cannot be recorded
/// to: 2 % of the drive, at least 256 MiB, at most 1 GiB. Cleanup (the disk
/// threshold, 90 % by default) normally keeps far more free.
pub fn free_floor(total: u64) -> u64 {
    (total / 50).clamp(FLOOR_MIN, FLOOR_MAX)
}

/// Whether a location can be recorded to, from what was found: the guard's
/// `present`, the write test, the drive's `(total, available)` bytes. A
/// location that is `failed_over` needs twice the free-space floor.
pub fn judge(
    present: &Readiness,
    writable: Result<(), String>,
    space: Option<(u64, u64)>,
    failed_over: bool,
) -> Result<(), String> {
    if let Readiness::Missing(reason) = present {
        return Err(reason.clone());
    }
    writable?;
    if let Some((total, available)) = space {
        let floor = free_floor(total) * if failed_over { 2 } else { 1 };
        if available < floor {
            return Err(format!("its drive is full ({} MB free)", available / MIB));
        }
    }
    Ok(())
}

/// Write and remove a new test file ([`WRITE_TEST_PREFIX`]) in `root`; its
/// drive's space. A folder that does not exist yet is not tested: the guard
/// has passed it, so it was never recorded to and its first recording
/// creates it.
pub(crate) fn write_test(root: &Path) -> Result<Option<(u64, u64)>, String> {
    if !root.is_dir() {
        return Ok(None);
    }
    crate::storage_drives::write_probe(root, WRITE_TEST_PREFIX)
        .map_err(|error| format!("a test file cannot be written there: {error}"))?;
    Ok(crate::storage_drives::space(&root.to_string_lossy()))
}

/// Judge `root` (blocking, at most [`crate::storage_guard::CHECK_TIMEOUT`]),
/// given the guard's result for it.
pub fn probe(
    root: &Path,
    present: &Readiness,
    failed_over: bool,
    guard: &StorageGuard,
) -> Result<(), String> {
    if !present.is_ready() {
        return judge(present, Ok(()), None, failed_over);
    }
    match crate::storage_guard::bounded_run(root, guard, write_test) {
        Ok(space) => judge(present, Ok(()), space, failed_over),
        Err(reason) => judge(present, Err(reason), None, failed_over),
    }
}

/// What the periodic check judges: the failover folder and each recording
/// location, with whether it is failed over now.
#[derive(Debug, Clone)]
pub struct Plan {
    pub failover: PathBuf,
    pub locations: Vec<(PathBuf, bool)>,
}

/// What the periodic check found.
#[derive(Debug, Clone)]
pub struct Judged {
    pub failover: Result<(), String>,
    pub locations: Vec<(PathBuf, Result<(), String>)>,
}

/// What to judge now, when a failover folder is configured: the failover
/// folder and every recording location (the recording folder, cameras' own).
pub fn plan(st: &crate::app_state::AppState) -> Option<Plan> {
    let failover = st.failover_root()?;
    // With several recording drives (`recording::pool`) the failover folder
    // is for when none of them can be used: while another one can, the
    // recording folder has not failed over.
    let mut roots = if st.other_drive_usable(&st.global_storage_root()) {
        Vec::new()
    } else {
        vec![st.global_storage_root()]
    };
    for cam in &st.config.cameras {
        if crate::app_state::own_folder(cam).is_none() {
            continue;
        }
        let root = st.camera_storage_root(cam);
        if !roots.contains(&root) {
            roots.push(root);
        }
    }
    let locations = roots
        .into_iter()
        .map(|root| {
            let active = st.failover.is_active(&root);
            (root, active)
        })
        .collect();
    Some(Plan {
        failover,
        locations,
    })
}

impl Plan {
    /// Judge every location (blocking), given the guard's fresh results.
    pub fn judge(&self, present: &[(PathBuf, Readiness)], guard: &StorageGuard) -> Judged {
        let readiness = |root: &Path| {
            present
                .iter()
                .find(|(path, _)| path == root)
                .map_or(Readiness::Ready, |(_, readiness)| readiness.clone())
        };
        let failover = probe(&self.failover, &readiness(&self.failover), false, guard);
        let locations = self
            .locations
            .iter()
            .map(|(root, failed_over)| {
                (
                    root.clone(),
                    probe(root, &readiness(root), *failed_over, guard),
                )
            })
            .collect();
        Judged {
            failover,
            locations,
        }
    }
}

/// A location whose cameras record to the failover folder.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Active {
    /// Why the location cannot be used (the last reason found).
    pub reason: String,
    /// When it failed over (ms since the epoch).
    pub since_ms: i64,
    /// Since when it has passed every check, while it has.
    good_since: Option<Instant>,
}

/// A change of where a location's cameras record.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Switch {
    /// To the failover folder.
    Over,
    /// Back to the location itself.
    Back,
}

/// Which locations are failed over (`AppState::failover`).
#[derive(Debug, Default)]
pub struct Failover {
    active: BTreeMap<PathBuf, Active>,
    /// Why the failover folder itself cannot be used, after the last check.
    failover_problem: Option<String>,
}

impl Failover {
    pub fn is_active(&self, root: &Path) -> bool {
        self.active.contains_key(root)
    }

    /// The failed-over locations, with why and since when.
    pub fn active(&self) -> impl Iterator<Item = (&PathBuf, &Active)> {
        self.active.iter()
    }

    /// Why the failover folder could not be used at the last check.
    pub fn failover_problem(&self) -> Option<&str> {
        self.failover_problem.as_deref()
    }

    /// `root` could not be used when a recording started there and the
    /// failover folder could: fail it over now. Whether it was not already.
    pub fn activate(&mut self, root: &Path, reason: String, now_ms: i64) -> bool {
        if let Some(active) = self.active.get_mut(root) {
            active.reason = reason;
            active.good_since = None;
            return false;
        }
        self.active.insert(
            root.to_path_buf(),
            Active {
                reason,
                since_ms: now_ms,
                good_since: None,
            },
        );
        true
    }

    /// Record to `root` again; whether it was failed over.
    pub fn deactivate(&mut self, root: &Path) -> bool {
        self.active.remove(root).is_some()
    }

    /// Forget every failover (the setting changed); the locations that were.
    pub fn clear(&mut self) -> Vec<PathBuf> {
        self.failover_problem = None;
        std::mem::take(&mut self.active).into_keys().collect()
    }

    /// Apply one periodic check: `failover` is the failover folder's result.
    /// Returns the locations that switched, each with which way.
    pub fn observe(
        &mut self,
        judged: &Judged,
        now: Instant,
        now_ms: i64,
    ) -> Vec<(PathBuf, Switch)> {
        self.failover_problem = judged.failover.as_ref().err().cloned();
        let failover_ok = judged.failover.is_ok();
        // Locations no longer recorded to are forgotten.
        self.active
            .retain(|root, _| judged.locations.iter().any(|(path, _)| path == root));
        judged
            .locations
            .iter()
            .filter_map(|(root, result)| {
                self.step(root, result, failover_ok, now, now_ms)
                    .map(|switch| (root.clone(), switch))
            })
            .collect()
    }

    fn step(
        &mut self,
        root: &Path,
        result: &Result<(), String>,
        failover_ok: bool,
        now: Instant,
        now_ms: i64,
    ) -> Option<Switch> {
        match (self.active.get_mut(root), result) {
            (None, Ok(())) => None,
            (None, Err(reason)) => {
                // The failover folder cannot be used either: as without one.
                failover_ok.then(|| {
                    self.activate(root, reason.clone(), now_ms);
                    Switch::Over
                })
            }
            (Some(active), Err(reason)) => {
                active.reason = reason.clone();
                active.good_since = None;
                None
            }
            (Some(active), Ok(())) => {
                let since = *active.good_since.get_or_insert(now);
                // Back at once when the failover folder cannot be used:
                // waiting would only keep cameras from recording.
                (!failover_ok || now.saturating_duration_since(since) >= RETURN_AFTER).then(|| {
                    self.active.remove(root);
                    Switch::Back
                })
            }
        }
    }
}

/// `a` and `b` are the same folder, or one lies inside the other.
pub fn overlaps(a: &Path, b: &Path) -> bool {
    a.starts_with(b) || b.starts_with(a)
}

#[cfg(test)]
mod tests {
    use super::*;

    const GIB: u64 = 1024 * MIB;

    fn judged(failover: Result<(), String>, locations: &[(&str, Result<(), String>)]) -> Judged {
        Judged {
            failover,
            locations: locations
                .iter()
                .map(|(root, result)| (PathBuf::from(root), result.clone()))
                .collect(),
        }
    }

    #[test]
    fn the_free_space_floor_scales_with_the_drive() {
        assert_eq!(
            free_floor(8 * GIB),
            256 * MIB,
            "small drives: at least 256 MiB"
        );
        assert_eq!(free_floor(25 * GIB), 512 * MIB);
        assert_eq!(free_floor(4096 * GIB), GIB, "large drives: at most 1 GiB");
    }

    #[test]
    fn a_location_is_judged_on_presence_writing_and_space() {
        let ready = Readiness::Ready;
        assert!(judge(&ready, Ok(()), Some((100 * GIB, 50 * GIB)), false).is_ok());
        assert!(
            judge(&ready, Ok(()), None, false).is_ok(),
            "unmeasured space is not full"
        );
        let gone = Readiness::Missing("/rec is not mounted".into());
        assert_eq!(
            judge(&gone, Ok(()), Some((100 * GIB, 50 * GIB)), false),
            Err("/rec is not mounted".into())
        );
        assert_eq!(
            judge(&ready, Err("read-only".into()), None, false),
            Err("read-only".into())
        );
        let full = judge(&ready, Ok(()), Some((100 * GIB, 900 * MIB)), false);
        assert!(full.unwrap_err().contains("full (900 MB free)"));
        // Hysteresis: 1.5 GiB free is enough to stay, not enough to return.
        assert!(judge(&ready, Ok(()), Some((100 * GIB, 1536 * MIB)), false).is_ok());
        assert!(judge(&ready, Ok(()), Some((100 * GIB, 1536 * MIB)), true).is_err());
        assert!(judge(&ready, Ok(()), Some((100 * GIB, 2 * GIB)), true).is_ok());
    }

    #[test]
    fn a_location_that_fails_switches_over_and_back_only_after_a_steady_while() {
        let mut failover = Failover::default();
        let t0 = Instant::now();
        let bad = judged(Ok(()), &[("/rec", Err("read-only".into()))]);
        let good = judged(Ok(()), &[("/rec", Ok(()))]);
        assert!(failover.observe(&good, t0, 0).is_empty(), "nothing to do");
        assert_eq!(
            failover.observe(&bad, t0, 1_000),
            vec![(PathBuf::from("/rec"), Switch::Over)]
        );
        assert!(failover.is_active(Path::new("/rec")));
        let (_, active) = failover.active().next().unwrap();
        assert_eq!(
            (active.reason.as_str(), active.since_ms),
            ("read-only", 1_000)
        );
        assert!(failover
            .observe(&bad, t0 + Duration::from_secs(30), 2_000)
            .is_empty());

        // Good again, but not for long enough; a bad check starts it over.
        let t1 = t0 + Duration::from_secs(60);
        assert!(failover.observe(&good, t1, 0).is_empty());
        assert!(failover
            .observe(&good, t1 + Duration::from_secs(90), 0)
            .is_empty());
        assert!(failover
            .observe(&bad, t1 + Duration::from_secs(100), 0)
            .is_empty());
        let t2 = t1 + Duration::from_secs(130);
        assert!(failover.observe(&good, t2, 0).is_empty());
        assert!(failover
            .observe(&good, t2 + RETURN_AFTER - Duration::from_secs(1), 0)
            .is_empty());
        assert_eq!(
            failover.observe(&good, t2 + RETURN_AFTER, 0),
            vec![(PathBuf::from("/rec"), Switch::Back)]
        );
        assert!(!failover.is_active(Path::new("/rec")));
        // The since time of a new failover is the new one.
        failover.observe(&bad, t2 + RETURN_AFTER, 9_000);
        assert_eq!(failover.active().next().unwrap().1.since_ms, 9_000);
    }

    #[test]
    fn no_failover_while_the_failover_folder_cannot_be_used_and_back_at_once_when_it_fails() {
        let mut failover = Failover::default();
        let now = Instant::now();
        let both_bad = judged(Err("not mounted".into()), &[("/rec", Err("gone".into()))]);
        assert!(failover.observe(&both_bad, now, 0).is_empty());
        assert!(!failover.is_active(Path::new("/rec")));
        assert_eq!(failover.failover_problem(), Some("not mounted"));

        let over = judged(Ok(()), &[("/rec", Err("gone".into()))]);
        assert_eq!(failover.observe(&over, now, 0).len(), 1);
        assert_eq!(failover.failover_problem(), None);
        // Both fail: stay (nothing better to do; the cameras wait).
        assert!(failover.observe(&both_bad, now, 0).is_empty());
        assert!(failover.is_active(Path::new("/rec")));
        // The location is fine and the failover folder is not: back now.
        let back = judged(Err("not mounted".into()), &[("/rec", Ok(()))]);
        assert_eq!(
            failover.observe(&back, now, 0),
            vec![(PathBuf::from("/rec"), Switch::Back)]
        );
    }

    #[test]
    fn locations_no_longer_used_are_forgotten_and_clear_lists_what_was_active() {
        let mut failover = Failover::default();
        let now = Instant::now();
        failover.activate(Path::new("/old"), "gone".into(), 0);
        failover.activate(Path::new("/rec"), "gone".into(), 0);
        assert!(!failover.activate(Path::new("/rec"), "full".into(), 5));
        failover.observe(&judged(Ok(()), &[("/rec", Err("full".into()))]), now, 0);
        assert!(!failover.is_active(Path::new("/old")));
        assert_eq!(failover.active().next().unwrap().1.reason, "full");
        assert_eq!(failover.clear(), vec![PathBuf::from("/rec")]);
        assert!(failover.active().next().is_none());
    }

    #[test]
    fn the_probe_writes_a_test_file_and_leaves_nothing_behind() {
        let dir =
            std::env::temp_dir().join(format!("nw-failover-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&dir).unwrap();
        let guard = StorageGuard::default();
        assert_eq!(probe(&dir, &Readiness::Ready, false, &guard), Ok(()));
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 0, "nothing left");
        assert_eq!(
            probe(&dir.join("not-yet"), &Readiness::Ready, false, &guard),
            Ok(()),
            "a location not created yet is made by its first recording"
        );
        assert!(!dir.join("not-yet").exists());
        let missing = Readiness::Missing("gone".into());
        assert_eq!(
            probe(&dir, &missing, false, &guard),
            Err("gone".into()),
            "a missing location is not written to"
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o555)).unwrap();
            // Root writes into read-only folders: nothing to see then.
            let root_user = std::fs::File::create(dir.join("x")).is_ok();
            let refused = probe(&dir, &Readiness::Ready, false, &guard);
            std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();
            if !root_user {
                assert!(refused
                    .unwrap_err()
                    .starts_with("a test file cannot be written there"));
            }
        }
        std::fs::remove_dir_all(dir).unwrap();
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
    fn the_probe_leaves_a_file_with_the_old_test_name_alone() {
        let dir =
            std::env::temp_dir().join(format!("nw-failover-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join(WRITE_TEST_PREFIX), b"someone's file").unwrap();
        let guard = StorageGuard::default();
        for _ in 0..3 {
            assert_eq!(probe(&dir, &Readiness::Ready, false, &guard), Ok(()));
            assert!(write_test(&dir).unwrap().is_some(), "the drive's space");
        }
        assert_eq!(
            std::fs::read(dir.join(WRITE_TEST_PREFIX)).unwrap(),
            b"someone's file"
        );
        assert_eq!(names_in(&dir), [WRITE_TEST_PREFIX]);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn the_probe_never_writes_through_or_removes_a_link_at_the_old_test_name() {
        let base =
            std::env::temp_dir().join(format!("nw-failover-{}", uuid::Uuid::new_v4().simple()));
        let (dir, elsewhere) = (base.join("rec"), base.join("elsewhere"));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::create_dir_all(&elsewhere).unwrap();
        let target = elsewhere.join("important");
        std::fs::write(&target, b"keep me").unwrap();
        let guard = StorageGuard::default();

        std::os::unix::fs::symlink(&target, dir.join(WRITE_TEST_PREFIX)).unwrap();
        assert_eq!(probe(&dir, &Readiness::Ready, false, &guard), Ok(()));
        assert_eq!(std::fs::read(&target).unwrap(), b"keep me");
        assert_eq!(
            std::fs::read_link(dir.join(WRITE_TEST_PREFIX)).unwrap(),
            target
        );
        assert_eq!(names_in(&dir), [WRITE_TEST_PREFIX]);

        // A dangling link is not created through either.
        std::fs::remove_file(dir.join(WRITE_TEST_PREFIX)).unwrap();
        let nowhere = elsewhere.join("not-there");
        std::os::unix::fs::symlink(&nowhere, dir.join(WRITE_TEST_PREFIX)).unwrap();
        assert_eq!(probe(&dir, &Readiness::Ready, false, &guard), Ok(()));
        assert!(!nowhere.exists());
        assert_eq!(
            std::fs::read_link(dir.join(WRITE_TEST_PREFIX)).unwrap(),
            nowhere
        );
        assert_eq!(names_in(&dir), [WRITE_TEST_PREFIX]);
        assert_eq!(names_in(&elsewhere), ["important"]);
        std::fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn overlap_is_either_way() {
        assert!(overlaps(Path::new("/rec"), Path::new("/rec/spare")));
        assert!(overlaps(Path::new("/rec/spare"), Path::new("/rec")));
        assert!(overlaps(Path::new("/rec"), Path::new("/rec")));
        assert!(!overlaps(Path::new("/rec"), Path::new("/recordings")));
    }
}
