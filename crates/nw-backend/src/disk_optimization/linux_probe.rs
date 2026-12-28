//! The Linux probes: plain reads of `/proc`, `/sys` and `/etc` as an
//! ordinary user, and two bounded programs. Every failure reads as "not
//! known".

use std::io::Read as _;
use std::os::unix::fs::MetadataExt as _;
use std::path::{Path, PathBuf};
use std::time::Instant;

use tokio::sync::broadcast;

use super::linux::{
    indexed, job_from_process, linux_media, mount_of, parse_mdstat, parse_mountinfo,
    parse_updatedb_conf, parse_zpool_status, split_dev, timers_from_systemctl, Job, LinuxAssessor,
    LinuxCache, LinuxDrive, LinuxReading, LinuxRequest, Mount, TIMER_PATTERNS,
};
use super::{publish, recording_roots, run_bounded, OneAtATime, OUTPUT_CAP, SCHEDULE_LIMIT};
use super::{FIRST_AFTER, POLL, ROUND_LIMIT};

/// At most this many processes are looked at.
const MAX_PROCESSES: usize = 65_536;
/// At most this much of a command line is read.
const CMDLINE_CAP: u64 = 4096;
/// Block devices followed under one recording drive, and how deep.
const MAX_DEVICES: usize = 64;
const MAX_DEPTH: usize = 8;

/// The check's background loop.
pub async fn run(mut shutdown: broadcast::Receiver<()>) {
    // Not a Linux with /proc (a sandbox): nothing to read, ever.
    if !Path::new("/proc/self/mountinfo").exists() {
        return;
    }
    let rounds = OneAtATime::default();
    let mut cache = LinuxCache::default();
    let mut assessor = LinuxAssessor::default();
    let mut wait = FIRST_AFTER;
    loop {
        tokio::select! {
            () = tokio::time::sleep(wait) => {}
            _ = shutdown.recv() => return,
        }
        wait = POLL;
        let asked = cache.request(&recording_roots(), Instant::now());
        let request = asked.clone();
        let reading = rounds.run(move || read(&request), ROUND_LIMIT).await;
        let seen = cache.merge(&asked, reading, Instant::now());
        publish(assessor.observe(&seen));
    }
}

/// One round, on the calling (dedicated) thread.
fn read(request: &LinuxRequest) -> LinuxReading {
    lower_priority();
    let drives = request.drives.as_deref().map(read_drives);
    let zfs = request.zfs
        || drives
            .as_ref()
            .is_some_and(|(drives, _)| drives.iter().any(|d| d.fstype == "zfs"));
    let jobs = processes().map(|mut jobs| {
        jobs.extend(raid().into_iter().flatten().map(Job::Md));
        if zfs {
            jobs.extend(zfs_scans().into_iter().flatten().map(Job::Zfs));
        }
        jobs
    });
    LinuxReading {
        jobs,
        timers: request.read_timers.then(timers),
        drives,
    }
}

/// The lowest CPU priority and the idle I/O class for this thread (its
/// own, ended with the round), so a round never competes with recording.
fn lower_priority() {
    const IOPRIO_WHO_PROCESS: libc::c_long = 1;
    const IOPRIO_CLASS_IDLE: libc::c_long = 3;
    const IOPRIO_CLASS_SHIFT: libc::c_long = 13;
    const THIS_THREAD: libc::c_long = 0;
    // SAFETY: plain system calls on the calling thread; no memory is shared
    // with them. Failures are ignored (best effort).
    unsafe {
        let thread = libc::syscall(libc::SYS_gettid) as libc::id_t;
        libc::setpriority(libc::PRIO_PROCESS, thread, 19);
        libc::syscall(
            libc::SYS_ioprio_set,
            IOPRIO_WHO_PROCESS,
            THIS_THREAD,
            IOPRIO_CLASS_IDLE << IOPRIO_CLASS_SHIFT,
        );
    }
}

fn read_capped(path: &Path, cap: u64) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    std::fs::File::open(path)
        .ok()?
        .take(cap)
        .read_to_end(&mut out)
        .ok()?;
    Some(out)
}

/// Maintenance programs among running processes (`None`: `/proc` could
/// not be read). Processes that end meanwhile are skipped.
fn processes() -> Option<Vec<Job>> {
    let entries = std::fs::read_dir("/proc").ok()?;
    let mut jobs = Vec::new();
    for entry in entries.flatten().take(MAX_PROCESSES) {
        let name = entry.file_name();
        if !name.to_string_lossy().bytes().all(|b| b.is_ascii_digit()) {
            continue;
        }
        let dir = entry.path();
        let Some(cmdline) = read_capped(&dir.join("cmdline"), CMDLINE_CAP) else {
            continue;
        };
        if cmdline.is_empty() {
            continue; // a kernel thread
        }
        let comm = read_capped(&dir.join("comm"), 64)
            .map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
            .unwrap_or_default();
        if let Some(job) = job_from_process(&comm, &cmdline) {
            jobs.push(Job::Program(job));
        }
    }
    Some(jobs)
}

/// Software RAID activity; `None` without software RAID.
fn raid() -> Option<Vec<super::linux::MdActivity>> {
    let bytes = read_capped(Path::new("/proc/mdstat"), 1024 * 1024)?;
    parse_mdstat(&String::from_utf8_lossy(&bytes))
}

