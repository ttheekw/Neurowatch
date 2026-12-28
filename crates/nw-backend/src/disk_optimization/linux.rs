//! Linux disk maintenance: what runs, what is scheduled, and whether it
//! reaches a recording drive. Pure: the readings come from
//! `super::linux_probe` (or tests), so every rule here is tested on any
//! system.
//!
//! **Running** (one warning, the recorder's `recording_warning` event):
//! `e4defrag`, `xfs_fsr`, `xfs_scrub`, a `btrfs` balance, scrub or
//! defragmentation, `fstrim` and `updatedb` (from `/proc`), a software RAID
//! resync, rebuild, check or reshape (`/proc/mdstat`) and a ZFS scrub or
//! resilver (`zpool status`). `fstrim` and `updatedb` usually take seconds:
//! they count only when seen on [`LIGHT_ROUNDS`] rounds in a row, so only
//! long runs (the ones that hold recording up) are told.
//!
//! **Scheduled** (a note on the System Health page): the systemd timers of
//! those jobs (`systemctl list-timers`).
//!
//! **Reaching a recording drive:** each recording location's filesystem
//! (`/proc/self/mountinfo`), the block devices under it and whether its disk
//! spins (`/sys/dev/block`), and whether `updatedb` indexes it
//! (`/etc/updatedb.conf`). A RAID job counts only for an array under a
//! recording drive, a ZFS job only for its pool, a defragmenter only for its
//! filesystem type (and the paths it was given), `fstrim` only for drives
//! that are not spinning disks, `updatedb` only for folders it indexes. A
//! network share is reached by none. A location whose filesystem could not
//! be read counts as reached, and the text says the drive is not known.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Instant;

use super::{Drive, Level, Media, Status, CLEAR_ROUNDS, DRIVES_EVERY, FAILED_ROUNDS};
use super::{SCHEDULE_EVERY, SCHEDULE_RETRY};

/// `fstrim` and `updatedb` count after this many rounds in a row.
pub const LIGHT_ROUNDS: u32 = 2;

/// Why it matters, in the user's words (as on Windows).
pub const WHY: &str = "It can interrupt or slow continuous video recording: it keeps the disk \
     busy, so writing video has to wait its turn and can stall.";

/// Filesystems on another computer: no local maintenance reaches them.
const NETWORK_FS: [&str; 11] = [
    "nfs",
    "nfs4",
    "cifs",
    "smb3",
    "smbfs",
    "ceph",
    "glusterfs",
    "fuse.sshfs",
    "9p",
    "afs",
    "fuse.glusterfs",
];

/// Filesystems `fstrim` trims (it skips the rest, ZFS trims itself).
const TRIM_FS: [&str; 8] = [
    "ext2", "ext3", "ext4", "xfs", "btrfs", "f2fs", "vfat", "exfat",
];

/// A maintenance program, from its command line.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Program {
    E4defrag,
    XfsFsr,
    XfsScrub,
    BtrfsBalance,
    BtrfsScrub,
    BtrfsDefrag,
    Fstrim,
    Updatedb,
}

impl Program {
    fn rounds_needed(self) -> u32 {
        match self {
            Self::Fstrim | Self::Updatedb => LIGHT_ROUNDS,
            _ => 1,
        }
    }
}

/// A maintenance program seen running, with the paths or devices it was
/// given (none: all it applies to).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProcJob {
    pub program: Program,
    pub targets: Vec<String>,
}

/// What a software RAID array is doing (`/proc/mdstat`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum MdAction {
    Resync,
    Recovery,
    Check,
    Repair,
    Reshape,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MdActivity {
    /// `md0`.
    pub array: String,
    pub action: MdAction,
    /// Progress in tenths of a percent.
    pub done_tenths: Option<u32>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ZfsScanKind {
    Scrub,
    Resilver,
}

/// A ZFS pool scan in progress (`zpool status`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ZfsScan {
    pub pool: String,
    pub kind: ZfsScanKind,
    pub done_tenths: Option<u32>,
}

/// One job running now.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Job {
    Program(ProcJob),
    Md(MdActivity),
    Zfs(ZfsScan),
}

impl Job {
    /// Who it is across rounds (its progress left out).
    fn key(&self) -> String {
        match self {
            Self::Program(job) => format!("p:{:?}:{}", job.program, job.targets.join("\u{0}")),
            Self::Md(md) => format!("md:{}:{:?}", md.array, md.action),
            Self::Zfs(scan) => format!("zfs:{}:{:?}", scan.pool, scan.kind),
        }
    }

    fn rounds_needed(&self) -> u32 {
        match self {
            Self::Program(job) => job.program.rounds_needed(),
            Self::Md(_) | Self::Zfs(_) => 1,
        }
    }
}

