//! Several recording drives: the recording folder (`recording.storage_path`)
//! and `recording.extra_storage_paths` form one pool, and cameras that record
//! to the recording folder (every camera without a folder of its own) are
//! spread over it.
//!
//! With one drive (no extra paths) nothing here changes anything: every
//! camera records to the recording folder as before.
//!
//! **Placement.** Each pool camera is placed on one drive ([`plan`]): the
//! busiest cameras first, each on the drive with the lowest
//! *(footage on it + what is placed there now) ÷ (the space recordings may
//! use on it)*, so drives fill equally relative to their size (two 1 TB
//! drives equally, a 2 TB one twice as fast as a 1 TB one) and then keep
//! footage back to about the same date. Footage of the last [`RECENT_DAYS`]
//! counts twice: once every drive is full to the threshold they all look the
//! same, and only who was written to lately tells whose turn it is. A drive
//! that also holds other files gets proportionally less. The plan is made again when the
//! local date changes, when a drive is added, removed, missing, back or full,
//! and for a camera without a place.
//!
//! **No gap.** A running recording follows a new place at its next segment:
//! the segment writer asks [`Placement::redirect`] where each new file goes
//! (splitmuxsink's `format-location`), and only switches to a drive whose
//! marker is there. A recording is restarted only when its drive goes
//! missing (as with one drive), and then starts on another drive of the pool.
//!
//! Every pool drive has its own marker, readiness check, cleanup (the disk
//! threshold) and "storage missing" event; the index, playback and export
//! read every drive (rows hold the full path of each file).

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use crate::recording::failover::free_floor;

/// Footage written to a drive this recently counts towards its share.
pub const RECENT_DAYS: i64 = 7;
/// A camera with no footage yet is expected to write this much a day.
const DEFAULT_BYTES_PER_DAY: u64 = 1 << 30;

/// One pool drive as the periodic check found it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Drive {
    pub root: PathBuf,
    /// Its marker is there and it answers (`crate::storage_guard`).
    pub ready: bool,
    /// It is there, but a test file could not be written (it turned
    /// read-only, or fails).
    pub problem: Option<String>,
    /// It could not be used and works again, not yet for
    /// `recording::failover::RETURN_AFTER`: used only if no other drive can be.
    pub settling: bool,
    /// The drive's `(total, available)` bytes, when they could be read.
    pub space: Option<(u64, u64)>,
    /// Bytes of NeuroWatch recordings indexed on it.
    pub recorded_bytes: u64,
    /// Bytes of recordings that started on it in the last [`RECENT_DAYS`].
    pub recent_bytes: u64,
}

impl Drive {
    /// Too full to be given cameras: less free than twice the floor below
    /// which nothing is recorded (`recording::failover::free_floor`).
    pub fn full(&self) -> bool {
        self.space
            .is_some_and(|(total, available)| available < free_floor(total).saturating_mul(2))
    }

    /// Whether it can be recorded to.
    pub fn usable(&self) -> bool {
        self.ready && self.problem.is_none() && !self.full()
    }

    /// The bytes recordings may use on it: up to the disk threshold (or, with
    /// the threshold off, all but the free-space floor), less what other
    /// files use. `None` when its size is unknown.
    pub fn capacity(&self, threshold_percent: u8) -> Option<u64> {
        let (total, available) = self.space?;
        let limit = if threshold_percent == 0 {
            total.saturating_sub(free_floor(total))
        } else {
            total / 100 * u64::from(threshold_percent)
        };
        let used = total.saturating_sub(available);
        let others = used.saturating_sub(self.recorded_bytes);
        Some(limit.saturating_sub(others))
    }
}

/// The drives cameras are placed on: the usable ones that are not settling,
/// or the settling ones when there is no other.
pub fn candidates(drives: &[Drive]) -> Vec<&Drive> {
    let usable: Vec<&Drive> = drives.iter().filter(|drive| drive.usable()).collect();
    if usable.iter().any(|drive| !drive.settling) {
        usable.into_iter().filter(|drive| !drive.settling).collect()
    } else {
        usable
    }
}