/// The first of `candidates` that exists (never a `PATH` lookup).
fn program(candidates: &[&str]) -> Option<PathBuf> {
    candidates.iter().map(PathBuf::from).find(|p| p.is_file())
}

fn quiet_command(program: PathBuf) -> std::process::Command {
    let mut command = std::process::Command::new(program);
    command
        .env("LC_ALL", "C")
        .env("SYSTEMD_COLORS", "0")
        .env("SYSTEMD_PAGER", "")
        .env("SYSTEMD_LESS", "");
    command
}

/// ZFS scans in progress; `None` without ZFS or when `zpool` failed.
fn zfs_scans() -> Option<Vec<super::linux::ZfsScan>> {
    if !Path::new("/proc/spl/kstat/zfs").exists() {
        return None;
    }
    let zpool = program(&[
        "/usr/sbin/zpool",
        "/sbin/zpool",
        "/usr/bin/zpool",
        "/bin/zpool",
    ])?;
    let mut command = quiet_command(zpool);
    command.arg("status");
    let (code, output) = run_bounded(command, SCHEDULE_LIMIT, OUTPUT_CAP)?;
    if code != Some(0) {
        return None;
    }
    parse_zpool_status(&String::from_utf8_lossy(&output))
}

/// The maintenance timers systemd will run; `None` without systemd (a
/// container) or when `systemctl` failed.
fn timers() -> Option<Vec<String>> {
    if !Path::new("/run/systemd/system").is_dir() {
        return None;
    }
    let systemctl = program(&["/usr/bin/systemctl", "/bin/systemctl"])?;
    let mut command = quiet_command(systemctl);
    command
        .args([
            "list-timers",
            "--all",
            "--no-pager",
            "--no-legend",
            "--plain",
        ])
        .args(TIMER_PATTERNS);
    let (code, output) = run_bounded(command, SCHEDULE_LIMIT, OUTPUT_CAP)?;
    timers_from_systemctl(code, &output)
}

/// The recording locations' drives, and the mounts they were found among.
fn read_drives(roots: &[PathBuf]) -> (Vec<LinuxDrive>, Vec<Mount>) {
    let mounts = read_capped(Path::new("/proc/self/mountinfo"), 4 * 1024 * 1024)
        .map(|bytes| parse_mountinfo(&String::from_utf8_lossy(&bytes)))
        .unwrap_or_default();
    let conf = read_capped(Path::new("/etc/updatedb.conf"), 64 * 1024)
        .map(|bytes| parse_updatedb_conf(&String::from_utf8_lossy(&bytes)));
    let drives = roots
        .iter()
        .map(|root| {
            // Through symlinks, to the disk the video really goes to.
            let real = std::fs::canonicalize(root).unwrap_or_else(|_| root.clone());
            let Some(mount) = mount_of(&real, &mounts) else {
                return LinuxDrive::unknown(root.clone());
            };
            let device = if mount.device.0 != 0 {
                Some(mount.device)
            } else if mount.source.starts_with("/dev/") {
                std::fs::metadata(&mount.source)
                    .ok()
                    .map(|meta| split_dev(meta.rdev()))
            } else {
                None
            };
            let (devices, rotational) = device.map(block_chain).unwrap_or_default();
            LinuxDrive {
                root: root.clone(),
                mount_point: Some(mount.mount_point.clone()),
                source: mount.source.clone(),
                fstype: mount.fstype.clone(),
                devices,
                media: linux_media(&mount.fstype, rotational.as_deref()),
                indexed: indexed(&real, &mount.fstype, conf.as_ref()),
            }
        })
        .collect();
    (drives, mounts)
}

/// The block devices under `major:minor` (itself, its disk for a
/// partition, and what it is built on: RAID members, device-mapper
/// layers), and its disk's `queue/rotational`.
fn block_chain((major, minor): (u32, u32)) -> (Vec<String>, Option<String>) {
    let Ok(top) = std::fs::canonicalize(format!("/sys/dev/block/{major}:{minor}")) else {
        return (Vec::new(), None);
    };
    let queue_of = |dir: &Path| {
        let dir = if dir.join("partition").exists() {
            dir.parent().map(Path::to_path_buf)
        } else {
            Some(dir.to_path_buf())
        };
        dir.and_then(|d| std::fs::read_to_string(d.join("queue").join("rotational")).ok())
    };
    let rotational = queue_of(&top);
    let mut names: Vec<String> = Vec::new();
    let mut todo: Vec<(PathBuf, usize)> = vec![(top, 0)];
    while let Some((dir, depth)) = todo.pop() {
        if names.len() >= MAX_DEVICES {
            break;
        }
        let Some(name) = dir.file_name().map(|n| n.to_string_lossy().into_owned()) else {
            continue;
        };
        if names.contains(&name) {
            continue;
        }
        names.push(name);
        if depth >= MAX_DEPTH {
            continue;
        }
        let mut below: Vec<PathBuf> = Vec::new();
        if dir.join("partition").exists() {
            below.extend(dir.parent().map(Path::to_path_buf));
        }
        if let Ok(slaves) = std::fs::read_dir(dir.join("slaves")) {
            below.extend(
                slaves
                    .flatten()
                    .filter_map(|entry| std::fs::canonicalize(entry.path()).ok()),
            );
        }
        todo.extend(below.into_iter().map(|d| (d, depth + 1)));
    }
    (names, rotational)
}