/// A scheduled maintenance timer, by what it runs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TimerKind {
    Fstrim,
    Updatedb,
    Btrfs,
    XfsScrub,
    MdCheck,
    /// Its pool when the timer names one (`zfs-scrub-weekly@tank.timer`).
    ZfsScrub(Option<String>),
}

/// The unit name patterns asked of `systemctl list-timers`.
pub const TIMER_PATTERNS: [&str; 6] = [
    "fstrim.timer",
    "*updatedb*.timer",
    "btrfs-*.timer",
    "xfs_scrub_all.timer",
    "mdcheck_start.timer",
    "zfs-scrub*.timer",
];

/// What a timer unit runs, for the timers of interest.
pub fn timer_kind(unit: &str) -> Option<TimerKind> {
    let name = unit.strip_suffix(".timer")?;
    if name == "fstrim" {
        Some(TimerKind::Fstrim)
    } else if name.contains("updatedb") {
        Some(TimerKind::Updatedb)
    } else if ["btrfs-scrub", "btrfs-balance", "btrfs-defrag", "btrfs-trim"]
        .iter()
        .any(|job| name == *job || name.starts_with(&format!("{job}@")))
    {
        Some(TimerKind::Btrfs)
    } else if name == "xfs_scrub_all" {
        Some(TimerKind::XfsScrub)
    } else if name == "mdcheck_start" {
        Some(TimerKind::MdCheck)
    } else if name.starts_with("zfs-scrub") {
        let pool = name
            .split_once('@')
            .map(|(_, pool)| pool.to_owned())
            .filter(|pool| !pool.is_empty());
        Some(TimerKind::ZfsScrub(pool))
    } else {
        None
    }
}

/// The scheduled timers in `systemctl list-timers --all --no-legend`
/// output (`LC_ALL=C`): those of interest with a next run. A timer with no
/// next run (`n/a` or `-` first) is not scheduled.
pub fn parse_list_timers(text: &str) -> Vec<String> {
    let mut units: Vec<String> = Vec::new();
    for line in text.lines() {
        let mut words = line.split_whitespace();
        let Some(first) = words.next() else { continue };
        if first == "n/a" || first == "-" {
            continue;
        }
        let Some(unit) = line.split_whitespace().find(|w| w.ends_with(".timer")) else {
            continue;
        };
        if timer_kind(unit).is_some() && !units.iter().any(|u| u == unit) {
            units.push(unit.to_owned());
        }
    }
    units
}

/// `systemctl`'s answer. Not there, not booted with systemd, refused or
/// failed: not known (`None`).
pub fn timers_from_systemctl(code: Option<i32>, output: &[u8]) -> Option<Vec<String>> {
    if code != Some(0) {
        return None;
    }
    Some(parse_list_timers(&String::from_utf8_lossy(output)))
}

fn file_name(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or(path)
}

/// `word` abbreviates `full` (as `btrfs` accepts), at least `min` letters.
fn abbreviates(word: &str, full: &str, min: usize) -> bool {
    word.len() >= min && full.starts_with(word)
}

/// Absolute paths among `args`, skipping the values of `valued` options.
fn paths(args: &[String], valued: &[&str]) -> Vec<String> {
    let mut out = Vec::new();
    let mut skip = false;
    for arg in args {
        if skip {
            skip = false;
            continue;
        }
        if valued.contains(&arg.as_str()) {
            skip = true;
        } else if arg.starts_with('/') {
            out.push(arg.clone());
        }
    }
    out
}