/// Where each camera records: `cameras` are `(id, bytes a day)` (`None`: no
/// footage yet), `current` where each records now. Cameras go on usable
/// drives only; with none usable the plan is empty (the recording folder and
/// its failover decide, as with one drive).
pub fn plan(
    drives: &[Drive],
    threshold_percent: u8,
    cameras: &[(String, Option<u64>)],
    current: &HashMap<String, PathBuf>,
) -> BTreeMap<String, PathBuf> {
    let usable = candidates(drives);
    if usable.is_empty() {
        return BTreeMap::new();
    }
    struct Slot<'a> {
        root: &'a PathBuf,
        capacity: u128,
        load: u128,
    }
    let mut slots: Vec<Slot> = usable
        .iter()
        .map(|drive| Slot {
            root: &drive.root,
            // A drive of unknown size, or with no room left under the
            // threshold, counts as small rather than not at all.
            capacity: u128::from(drive.capacity(threshold_percent).unwrap_or(0).max(1 << 30)),
            load: u128::from(drive.recorded_bytes) + u128::from(drive.recent_bytes),
        })
        .collect();
    let known: Vec<u64> = cameras.iter().filter_map(|(_, rate)| *rate).collect();
    let fallback = if known.is_empty() {
        DEFAULT_BYTES_PER_DAY
    } else {
        known.iter().sum::<u64>() / known.len() as u64
    };
    let mut order: Vec<(&str, u64)> = cameras
        .iter()
        .map(|(id, rate)| (id.as_str(), rate.unwrap_or(fallback)))
        .collect();
    order.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(b.0)));
    let mut placed = BTreeMap::new();
    for (id, rate) in order {
        let rate = u128::from(rate);
        let here = current.get(id);
        // The lowest (load + rate) / capacity, compared without division;
        // of equals the drive it is on, then the first.
        let best = slots.iter_mut().reduce(|chosen, slot| {
            let candidate = (slot.load + rate) * chosen.capacity;
            let incumbent = (chosen.load + rate) * slot.capacity;
            if candidate < incumbent || (candidate == incumbent && here == Some(slot.root)) {
                slot
            } else {
                chosen
            }
        });
        if let Some(slot) = best {
            slot.load += rate;
            placed.insert(id.to_owned(), slot.root.clone());
        }
    }
    placed
}

/// The drive `path` lies on among `pool`: the deepest one containing it.
pub fn root_of<'a>(pool: &'a [PathBuf], path: &Path) -> Option<&'a PathBuf> {
    pool.iter()
        .filter(|root| path.starts_with(root))
        .max_by_key(|root| root.components().count())
}

#[derive(Debug, Default)]
struct Inner {
    /// Every pool drive, the recording folder first.
    pool: Vec<PathBuf>,
    /// Where each camera should record.
    assigned: HashMap<String, PathBuf>,
    /// Where each camera's segment writer last put a file (pool drives only).
    writing: HashMap<String, PathBuf>,
}

/// The current plan, shared with the segment writers (their
/// `format-location` runs on a streaming thread: it only takes this lock and
/// checks for a marker file).
#[derive(Debug, Default)]
pub struct Placement {
    inner: Mutex<Inner>,
}

impl Placement {
    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// The pool drives, the recording folder first.
    pub fn pool(&self) -> Vec<PathBuf> {
        self.lock().pool.clone()
    }

    /// Set the pool (its drives changed); places on drives no longer in it
    /// are forgotten.
    pub fn set_pool(&self, pool: Vec<PathBuf>) {
        let mut inner = self.lock();
        inner.assigned.retain(|_, root| pool.contains(root));
        inner.writing.retain(|_, root| pool.contains(root));
        inner.pool = pool;
    }

    /// Where `camera` should record now.
    pub fn assigned(&self, camera: &str) -> Option<PathBuf> {
        self.lock().assigned.get(camera).cloned()
    }

    /// Every camera's place.
    pub fn assignments(&self) -> HashMap<String, PathBuf> {
        self.lock().assigned.clone()
    }

    /// Place `camera` on `root` (a pool drive).
    pub fn assign(&self, camera: &str, root: &Path) {
        let mut inner = self.lock();
        if inner.pool.iter().any(|drive| drive == root) {
            inner.assigned.insert(camera.to_owned(), root.to_path_buf());
        }
    }

    /// Replace the plan; cameras not in it keep no place.
    pub fn set_plan(&self, plan: BTreeMap<String, PathBuf>) {
        let mut inner = self.lock();
        let pool = inner.pool.clone();
        inner.assigned = plan
            .into_iter()
            .filter(|(_, root)| pool.contains(root))
            .collect();
    }

    /// The pool drive `camera`'s segment writer last wrote to.
    pub fn writing(&self, camera: &str) -> Option<PathBuf> {
        self.lock().writing.get(camera).cloned()
    }