/// A maintenance program from a process's `comm` and NUL-separated
/// `cmdline` (`/proc/<pid>/`). Kernel threads (no command line) and other
/// programs are `None`.
pub fn job_from_process(comm: &str, cmdline: &[u8]) -> Option<ProcJob> {
    let mut args: Vec<String> = cmdline
        .split(|b| *b == 0)
        .filter(|arg| !arg.is_empty())
        .map(|arg| String::from_utf8_lossy(arg).into_owned())
        .collect();
    // A shell running a script (`sh /usr/bin/updatedb`): the script decides.
    let shell = args
        .first()
        .is_some_and(|first| ["sh", "bash", "dash"].contains(&file_name(first)));
    if shell && args.get(1).is_some_and(|script| !script.starts_with('-')) {
        args.remove(0);
    }
    let first = args.first()?;
    let name = file_name(first);
    let comm = comm.trim();
    let is = |program: &str| name == program || comm == program;
    let rest = args.get(1..).unwrap_or_default();
    if is("e4defrag") {
        return Some(ProcJob {
            program: Program::E4defrag,
            targets: paths(rest, &[]),
        });
    }
    if is("xfs_fsr") {
        return Some(ProcJob {
            program: Program::XfsFsr,
            targets: paths(rest, &["-f", "-m", "-t", "-p"]),
        });
    }
    if is("xfs_scrub") {
        return Some(ProcJob {
            program: Program::XfsScrub,
            targets: paths(rest, &["-b", "-C", "-e", "-k"]),
        });
    }
    if is("fstrim") {
        let all = rest.iter().any(|arg| {
            ["-a", "--all", "-A", "--fstab", "-I", "--listed-in"].contains(&arg.as_str())
                || arg.starts_with("--listed-in=")
        });
        let targets = if all {
            Vec::new()
        } else {
            paths(
                rest,
                &["-o", "--offset", "-l", "--length", "-m", "--minimum"],
            )
        };
        return Some(ProcJob {
            program: Program::Fstrim,
            targets,
        });
    }
    // `updatedb.plocate` shows as `updatedb.plocat` in `comm`.
    if name.starts_with("updatedb") || comm.starts_with("updatedb") {
        let mut targets = Vec::new();
        let mut words = rest.iter();
        while let Some(arg) = words.next() {
            if arg == "-U" || arg == "--database-root" {
                targets.extend(words.next().cloned());
            } else if let Some(root) = arg.strip_prefix("--database-root=") {
                targets.push(root.to_owned());
            }
        }
        return Some(ProcJob {
            program: Program::Updatedb,
            targets,
        });
    }
    if name == "btrfs" {
        let words: Vec<&str> = rest
            .iter()
            .map(String::as_str)
            .filter(|w| !w.starts_with('-'))
            .collect();
        let (command, sub) = (words.first().copied()?, words.get(1).copied());
        let program = if abbreviates(command, "balance", 2) {
            // `start`/`resume`, or the old `btrfs balance <path>`; not
            // `status`, `pause` or `cancel`.
            match sub {
                Some(sub) if sub.starts_with('/') => Some(Program::BtrfsBalance),
                Some(sub) if abbreviates(sub, "start", 1) || abbreviates(sub, "resume", 1) => {
                    Some(Program::BtrfsBalance)
                }
                _ => None,
            }
        } else if abbreviates(command, "scrub", 2) {
            sub.filter(|sub| abbreviates(sub, "start", 1) || abbreviates(sub, "resume", 1))
                .map(|_| Program::BtrfsScrub)
        } else if abbreviates(command, "filesystem", 2) {
            sub.filter(|sub| abbreviates(sub, "defragment", 2))
                .map(|_| Program::BtrfsDefrag)
        } else {
            None
        }?;
        return Some(ProcJob {
            program,
            targets: paths(rest, &["-c", "-l", "-t", "-s"]),
        });
    }
    None
}

/// "8.5" (of "8.5%") in tenths: 85.
fn tenths(text: &str) -> Option<u32> {
    let text = text.trim().trim_end_matches('%');
    let (whole, part) = text.split_once('.').unwrap_or((text, "0"));
    let whole: u32 = whole.parse().ok()?;
    let first = part
        .chars()
        .next()
        .and_then(|c| c.to_digit(10))
        .unwrap_or(0);
    whole.checked_mul(10)?.checked_add(first)
}

/// What the arrays in `/proc/mdstat` are doing. Idle arrays and ones only
/// waiting (`resync=DELAYED`, `PENDING`) are left out. Not mdstat at all:
/// `None` (not known).
pub fn parse_mdstat(text: &str) -> Option<Vec<MdActivity>> {
    if !text.contains("Personalities") {
        return None;
    }
    let mut found: Vec<MdActivity> = Vec::new();
    let mut array: Option<String> = None;
    for line in text.lines() {
        if !line.starts_with(char::is_whitespace) {
            array = line
                .split_once(" : ")
                .map(|(name, _)| name.trim())
                .filter(|name| name.starts_with("md"))
                .map(str::to_owned);
            continue;
        }
        let Some(name) = &array else { continue };
        for (word, action) in [
            ("resync", MdAction::Resync),
            ("recovery", MdAction::Recovery),
            ("check", MdAction::Check),
            ("repair", MdAction::Repair),
            ("reshape", MdAction::Reshape),
        ] {
            // `  [=>....]  check =  8.5% (83099264/976630464) finish=…`
            let Some(at) = line.find(&format!("{word} =")) else {
                continue;
            };
            let after = line.get(at + word.len() + 2..).unwrap_or_default();
            let Some(percent) = after.split_whitespace().next() else {
                continue;
            };
            if !percent.ends_with('%') {
                continue;
            }
            if !found
                .iter()
                .any(|md| &md.array == name && md.action == action)
            {
                found.push(MdActivity {
                    array: name.clone(),
                    action,
                    done_tenths: tenths(percent),
                });
            }
        }
    }
    Some(found)
}

/// Scrubs and resilvers in progress in `zpool status` output (`LC_ALL=C`).
/// Output that is neither pools nor "no pools available": `None`.
pub fn parse_zpool_status(text: &str) -> Option<Vec<ZfsScan>> {
    if text.contains("no pools available") {
        return Some(Vec::new());
    }
    let mut pools = 0;
    let mut found: Vec<ZfsScan> = Vec::new();
    let mut pool: Option<String> = None;
    let mut scanning = false;
    for line in text.lines() {
        let line = line.trim();
        if let Some(name) = line.strip_prefix("pool:") {
            pools += 1;
            pool = Some(name.trim().to_owned()).filter(|name| !name.is_empty());
            scanning = false;
        } else if let Some(scan) = line.strip_prefix("scan:") {
            let scan = scan.trim();
            let kind = if scan.starts_with("scrub in progress") {
                Some(ZfsScanKind::Scrub)
            } else if scan.starts_with("resilver in progress") {
                Some(ZfsScanKind::Resilver)
            } else {
                None
            };
            scanning = false;
            if let (Some(kind), Some(name)) = (kind, &pool) {
                found.push(ZfsScan {
                    pool: name.clone(),
                    kind,
                    done_tenths: None,
                });
                scanning = true;
            }
        } else if line.starts_with("config:") {
            scanning = false;
        } else if scanning && line.contains("% done") {
            let percent = line
                .split(|c: char| c == ',' || c.is_whitespace())
                .find(|w| w.ends_with('%'));
            if let (Some(last), Some(percent)) = (found.last_mut(), percent) {
                last.done_tenths = tenths(percent);
            }
        }
    }
    (pools > 0).then_some(found)
}

/// One line of `/proc/self/mountinfo`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Mount {
    pub mount_point: PathBuf,
    pub fstype: String,
    pub source: String,
    /// The `major:minor` mountinfo gives (0 for btrfs and other
    /// filesystems without one device).
    pub device: (u32, u32),
}

/// `\040` and the other octal escapes of mountinfo.
fn unescape(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while let Some(&byte) = bytes.get(i) {
        if byte == b'\\' {
            let code = bytes
                .get(i + 1..i + 4)
                .and_then(|digits| std::str::from_utf8(digits).ok())
                .and_then(|digits| u8::from_str_radix(digits, 8).ok());
            if let Some(code) = code {
                out.push(code);
                i += 4;
                continue;
            }
        }
        out.push(byte);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// The mounts in `/proc/self/mountinfo`; malformed lines are skipped.
pub fn parse_mountinfo(text: &str) -> Vec<Mount> {
    text.lines()
        .filter_map(|line| {
            let (left, right) = line.split_once(" - ")?;
            let fields: Vec<&str> = left.split(' ').collect();
            let (major, minor) = fields.get(2)?.split_once(':')?;
            let mount_point = unescape(fields.get(4)?);
            let mut right = right.split(' ');
            let fstype = right.next()?.to_owned();
            let source = unescape(right.next()?);
            Some(Mount {
                mount_point: PathBuf::from(mount_point),
                fstype,
                source,
                device: (major.parse().ok()?, minor.parse().ok()?),
            })
        })
        .collect()
}

/// The mount `path` is on: the deepest mount point above it (the last
/// mounted when several share it).
pub fn mount_of<'a>(path: &Path, mounts: &'a [Mount]) -> Option<&'a Mount> {
    mounts
        .iter()
        .filter(|m| path.starts_with(&m.mount_point))
        .max_by_key(|m| m.mount_point.components().count())
        .and_then(|deepest| {
            mounts
                .iter()
                .rev()
                .find(|m| m.mount_point == deepest.mount_point)
        })
}

/// `major` and `minor` of a Linux `dev_t` (glibc's encoding).
pub fn split_dev(dev: u64) -> (u32, u32) {
    let major = ((dev >> 32) & 0xffff_f000) | ((dev >> 8) & 0x0000_0fff);
    let minor = ((dev >> 12) & 0xffff_ff00) | (dev & 0x0000_00ff);
    (major as u32, minor as u32)
}

/// What `updatedb` leaves out (`/etc/updatedb.conf`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct UpdatedbConf {
    pub prune_paths: Vec<PathBuf>,
    pub prune_fs: Vec<String>,
}