    /// `camera`'s recording (re)starts in `dir`: it writes there until its
    /// writer says otherwise.
    pub fn started(&self, camera: &str, dir: Option<&Path>) {
        let mut inner = self.lock();
        let root = dir.and_then(|dir| root_of(&inner.pool, dir).cloned());
        match root {
            Some(root) => inner.writing.insert(camera.to_owned(), root),
            None => inner.writing.remove(camera),
        };
    }

    /// Forget `camera` (removed).
    pub fn forget(&self, camera: &str) {
        let mut inner = self.lock();
        inner.assigned.remove(camera);
        inner.writing.remove(camera);
    }

    /// Where `camera`'s next segment goes, given the `path` its run would
    /// use: on its assigned drive when the run records on another pool drive
    /// and the assigned one has its marker (an unmounted drive's empty mount
    /// point never does). `None`: `path` as it is.
    pub fn redirect(&self, camera: &str, path: &Path) -> Option<PathBuf> {
        self.redirect_when(camera, path, |to| {
            to.join(crate::storage_guard::MARKER_FILE).is_file()
        })
    }

    /// [`Self::redirect`] with its look at the drive. The lock is not held
    /// meanwhile: on a network drive that hangs the look may never return,
    /// and the other cameras' writers and the recorder must not wait for it.
    /// The camera counts as writing there from before it, so the storage
    /// guard finding that drive not responding restarts this camera too.
    fn redirect_when(
        &self,
        camera: &str,
        path: &Path,
        is_there: impl FnOnce(&Path) -> bool,
    ) -> Option<PathBuf> {
        let (from, to) = {
            let mut inner = self.lock();
            let from = root_of(&inner.pool, path)?.clone();
            let to = inner.assigned.get(camera).cloned().unwrap_or_default();
            if to.as_os_str().is_empty() || to == from {
                inner.writing.insert(camera.to_owned(), from);
                return None;
            }
            inner.writing.insert(camera.to_owned(), to.clone());
            (from, to)
        };
        if !is_there(&to) {
            self.lock().writing.insert(camera.to_owned(), from);
            return None;
        }
        Some(to.join(path.strip_prefix(&from).ok()?))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const GB: u64 = 1 << 30;
    const TB: u64 = 1000 * GB;

    fn drive(name: &str, total: u64, available: u64, recent: u64) -> Drive {
        Drive {
            root: PathBuf::from(name),
            ready: true,
            problem: None,
            settling: false,
            space: Some((total, available)),
            recorded_bytes: total - available,
            recent_bytes: recent,
        }
    }

    fn cams(rates: &[(&str, u64)]) -> Vec<(String, Option<u64>)> {
        rates
            .iter()
            .map(|(id, rate)| ((*id).to_owned(), Some(*rate)))
            .collect()
    }

    fn per_drive(plan: &BTreeMap<String, PathBuf>, rates: &[(&str, u64)]) -> BTreeMap<String, u64> {
        let mut load = BTreeMap::new();
        for (id, rate) in rates {
            let root = plan[*id].to_string_lossy().into_owned();
            *load.entry(root).or_insert(0) += rate;
        }
        load
    }

    #[test]
    fn two_equal_drives_get_equal_shares() {
        let drives = [drive("/a", TB, TB, 0), drive("/b", TB, TB, 0)];
        let rates = [
            ("c1", 40 * GB),
            ("c2", 40 * GB),
            ("c3", 20 * GB),
            ("c4", 20 * GB),
        ];
        let plan = plan(&drives, 90, &cams(&rates), &HashMap::new());
        let load = per_drive(&plan, &rates);
        assert_eq!(load["/a"], 60 * GB);
        assert_eq!(load["/b"], 60 * GB);
    }

    #[test]
    fn a_bigger_drive_gets_a_bigger_share() {
        let drives = [drive("/big", 2 * TB, 2 * TB, 0), drive("/small", TB, TB, 0)];
        let rates: Vec<(String, u64)> = (0..9).map(|i| (format!("c{i}"), 10 * GB)).collect();
        let rates: Vec<(&str, u64)> = rates.iter().map(|(id, r)| (id.as_str(), *r)).collect();
        let plan = plan(&drives, 90, &cams(&rates), &HashMap::new());
        let load = per_drive(&plan, &rates);
        assert_eq!(load["/big"], 60 * GB);
        assert_eq!(load["/small"], 30 * GB);
    }

    #[test]
    fn one_camera_alternates_between_drives_day_by_day() {
        let rates = [("cam", 40 * GB)];
        let mut written = [0u64, 0u64];
        let mut current = HashMap::new();
        let mut days = Vec::new();
        for _ in 0..6 {
            let drives = [
                drive("/a", TB, TB - written[0], written[0]),
                drive("/b", TB, TB - written[1], written[1]),
            ];
            let plan = plan(&drives, 90, &cams(&rates), &current);
            let root = plan["cam"].clone();
            let index = usize::from(root == Path::new("/b"));
            written[index] += 40 * GB;
            days.push(index);
            current.insert("cam".to_owned(), root);
        }
        let on_a = days.iter().filter(|d| **d == 0).count();
        assert_eq!(on_a, 3, "{days:?}");
    }

    #[test]
    fn a_new_empty_drive_takes_cameras_until_it_catches_up() {
        // /a has written a week of footage; /b was just added.
        let drives = [drive("/a", TB, 100 * GB, 400 * GB), drive("/b", TB, TB, 0)];
        let rates = [("c1", 30 * GB), ("c2", 30 * GB), ("c3", 30 * GB)];
        let plan = plan(&drives, 90, &cams(&rates), &HashMap::new());
        assert!(plan.values().all(|root| root == Path::new("/b")));
    }

    #[test]
    fn missing_and_full_drives_get_no_cameras() {
        let mut gone = drive("/gone", TB, TB, 0);
        gone.ready = false;
        let full = drive("/full", TB, GB, 0);
        let ok = drive("/ok", TB, TB / 2, 300 * GB);
        let rates = [("c1", 10 * GB), ("c2", 10 * GB)];
        let plan = plan(&[gone, full, ok], 90, &cams(&rates), &HashMap::new());
        assert!(plan.values().all(|root| root == Path::new("/ok")));
        let nothing = plan_with_no_usable_drive();
        assert!(nothing.is_empty());
    }

    #[test]
    fn a_read_only_drive_gets_none_and_a_returning_one_only_if_alone() {
        let mut read_only = drive("/ro", TB, TB, 0);
        read_only.problem = Some("read-only".into());
        let mut back = drive("/back", TB, TB, 0);
        back.settling = true;
        let ok = drive("/ok", TB, TB / 2, 0);
        let cameras = cams(&[("c1", 10 * GB)]);
        let with_other = [read_only.clone(), back.clone(), ok];
        assert_eq!(
            plan(&with_other, 90, &cameras, &HashMap::new())["c1"],
            PathBuf::from("/ok")
        );
        assert_eq!(
            plan(&[read_only, back], 90, &cameras, &HashMap::new())["c1"],
            PathBuf::from("/back")
        );
    }

    #[test]
    fn full_drives_take_turns_so_none_is_left_with_old_footage() {
        // Both at the threshold: footage on each stays the same from now on.
        let mut recent = [0u64, 0u64];
        let mut current = HashMap::new();
        for _ in 0..6 {
            let drives = [
                drive("/a", TB, 100 * GB, recent[0]),
                drive("/b", TB, 100 * GB, recent[1]),
            ];
            let root = plan(&drives, 90, &cams(&[("cam", 40 * GB)]), &current)["cam"].clone();
            recent[usize::from(root == Path::new("/b"))] += 40 * GB;
            current.insert("cam".to_owned(), root);
        }
        assert_eq!(recent, [120 * GB, 120 * GB]);
    }

    fn plan_with_no_usable_drive() -> BTreeMap<String, PathBuf> {
        let mut gone = drive("/gone", TB, TB, 0);
        gone.ready = false;
        plan(&[gone], 90, &cams(&[("c1", GB)]), &HashMap::new())
    }

    #[test]
    fn other_files_on_a_drive_leave_it_less_room() {
        // /shared holds 500 GB of other files: its room under 90 % is 400 GB.
        let mut shared = drive("/shared", TB, TB - 500 * GB, 0);
        shared.recorded_bytes = 0;
        assert_eq!(shared.capacity(90), Some(900 * GB - 500 * GB));
        let empty = drive("/empty", TB, TB, 0);
        let rates: Vec<(String, u64)> = (0..13).map(|i| (format!("c{i}"), 10 * GB)).collect();
        let rates: Vec<(&str, u64)> = rates.iter().map(|(id, r)| (id.as_str(), *r)).collect();
        let plan = plan(&[shared, empty], 90, &cams(&rates), &HashMap::new());
        let load = per_drive(&plan, &rates);
        assert_eq!(load["/empty"], 90 * GB);
        assert_eq!(load["/shared"], 40 * GB);
    }

    #[test]
    fn cameras_without_footage_count_as_the_average_camera() {
        let drives = [drive("/a", TB, TB, 0), drive("/b", TB, TB, 0)];
        let cameras = vec![
            ("big".to_owned(), Some(60 * GB)),
            ("new1".to_owned(), None),
            ("small".to_owned(), Some(20 * GB)),
            ("new2".to_owned(), None),
        ];
        let plan = plan(&drives, 90, &cameras, &HashMap::new());
        // The new ones count 40 GB each (the average): 60 + 20 on one drive,
        // 40 + 40 on the other.
        let rates = [
            ("big", 60 * GB),
            ("new1", 40 * GB),
            ("small", 20 * GB),
            ("new2", 40 * GB),
        ];
        let load = per_drive(&plan, &rates);
        assert!(load.values().all(|bytes| *bytes == 80 * GB), "{load:?}");
        assert_eq!(plan["big"], plan["small"]);
    }

    #[test]
    fn equal_choices_keep_a_camera_where_it_is() {
        let drives = [drive("/a", TB, TB, 0), drive("/b", TB, TB, 0)];
        let current = HashMap::from([("cam".to_owned(), PathBuf::from("/b"))]);
        let plan = plan(&drives, 90, &cams(&[("cam", GB)]), &current);
        assert_eq!(plan["cam"], PathBuf::from("/b"));
    }

    fn temp(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "nw-pool-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn a_running_recording_moves_only_to_a_drive_whose_marker_is_there() {
        let base = temp("redirect");
        let (a, b) = (base.join("a"), base.join("b"));
        std::fs::create_dir_all(&a).unwrap();
        std::fs::create_dir_all(&b).unwrap();
        let placement = Placement::default();
        placement.set_pool(vec![a.clone(), b.clone()]);
        let path = a.join("cam/2026-12-21/cam_1_0_00003.mkv");
        // Placed where it records: unchanged.
        placement.assign("cam", &a);
        assert_eq!(placement.redirect("cam", &path), None);
        assert_eq!(placement.writing("cam"), Some(a.clone()));
        // Placed on /b, whose marker is not there (an empty mount point): unchanged.
        placement.assign("cam", &b);
        assert_eq!(placement.redirect("cam", &path), None);
        assert_eq!(placement.writing("cam"), Some(a.clone()));
        // Marker there: the next file goes to /b, in the same relative folder.
        std::fs::write(b.join(crate::storage_guard::MARKER_FILE), "id").unwrap();
        assert_eq!(
            placement.redirect("cam", &path),
            Some(b.join("cam/2026-12-21/cam_1_0_00003.mkv"))
        );
        assert_eq!(placement.writing("cam"), Some(b.clone()));
        // A path outside the pool (a camera's own folder, the failover folder).
        assert_eq!(
            placement.redirect("cam", Path::new("/elsewhere/cam/x.mkv")),
            None
        );
        // A drive leaving the pool takes its places with it.
        placement.set_pool(vec![a.clone()]);
        assert_eq!(placement.assigned("cam"), None);
        assert_eq!(placement.writing("cam"), None);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn the_deepest_pool_drive_contains_a_path() {
        let pool = vec![PathBuf::from("/mnt"), PathBuf::from("/mnt/disk2")];
        assert_eq!(
            root_of(&pool, Path::new("/mnt/disk2/cam/x.mkv")),
            Some(&PathBuf::from("/mnt/disk2"))
        );
        assert_eq!(
            root_of(&pool, Path::new("/mnt/cam/x.mkv")),
            Some(&PathBuf::from("/mnt"))
        );
        assert_eq!(root_of(&pool, Path::new("/srv/cam/x.mkv")), None);
    }

    /// A network drive that hangs must hold up only the camera moving there.
    #[test]
    fn a_drive_that_hangs_holds_up_no_other_camera() {
        let placement = Placement::default();
        placement.set_pool(vec!["/a".into(), "/b".into()]);
        placement.assign("moving", Path::new("/b"));
        let path = Path::new("/a/moving/2026-12-21/1.mkv");
        let moved = placement.redirect_when("moving", path, |to| {
            assert_eq!(to, Path::new("/b"));
            assert!(placement.inner.try_lock().is_ok(), "the lock is held");
            // The guard, finding /b not responding, must restart this camera.
            assert_eq!(placement.writing("moving"), Some("/b".into()));
            true
        });
        assert_eq!(moved, Some("/b/moving/2026-12-21/1.mkv".into()));
        // Not there: the run's own drive, and it counts as that.
        assert_eq!(placement.redirect_when("moving", path, |_| false), None);
        assert_eq!(placement.writing("moving"), Some("/a".into()));
    }
}