pub fn parse_updatedb_conf(text: &str) -> UpdatedbConf {
    let mut conf = UpdatedbConf::default();
    for line in text.lines() {
        let line = line.trim();
        if line.starts_with('#') {
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        let value = value.trim().trim_matches('"').trim_matches('\'');
        match key.trim() {
            "PRUNEPATHS" => {
                conf.prune_paths = value.split_whitespace().map(PathBuf::from).collect();
            }
            "PRUNEFS" => {
                conf.prune_fs = value
                    .split_whitespace()
                    .map(str::to_ascii_lowercase)
                    .collect();
            }
            _ => {}
        }
    }
    conf
}

/// Whether `updatedb` indexes `root` on a filesystem of `fstype`. Without
/// its settings file it indexes everything.
pub fn indexed(root: &Path, fstype: &str, conf: Option<&UpdatedbConf>) -> bool {
    let Some(conf) = conf else { return true };
    let fstype = fstype.to_ascii_lowercase();
    !conf.prune_fs.contains(&fstype) && !conf.prune_paths.iter().any(|p| root.starts_with(p))
}

/// A drive's kind from its filesystem and its disk's `queue/rotational`.
pub fn linux_media(fstype: &str, rotational: Option<&str>) -> Media {
    if NETWORK_FS.contains(&fstype) {
        return Media::Remote;
    }
    match rotational.map(str::trim) {
        Some("1") => Media::HardDisk,
        Some("0") => Media::SolidState,
        _ => Media::Unknown,
    }
}

/// A recording location's drive, as far as it could be read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LinuxDrive {
    pub root: PathBuf,
    /// `None`: its filesystem could not be read.
    pub mount_point: Option<PathBuf>,
    pub source: String,
    pub fstype: String,
    /// Block devices under it (`md0`, `dm-0`, `sda1`, `sda`), from sysfs.
    pub devices: Vec<String>,
    pub media: Media,
    /// `updatedb` indexes it.
    pub indexed: bool,
}

impl LinuxDrive {
    /// A location whose filesystem is not known.
    pub fn unknown(root: PathBuf) -> Self {
        Self {
            root,
            mount_point: None,
            source: String::new(),
            fstype: String::new(),
            devices: Vec::new(),
            media: Media::Unknown,
            indexed: true,
        }
    }

    fn shown(&self) -> String {
        if self.mount_point.is_none() {
            format!(
                "{} (could not tell which drive it is on)",
                self.root.display()
            )
        } else if self.source.is_empty() {
            self.root.display().to_string()
        } else {
            format!("{} on {}", self.root.display(), self.source)
        }
    }

    fn as_drive(&self) -> Drive {
        Drive {
            root: self.root.clone(),
            volume: self.shown(),
            media: self.media,
        }
    }

    fn pool(&self) -> Option<&str> {
        (self.fstype == "zfs").then(|| self.source.split('/').next().unwrap_or_default())
    }

    fn on_fs(&self, kinds: &[&str]) -> bool {
        kinds.contains(&self.fstype.as_str())
    }

    /// A target path or device of a job is on this drive's filesystem.
    fn holds(&self, target: &str, mounts: &[Mount]) -> bool {
        if target == self.source {
            return true;
        }
        match (&self.mount_point, mount_of(Path::new(target), mounts)) {
            (Some(own), Some(theirs)) => own == &theirs.mount_point,
            _ => false,
        }
    }
}

fn reaches(job: &Job, drive: &LinuxDrive, mounts: &[Mount]) -> bool {
    if drive.mount_point.is_none() {
        return true;
    }
    if drive.media == Media::Remote {
        return false;
    }
    let given =
        |targets: &[String]| targets.is_empty() || targets.iter().any(|t| drive.holds(t, mounts));
    match job {
        Job::Program(job) => match job.program {
            Program::Fstrim => {
                drive.on_fs(&TRIM_FS) && drive.media != Media::HardDisk && given(&job.targets)
            }
            Program::Updatedb => {
                drive.indexed
                    && (job.targets.is_empty()
                        || job.targets.iter().any(|t| drive.root.starts_with(t)))
            }
            Program::E4defrag => drive.on_fs(&["ext2", "ext3", "ext4"]) && given(&job.targets),
            Program::XfsFsr | Program::XfsScrub => drive.on_fs(&["xfs"]) && given(&job.targets),
            Program::BtrfsBalance | Program::BtrfsScrub | Program::BtrfsDefrag => {
                drive.on_fs(&["btrfs"]) && given(&job.targets)
            }
        },
        Job::Md(md) => drive.devices.contains(&md.array),
        Job::Zfs(scan) => drive.pool() == Some(scan.pool.as_str()),
    }
}

fn timer_reaches(kind: &TimerKind, drive: &LinuxDrive) -> bool {
    if drive.mount_point.is_none() {
        return true;
    }
    if drive.media == Media::Remote {
        return false;
    }
    match kind {
        TimerKind::Fstrim => drive.on_fs(&TRIM_FS) && drive.media != Media::HardDisk,
        TimerKind::Updatedb => drive.indexed,
        TimerKind::Btrfs => drive.on_fs(&["btrfs"]),
        TimerKind::XfsScrub => drive.on_fs(&["xfs"]),
        TimerKind::MdCheck => drive.devices.iter().any(|d| d.starts_with("md")),
        TimerKind::ZfsScrub(pool) => match (pool, drive.pool()) {
            (_, None) => false,
            (None, Some(_)) => true,
            (Some(pool), Some(own)) => pool == own,
        },
    }
}

fn progress(done: Option<u32>) -> String {
    done.map(|t| format!(" ({}.{}% done)", t / 10, t % 10))
        .unwrap_or_default()
}

/// What a job is doing, in the user's words.
pub fn describe(job: &Job) -> String {
    match job {
        Job::Program(job) => match job.program {
            Program::E4defrag => "e4defrag is defragmenting an ext4 filesystem".to_owned(),
            Program::XfsFsr => "xfs_fsr is defragmenting XFS filesystems".to_owned(),
            Program::XfsScrub => "xfs_scrub is checking an XFS filesystem".to_owned(),
            Program::BtrfsBalance => {
                "a btrfs balance is rewriting the filesystem's data".to_owned()
            }
            Program::BtrfsScrub => "a btrfs scrub is reading the whole filesystem".to_owned(),
            Program::BtrfsDefrag => "btrfs is defragmenting files".to_owned(),
            Program::Fstrim => "fstrim is trimming the drives' unused space".to_owned(),
            Program::Updatedb => "updatedb is indexing every file for locate".to_owned(),
        },
        Job::Md(md) => {
            let doing = match md.action {
                MdAction::Check => "is checking its disks",
                MdAction::Repair => "is checking and repairing its disks",
                MdAction::Resync => "is resynchronising its disks",
                MdAction::Recovery => "is rebuilding onto a disk",
                MdAction::Reshape => "is being reshaped",
            };
            format!(
                "RAID array {} {doing}{}",
                md.array,
                progress(md.done_tenths)
            )
        }
        Job::Zfs(scan) => {
            let doing = match scan.kind {
                ZfsScanKind::Scrub => "is being scrubbed",
                ZfsScanKind::Resilver => "is resilvering",
            };
            format!(
                "ZFS pool {} {doing}{}",
                scan.pool,
                progress(scan.done_tenths)
            )
        }
    }
}

const FSTRIM_STEP: &str = "fstrim: run it less often or at a quiet time (sudo systemctl edit \
     fstrim.timer), or leave the recording filesystem out by adding the mount option \
     X-fstrim.notrim to it in /etc/fstab.";
const UPDATEDB_STEP: &str = "updatedb: leave the recordings out of the file index by adding \
     the recording folder to PRUNEPATHS in /etc/updatedb.conf.";
const MD_CHECK_STEP: &str = "RAID checks keep the array healthy: let this one finish, and \
     schedule them for a quiet time (the mdadm checkarray cron job or the mdcheck timer) rather \
     than turning them off.";
const MD_REBUILD_STEP: &str = "Let the RAID finish: it restores the array's redundancy. An \
     administrator can slow it with /proc/sys/dev/raid/speed_limit_max, which makes it take \
     longer.";
const ZFS_SCRUB_STEP: &str = "ZFS scrubs keep the pool healthy: let this one finish or pause \
     it (sudo zpool scrub -p <pool>, run it again to resume), and schedule scrubs for a quiet \
     time rather than turning them off.";
const ZFS_RESILVER_STEP: &str = "Let the ZFS resilver finish: it restores the pool's \
     redundancy.";
const BTRFS_SCRUB_STEP: &str = "btrfs scrubs keep the data healthy: pause this one (sudo btrfs \
     scrub cancel <mount>, then btrfs scrub resume <mount> later) and schedule scrubs for a \
     quiet time rather than turning them off.";
const BTRFS_BALANCE_STEP: &str = "btrfs balance: pause it (sudo btrfs balance pause <mount>, \
     then btrfs balance resume <mount>) and run it at a quiet time.";
const DEFRAG_STEP: &str = "Defragmenting: stop it, or run it at a quiet time, and leave the \
     recording filesystem out of scheduled runs.";
const XFS_SCRUB_STEP: &str = "xfs_scrub checks keep the filesystem healthy: schedule them \
     (xfs_scrub_all.timer) for a quiet time rather than turning them off.";
const BTRFS_TIMER_STEP: &str = "btrfs maintenance: schedule it for a quiet time (its timer, or \
     the btrfsmaintenance settings) rather than turning scrubs off.";
const MD_TIMER_STEP: &str = "RAID checks keep the array healthy: schedule them for a quiet \
     time (sudo systemctl edit mdcheck_start.timer) rather than turning them off.";
const ZFS_TIMER_STEP: &str = "ZFS scrubs keep the pool healthy: schedule them for a quiet time \
     (sudo systemctl edit the zfs-scrub timer) rather than turning them off.";

fn job_step(job: &Job) -> &'static str {
    match job {
        Job::Program(job) => match job.program {
            Program::Fstrim => FSTRIM_STEP,
            Program::Updatedb => UPDATEDB_STEP,
            Program::BtrfsScrub => BTRFS_SCRUB_STEP,
            Program::BtrfsBalance => BTRFS_BALANCE_STEP,
            Program::XfsScrub => XFS_SCRUB_STEP,
            Program::E4defrag | Program::XfsFsr | Program::BtrfsDefrag => DEFRAG_STEP,
        },
        Job::Md(md) => match md.action {
            MdAction::Check | MdAction::Repair => MD_CHECK_STEP,
            MdAction::Resync | MdAction::Recovery | MdAction::Reshape => MD_REBUILD_STEP,
        },
        Job::Zfs(scan) => match scan.kind {
            ZfsScanKind::Scrub => ZFS_SCRUB_STEP,
            ZfsScanKind::Resilver => ZFS_RESILVER_STEP,
        },
    }
}

fn timer_step(kind: &TimerKind) -> &'static str {
    match kind {
        TimerKind::Fstrim => FSTRIM_STEP,
        TimerKind::Updatedb => UPDATEDB_STEP,
        TimerKind::Btrfs => BTRFS_TIMER_STEP,
        TimerKind::XfsScrub => XFS_SCRUB_STEP,
        TimerKind::MdCheck => MD_TIMER_STEP,
        TimerKind::ZfsScrub(_) => ZFS_TIMER_STEP,
    }
}

fn timer_purpose(kind: &TimerKind) -> &'static str {
    match kind {
        TimerKind::Fstrim => "trims the drives' unused space",
        TimerKind::Updatedb => "indexes every file for locate",
        TimerKind::Btrfs => "btrfs maintenance",
        TimerKind::XfsScrub => "checks XFS filesystems",
        TimerKind::MdCheck => "checks RAID arrays",
        TimerKind::ZfsScrub(_) => "scrubs a ZFS pool",
    }
}

fn place(drives: &[LinuxDrive]) -> String {
    let named: Vec<String> = drives.iter().map(LinuxDrive::shown).collect();
    match named.as_slice() {
        [] => String::new(),
        [one] => format!(" Recording drive: {one}."),
        many => format!(" Recording drives: {}.", many.join(", ")),
    }
}

fn steps(mut steps: Vec<&'static str>) -> String {
    let mut unique: Vec<&'static str> = Vec::new();
    for step in steps.drain(..) {
        if !unique.contains(&step) {
            unique.push(step);
        }
    }
    unique.join(" ")
}

/// The warning while `jobs` run, reaching `drives`.
pub fn running_text(jobs: &[Job], drives: &[LinuxDrive]) -> String {
    let what: Vec<String> = jobs.iter().map(describe).collect();
    format!(
        "Disk maintenance is running on this computer: {}. {WHY}{} {}",
        what.join("; "),
        place(drives),
        steps(jobs.iter().map(job_step).collect())
    )
}

/// The note while `timers` are scheduled, reaching `drives`.
pub fn scheduled_text(timers: &[(String, TimerKind)], drives: &[LinuxDrive]) -> String {
    let what: Vec<String> = timers
        .iter()
        .map(|(unit, kind)| format!("{unit} ({})", timer_purpose(kind)))
        .collect();
    format!(
        "Disk maintenance is scheduled on this computer: {}. When it runs, it can interrupt or \
         slow continuous video recording: it keeps the disk busy, so writing video has to wait \
         its turn and can stall.{} {}",
        what.join(", "),
        place(drives),
        steps(timers.iter().map(|(_, kind)| timer_step(kind)).collect())
    )
}

/// One round's readings; `jobs: None` when the processes could not be read
/// (a failed round).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct LinuxObservation {
    pub jobs: Option<Vec<Job>>,
    /// Scheduled timers (`None`: not known).
    pub timers: Option<Vec<String>>,
    pub drives: Vec<LinuxDrive>,
    pub mounts: Vec<Mount>,
}

/// Turns rounds into a [`Status`], as the Windows assessor does: a job
/// counts once seen on its rounds in a row and ends after [`CLEAR_ROUNDS`]
/// rounds without it; a failed round keeps the last finding
/// [`FAILED_ROUNDS`] times.
#[derive(Debug, Default)]
pub struct LinuxAssessor {
    /// Rounds in a row each job reaching a recording drive was seen.
    seen: BTreeMap<String, u32>,
    /// Jobs told as running, with rounds since last seen.
    running: BTreeMap<String, (Job, u32)>,
    failed_rounds: u32,
    last: Option<Status>,
}

impl LinuxAssessor {
    pub fn observe(&mut self, seen: &LinuxObservation) -> Option<Status> {
        let Some(jobs) = &seen.jobs else {
            self.failed_rounds = self.failed_rounds.saturating_add(1);
            if self.failed_rounds > FAILED_ROUNDS {
                *self = Self::default();
            }
            return self.last.clone();
        };
        self.failed_rounds = 0;
        let reaching = |job: &Job| {
            seen.drives
                .iter()
                .any(|drive| reaches(job, drive, &seen.mounts))
        };
        let mut counted: BTreeMap<String, u32> = BTreeMap::new();
        for job in jobs.iter().filter(|job| reaching(job)) {
            let key = job.key();
            let rounds = self.seen.get(&key).copied().unwrap_or(0).saturating_add(1);
            counted.insert(key.clone(), rounds);
            if rounds >= job.rounds_needed() {
                self.running.insert(key, (job.clone(), 0));
            }
        }
        self.running.retain(|key, (_, gone)| {
            if counted.contains_key(key) {
                return true;
            }
            *gone = gone.saturating_add(1);
            *gone < CLEAR_ROUNDS
        });
        self.seen = counted;
        self.last = self.status(seen);
        self.last.clone()
    }

    fn status(&self, seen: &LinuxObservation) -> Option<Status> {
        if !self.running.is_empty() {
            let jobs: Vec<Job> = self.running.values().map(|(job, _)| job.clone()).collect();
            let drives: Vec<LinuxDrive> = seen
                .drives
                .iter()
                .filter(|drive| jobs.iter().any(|job| reaches(job, drive, &seen.mounts)))
                .cloned()
                .collect();
            if !drives.is_empty() {
                return Some(Status {
                    level: Level::Running,
                    text: running_text(&jobs, &drives),
                    drives: drives.iter().map(LinuxDrive::as_drive).collect(),
                    jobs: jobs.iter().map(describe).collect(),
                });
            }
        }
        let timers: Vec<(String, TimerKind)> = seen
            .timers
            .iter()
            .flatten()
            .filter_map(|unit| Some((unit.clone(), timer_kind(unit)?)))
            .filter(|(_, kind)| seen.drives.iter().any(|d| timer_reaches(kind, d)))
            .collect();
        if timers.is_empty() {
            return None;
        }
        let drives: Vec<LinuxDrive> = seen
            .drives
            .iter()
            .filter(|d| timers.iter().any(|(_, kind)| timer_reaches(kind, d)))
            .cloned()
            .collect();
        Some(Status {
            level: Level::Scheduled,
            text: scheduled_text(&timers, &drives),
            drives: drives.iter().map(LinuxDrive::as_drive).collect(),
            jobs: timers.iter().map(|(unit, _)| unit.clone()).collect(),
        })
    }
}

/// What a Linux round reads besides processes and RAID.
#[derive(Debug, Clone, Default)]
pub struct LinuxRequest {
    pub read_timers: bool,
    /// The recording locations whose drives to read; `None`: keep the last.
    pub drives: Option<Vec<PathBuf>>,
    /// A recording drive (as last read) is on ZFS: ask `zpool status`.
    pub zfs: bool,
}

/// A Linux round's readings.
#[derive(Debug, Clone, Default)]
pub struct LinuxReading {
    pub jobs: Option<Vec<Job>>,
    /// Asked and read (`Some(None)`: asked, not known).
    pub timers: Option<Option<Vec<String>>>,
    pub drives: Option<(Vec<LinuxDrive>, Vec<Mount>)>,
}

/// The slow-changing Linux readings kept between rounds.
#[derive(Debug, Default)]
pub struct LinuxCache {
    timers: Option<Vec<String>>,
    timers_due: Option<Instant>,
    drives: Vec<LinuxDrive>,
    mounts: Vec<Mount>,
    drives_for: Vec<PathBuf>,
    drives_due: Option<Instant>,
}

impl LinuxCache {
    pub fn request(&self, roots: &[PathBuf], now: Instant) -> LinuxRequest {
        let due = |at: Option<Instant>| at.is_none_or(|at| now >= at);
        let drives =
            (roots != self.drives_for.as_slice() || due(self.drives_due)).then(|| roots.to_vec());
        LinuxRequest {
            read_timers: due(self.timers_due),
            drives,
            zfs: self.drives.iter().any(|d| d.fstype == "zfs"),
        }
    }

    pub fn merge(
        &mut self,
        asked: &LinuxRequest,
        reading: Option<LinuxReading>,
        now: Instant,
    ) -> LinuxObservation {
        let Some(reading) = reading else {
            if asked.read_timers {
                self.timers_due = Some(now + SCHEDULE_RETRY);
            }
            return LinuxObservation::default();
        };
        if let Some(timers) = reading.timers {
            let known = timers.is_some();
            self.timers = timers;
            self.timers_due = Some(
                now + if known {
                    SCHEDULE_EVERY
                } else {
                    SCHEDULE_RETRY
                },
            );
        }
        if let (Some(roots), Some((drives, mounts))) = (&asked.drives, reading.drives) {
            self.drives = drives;
            self.mounts = mounts;
            self.drives_for = roots.clone();
            self.drives_due = Some(now + DRIVES_EVERY);
        }
        LinuxObservation {
            jobs: reading.jobs,
            timers: self.timers.clone(),
            drives: self.drives.clone(),
            mounts: self.mounts.clone(),
        }
    }
}
