//! The Linux rules, on readings as the probes give them.

use std::path::PathBuf;
use std::time::Instant;

use super::linux::*;
use super::{Level, Media, POLL, SCHEDULE_EVERY, SCHEDULE_RETRY};

fn cmdline(args: &[&str]) -> Vec<u8> {
    let mut out = Vec::new();
    for arg in args {
        out.extend_from_slice(arg.as_bytes());
        out.push(0);
    }
    out
}

fn program(comm: &str, args: &[&str]) -> Option<ProcJob> {
    job_from_process(comm, &cmdline(args))
}

fn drive(root: &str, mount: &str, source: &str, fstype: &str, media: Media) -> LinuxDrive {
    LinuxDrive {
        root: PathBuf::from(root),
        mount_point: Some(PathBuf::from(mount)),
        source: source.to_owned(),
        fstype: fstype.to_owned(),
        devices: Vec::new(),
        media,
        indexed: true,
    }
}

/// `/srv/recordings` on RAID 1 `md0` over two hard disks.
fn raid_drive() -> LinuxDrive {
    LinuxDrive {
        devices: vec![
            "md0".into(),
            "sda1".into(),
            "sda".into(),
            "sdb1".into(),
            "sdb".into(),
        ],
        ..drive(
            "/srv/recordings",
            "/srv/recordings",
            "/dev/md0",
            "ext4",
            Media::HardDisk,
        )
    }
}

fn ssd_drive() -> LinuxDrive {
    LinuxDrive {
        devices: vec!["nvme0n1p2".into(), "nvme0n1".into()],
        ..drive(
            "/var/lib/rec",
            "/",
            "/dev/nvme0n1p2",
            "ext4",
            Media::SolidState,
        )
    }
}

fn mounts() -> Vec<Mount> {
    parse_mountinfo(MOUNTINFO)
}

fn round(jobs: Vec<Job>, drives: Vec<LinuxDrive>) -> LinuxObservation {
    LinuxObservation {
        jobs: Some(jobs),
        timers: Some(Vec::new()),
        drives,
        mounts: mounts(),
    }
}

fn md(array: &str, action: MdAction) -> Job {
    Job::Md(MdActivity {
        array: array.into(),
        action,
        done_tenths: Some(85),
    })
}

fn run(program: Program, targets: &[&str]) -> Job {
    Job::Program(ProcJob {
        program,
        targets: targets.iter().map(|t| (*t).to_owned()).collect(),
    })
}

const MOUNTINFO: &str = "\
22 1 8:2 / / rw,relatime shared:1 - ext4 /dev/sda2 rw,errors=remount-ro
30 22 9:0 / /srv/recordings rw,relatime shared:9 - ext4 /dev/md0 rw,stripe=256
31 22 0:45 / /mnt/nas\\040share rw,relatime shared:10 - nfs4 nas:/export rw,vers=4.2
32 22 0:46 / /tank/rec rw,xattr shared:11 - zfs tank/rec rw,xattr,posixacl
33 22 0:47 / /data rw,relatime shared:12 - btrfs /dev/sdc1 rw,ssd,space_cache=v2
garbage line without the separator
";

const MDSTAT_IDLE: &str = "\
Personalities : [raid1] [linear] [multipath] [raid0] [raid6] [raid5] [raid4] [raid10]
md0 : active raid1 sdb1[1] sda1[0]
      976630464 blocks super 1.2 [2/2] [UU]
      bitmap: 0/8 pages [0KB], 65536KB chunk

unused devices: <none>
";

const MDSTAT_BUSY: &str = "\
Personalities : [raid1] [raid6] [raid5] [raid4]
md0 : active raid1 sdb1[1] sda1[0]
      976630464 blocks super 1.2 [2/2] [UU]
      [=>...................]  check =  8.5% (83099264/976630464) finish=84.3min speed=176515K/sec
      bitmap: 0/8 pages [0KB], 65536KB chunk

md1 : active raid5 sde1[4] sdd1[2] sdc1[1] sdb2[0]
      2929893888 blocks super 1.2 level 5, 512k chunk, algorithm 2 [4/3] [UUU_]
      [====>................]  recovery = 22.1% (215880704/976631296) finish=120.5min speed=105186K/sec

md2 : active raid1 sdf1[1] sdg1[0]
      resync=DELAYED

md3 : active raid10 sdh1[0] sdi1[1]
      [>....................]  resync =  0.4% (1/2) finish=999min speed=1K/sec

md4 : active raid5 sdj1[0] sdk1[1] sdl1[2]
      [==>..................]  reshape = 12.0% (1/2) finish=1min speed=1K/sec
unused devices: <none>
";

const ZPOOL_SCRUBBING: &str = "  pool: tank
 state: ONLINE
  scan: scrub in progress since Sun Dec 27 00:24:01 2026
\t1.20T scanned at 1.10G/s, 600G issued at 550M/s, 2.40T total
\t0B repaired, 24.41% done, 00:57:13 to go
config:

\tNAME        STATE     READ WRITE CKSUM
\ttank        ONLINE       0     0     0
\t  mirror-0  ONLINE       0     0     0

errors: No known data errors

  pool: backup
 state: DEGRADED
  scan: resilver in progress since Sun Dec 27 01:00:00 2026
\t10G scanned, 5G issued, 100G total
\t5G resilvered, 5.00% done, 01:00:00 to go
config:

errors: No known data errors
";

const ZPOOL_IDLE: &str = "  pool: tank
 state: ONLINE
  scan: scrub repaired 0B in 01:02:03 with 0 errors on Sun Dec 13 01:26:04 2026
config:

errors: No known data errors
";

const TIMERS: &str = "\
Mon 2026-12-28 00:42:11 UTC 9h left  Mon 2026-12-21 00:14:02 UTC 6 days ago fstrim.timer           fstrim.service
Tue 2026-12-29 00:00:00 UTC 1 day 2h left Mon 2026-12-28 00:00:01 UTC 14h ago plocate-updatedb.timer plocate-updatedb.service
-                           -     -                           -            btrfs-scrub@-.timer    btrfs-scrub@-.service
n/a n/a n/a n/a mdcheck_start.timer mdcheck_start.service
Sun 2027-01-03 02:00:00 UTC 6 days left - - zfs-scrub-weekly@tank.timer zfs-scrub-weekly@tank.service
Mon 2026-12-28 06:00:00 UTC 15h left - - apt-daily.timer apt-daily.service
";

#[test]
fn maintenance_programs_are_found_by_name_with_the_paths_they_were_given() {
    let job = program("e4defrag", &["/usr/sbin/e4defrag", "-v", "/srv/recordings"]).unwrap();
    assert_eq!(job.program, Program::E4defrag);
    assert_eq!(job.targets, ["/srv/recordings"]);
    let job = program(
        "xfs_fsr",
        &["xfs_fsr", "-t", "7200", "-f", "/var/tmp/.fsrlast_xfs"],
    )
    .unwrap();
    assert_eq!(
        (job.program, job.targets.len()),
        (Program::XfsFsr, 0),
        "all XFS"
    );
    assert_eq!(
        program("xfs_scrub", &["/usr/sbin/xfs_scrub", "-b", "/data"]).map(|j| j.program),
        Some(Program::XfsScrub)
    );
    // fstrim over every filesystem, or one.
    for args in [
        &[
            "/sbin/fstrim",
            "--listed-in",
            "/etc/fstab:/proc/self/mountinfo",
            "--verbose",
        ][..],
        &["fstrim", "-av"][..],
        &["fstrim", "--fstab"][..],
    ] {
        let job = program("fstrim", args).unwrap();
        assert_eq!(job.program, Program::Fstrim);
        if args.contains(&"--listed-in") || args.contains(&"--fstab") {
            assert!(job.targets.is_empty(), "{args:?}");
        }
    }
    assert_eq!(
        program("fstrim", &["fstrim", "-v", "/data"])
            .unwrap()
            .targets,
        ["/data"]
    );
    // updatedb as plocate, mlocate or a findutils shell script.
    for (comm, args) in [
        ("updatedb.plocat", &["/usr/sbin/updatedb.plocate"][..]),
        ("updatedb.mlocat", &["/usr/bin/updatedb.mlocate"][..]),
        ("updatedb", &["/bin/sh", "/usr/bin/updatedb"][..]),
        ("updatedb.plocat", &["updatedb", "-U", "/srv"][..]),
    ] {
        let job = program(comm, args).unwrap();
        assert_eq!(job.program, Program::Updatedb, "{args:?}");
    }
    assert_eq!(
        program("updatedb", &["updatedb", "-U", "/srv"])
            .unwrap()
            .targets,
        ["/srv"]
    );
}

#[test]
fn btrfs_counts_only_for_a_balance_scrub_or_defragmentation_that_works() {
    let kind = |args: &[&str]| program("btrfs", args).map(|j| j.program);
    assert_eq!(
        kind(&["btrfs", "balance", "start", "/data"]),
        Some(Program::BtrfsBalance)
    );
    assert_eq!(
        kind(&["btrfs", "bal", "start", "-dusage=50", "/data"]),
        Some(Program::BtrfsBalance)
    );
    assert_eq!(
        kind(&["btrfs", "balance", "/data"]),
        Some(Program::BtrfsBalance),
        "old syntax"
    );
    assert_eq!(
        kind(&["btrfs", "scrub", "start", "-B", "/data"]),
        Some(Program::BtrfsScrub)
    );
    assert_eq!(
        kind(&["btrfs", "scrub", "resume", "/data"]),
        Some(Program::BtrfsScrub)
    );
    assert_eq!(
        kind(&["btrfs", "filesystem", "defragment", "-r", "/data"]),
        Some(Program::BtrfsDefrag)
    );
    assert_eq!(
        kind(&["btrfs", "fi", "de", "/data"]),
        Some(Program::BtrfsDefrag)
    );
    for quick in [
        &["btrfs", "scrub", "status", "/data"][..],
        &["btrfs", "balance", "status", "/data"][..],
        &["btrfs", "balance", "cancel", "/data"][..],
        &["btrfs", "filesystem", "usage", "/data"][..],
        &["btrfs", "subvolume", "list", "/data"][..],
        &["btrfs"][..],
    ] {
        assert_eq!(kind(quick), None, "{quick:?}");
    }
    assert_eq!(
        program("btrfs", &["btrfs", "scrub", "start", "/data"])
            .unwrap()
            .targets,
        ["/data"]
    );
}

#[test]
fn other_processes_and_kernel_threads_are_not_maintenance() {
    assert_eq!(
        job_from_process("kworker/0:1", b""),
        None,
        "a kernel thread"
    );
    assert_eq!(job_from_process("btrfs-transacti", b""), None);
    assert_eq!(program("bash", &["/bin/bash"]), None);
    assert_eq!(
        program("sh", &["sh", "-c", "fstrim -a"]),
        None,
        "a shell's own text"
    );
    assert_eq!(
        program("nw-backend", &["/opt/neurowatch/bin/nw-backend"]),
        None
    );
    assert_eq!(program("vim", &["vim", "/etc/updatedb.conf"]), None);
    assert_eq!(
        job_from_process("e4defrag", &[0xff, 0xfe, 0]).map(|j| j.program),
        Some(Program::E4defrag),
        "an unreadable command line: known by its process name"
    );
    assert_eq!(job_from_process("cat", &[0xff, 0xfe, 0]), None);
}

#[test]
fn mdstat_says_which_arrays_are_busy_and_how_far() {
    assert_eq!(parse_mdstat(MDSTAT_IDLE), Some(vec![]));
    let busy = parse_mdstat(MDSTAT_BUSY).unwrap();
    let summary: Vec<(&str, MdAction, Option<u32>)> = busy
        .iter()
        .map(|md| (md.array.as_str(), md.action, md.done_tenths))
        .collect();
    assert_eq!(
        summary,
        [
            ("md0", MdAction::Check, Some(85)),
            ("md1", MdAction::Recovery, Some(221)),
            ("md3", MdAction::Resync, Some(4)),
            ("md4", MdAction::Reshape, Some(120)),
        ],
        "md2 only waits (resync=DELAYED)"
    );
    for malformed in ["", "garbage", "md0 : active raid1\n   check = lots"] {
        assert_eq!(parse_mdstat(malformed), None, "{malformed:?}");
    }
    let odd = "Personalities : [raid1]\nmd9 : active raid1 a[0]\n      [>..]  check = soon\n";
    assert_eq!(
        parse_mdstat(odd),
        Some(vec![]),
        "no percentage: not counted"
    );
}

#[test]
fn zpool_status_says_which_pools_are_scrubbed_or_resilvered() {
    let scans = parse_zpool_status(ZPOOL_SCRUBBING).unwrap();
    assert_eq!(
        scans,
        vec![
            ZfsScan {
                pool: "tank".into(),
                kind: ZfsScanKind::Scrub,
                done_tenths: Some(244)
            },
            ZfsScan {
                pool: "backup".into(),
                kind: ZfsScanKind::Resilver,
                done_tenths: Some(50)
            },
        ]
    );
    assert_eq!(parse_zpool_status(ZPOOL_IDLE), Some(vec![]));
    assert_eq!(parse_zpool_status("no pools available\n"), Some(vec![]));
    for malformed in [
        "",
        "cannot open '/dev/zfs': Permission denied",
        "The ZFS modules are not loaded.",
    ] {
        assert_eq!(parse_zpool_status(malformed), None, "{malformed:?}");
    }
}

#[test]
fn systemctl_gives_the_scheduled_maintenance_timers_or_nothing_known() {
    assert_eq!(
        parse_list_timers(TIMERS),
        [
            "fstrim.timer",
            "plocate-updatedb.timer",
            "zfs-scrub-weekly@tank.timer"
        ],
        "disabled ones (no next run) and others left out"
    );
    assert_eq!(
        timers_from_systemctl(Some(0), TIMERS.as_bytes()).map(|t| t.len()),
        Some(3)
    );
    // Not found: systemd answers with nothing.
    assert_eq!(timers_from_systemctl(Some(0), b""), Some(vec![]));
    // Not booted with systemd, refused, or killed at its limit.
    assert_eq!(
        timers_from_systemctl(
            Some(1),
            b"System has not been booted with systemd as init system (PID 1). Can't operate."
        ),
        None
    );
    assert_eq!(timers_from_systemctl(None, TIMERS.as_bytes()), None);
    assert_eq!(timer_kind("fstrim.timer"), Some(TimerKind::Fstrim));
    assert_eq!(
        timer_kind("mlocate-updatedb.timer"),
        Some(TimerKind::Updatedb)
    );
    assert_eq!(timer_kind("btrfs-scrub@-.timer"), Some(TimerKind::Btrfs));
    assert_eq!(timer_kind("btrfs-balance.timer"), Some(TimerKind::Btrfs));
    assert_eq!(timer_kind("mdcheck_start.timer"), Some(TimerKind::MdCheck));
    assert_eq!(timer_kind("xfs_scrub_all.timer"), Some(TimerKind::XfsScrub));
    assert_eq!(
        timer_kind("zfs-scrub-monthly@tank.timer"),
        Some(TimerKind::ZfsScrub(Some("tank".into())))
    );
    assert_eq!(timer_kind("fstrim.service"), None);
    assert_eq!(timer_kind("apt-daily.timer"), None);
}

#[test]
fn mountinfo_says_which_filesystem_a_recording_folder_is_on() {
    let mounts = mounts();
    assert_eq!(mounts.len(), 5, "the malformed line is skipped");
    let on = |path: &str| mount_of(std::path::Path::new(path), &mounts).map(|m| m.source.clone());
    assert_eq!(
        on("/srv/recordings/cam-1/2026-12-28").as_deref(),
        Some("/dev/md0")
    );
    assert_eq!(
        on("/srv/recordingsX").as_deref(),
        Some("/dev/sda2"),
        "whole names only"
    );
    assert_eq!(on("/mnt/nas share/rec").as_deref(), Some("nas:/export"));
    assert_eq!(on("/home/user").as_deref(), Some("/dev/sda2"));
    let md0 = mount_of(std::path::Path::new("/srv/recordings"), &mounts).unwrap();
    assert_eq!((md0.fstype.as_str(), md0.device), ("ext4", (9, 0)));
    assert_eq!(on("relative/path"), None);
    assert_eq!(split_dev(0x802), (8, 2));
    assert_eq!(split_dev(0x1_0301), (259, 1));
}

#[test]
fn updatedb_settings_and_disks_decide_what_is_reached() {
    let conf = parse_updatedb_conf(
        "# comment\nPRUNE_BIND_MOUNTS=\"yes\"\nPRUNEPATHS=\"/tmp /var/spool /srv/recordings\"\nPRUNEFS=\"NFS nfs4 zfs\"\n",
    );
    assert_eq!(conf.prune_paths.len(), 3);
    let at = |root: &str, fs: &str| indexed(std::path::Path::new(root), fs, Some(&conf));
    assert!(!at("/srv/recordings/cam-1", "ext4"));
    assert!(!at("/tank/rec", "zfs"), "pruned by filesystem type");
    assert!(at("/var/lib/rec", "ext4"));
    assert!(
        indexed(std::path::Path::new("/srv/recordings"), "ext4", None),
        "no settings file"
    );
    assert_eq!(linux_media("ext4", Some("1\n")), Media::HardDisk);
    assert_eq!(linux_media("ext4", Some("0")), Media::SolidState);
    assert_eq!(linux_media("ext4", None), Media::Unknown);
    assert_eq!(linux_media("nfs4", Some("1")), Media::Remote);
}

#[test]
fn a_raid_check_under_the_recording_drive_is_a_warning_until_it_has_stopped() {
    let mut assessor = LinuxAssessor::default();
    let busy = || round(vec![md("md0", MdAction::Check)], vec![raid_drive()]);
    let status = assessor.observe(&busy()).expect("told at once");
    assert_eq!(status.level, Level::Running);
    assert!(status.text.starts_with(
        "Disk maintenance is running on this computer: RAID array md0 is checking its disks (8.5% done)."
    ));
    assert!(status.text.contains(WHY));
    assert!(status
        .text
        .contains("Recording drive: /srv/recordings on /dev/md0."));
    assert!(status.text.contains("rather than turning them off"));
    assert_eq!(
        status.jobs,
        ["RAID array md0 is checking its disks (8.5% done)"]
    );
    assert_eq!(assessor.observe(&busy()), Some(status.clone()), "unchanged");
    let idle = || round(vec![], vec![raid_drive()]);
    assert!(assessor.observe(&idle()).is_some(), "one round without it");
    assert_eq!(assessor.observe(&idle()), None, "two: over");
}

#[test]
fn a_raid_rebuild_says_to_let_it_finish() {
    let mut drive = raid_drive();
    drive.devices.push("md1".into());
    let status = LinuxAssessor::default()
        .observe(&round(vec![md("md1", MdAction::Recovery)], vec![drive]))
        .expect("told");
    assert!(status
        .text
        .contains("RAID array md1 is rebuilding onto a disk"));
    assert!(status
        .text
        .contains("Let the RAID finish: it restores the array's redundancy."));
    assert!(!status.text.contains("rather than turning them off"));
}

#[test]
fn work_on_disks_that_hold_no_recordings_is_not_told() {
    let mut assessor = LinuxAssessor::default();
    let jobs = vec![
        md("md7", MdAction::Check),
        Job::Zfs(ZfsScan {
            pool: "tank".into(),
            kind: ZfsScanKind::Scrub,
            done_tenths: None,
        }),
        run(Program::BtrfsScrub, &["/data"]),
        run(Program::XfsFsr, &[]),
        run(Program::E4defrag, &["/home/user"]),
    ];
    for _ in 0..3 {
        assert_eq!(
            assessor.observe(&round(jobs.clone(), vec![raid_drive()])),
            None
        );
    }
    // A network share is reached by none of it.
    let share = drive(
        "/mnt/nas share/rec",
        "/mnt/nas share",
        "nas:/export",
        "nfs4",
        Media::Remote,
    );
    let all = vec![run(Program::Updatedb, &[]), md("md0", MdAction::Check)];
    let mut assessor = LinuxAssessor::default();
    for _ in 0..3 {
        assert_eq!(
            assessor.observe(&round(all.clone(), vec![share.clone()])),
            None
        );
    }
}

#[test]
fn defragmenters_and_scrubs_count_for_their_own_filesystem() {
    let btrfs = drive("/data/rec", "/data", "/dev/sdc1", "btrfs", Media::HardDisk);
    let status = LinuxAssessor::default()
        .observe(&round(
            vec![run(Program::BtrfsScrub, &["/data"])],
            vec![btrfs.clone()],
        ))
        .expect("told");
    assert!(status
        .text
        .contains("a btrfs scrub is reading the whole filesystem"));
    assert!(status.text.contains("btrfs scrub cancel"));
    // Given the device instead of the mount point.
    assert!(LinuxAssessor::default()
        .observe(&round(
            vec![run(Program::BtrfsBalance, &["/dev/sdc1"])],
            vec![btrfs]
        ))
        .is_some());
    let ext4 = raid_drive();
    assert!(LinuxAssessor::default()
        .observe(&round(
            vec![run(Program::E4defrag, &["/srv/recordings/cam-1"])],
            vec![ext4.clone()]
        ))
        .is_some());
    assert!(
        LinuxAssessor::default()
            .observe(&round(vec![run(Program::XfsFsr, &[])], vec![ext4]))
            .is_none(),
        "xfs_fsr leaves ext4 alone"
    );
}

#[test]
fn fstrim_and_updatedb_count_only_when_they_run_long() {
    let mut assessor = LinuxAssessor::default();
    let trim = || round(vec![run(Program::Fstrim, &[])], vec![ssd_drive()]);
    assert_eq!(assessor.observe(&trim()), None, "a moment's trim");
    let status = assessor
        .observe(&trim())
        .expect("still trimming a round later");
    assert!(status
        .text
        .contains("fstrim is trimming the drives' unused space"));
    assert!(status.text.contains("X-fstrim.notrim"));
    assert!(status
        .text
        .contains("Recording drive: /var/lib/rec on /dev/nvme0n1p2."));
    // Seen once, then gone: never told.
    let mut assessor = LinuxAssessor::default();
    assert_eq!(assessor.observe(&trim()), None);
    assert_eq!(assessor.observe(&round(vec![], vec![ssd_drive()])), None);
    assert_eq!(assessor.observe(&trim()), None, "the count started over");
    // Spinning disks are not trimmed.
    let mut assessor = LinuxAssessor::default();
    for _ in 0..3 {
        let hdd = round(vec![run(Program::Fstrim, &[])], vec![raid_drive()]);
        assert_eq!(assessor.observe(&hdd), None);
    }
    // updatedb: over a folder it indexes, not one it leaves out.
    let index = |indexed: bool| {
        let mut drive = raid_drive();
        drive.indexed = indexed;
        round(vec![run(Program::Updatedb, &[])], vec![drive])
    };
    let mut assessor = LinuxAssessor::default();
    assessor.observe(&index(true));
    let status = assessor.observe(&index(true)).expect("told");
    assert!(status.text.contains("PRUNEPATHS in /etc/updatedb.conf"));
    let mut assessor = LinuxAssessor::default();
    for _ in 0..3 {
        assert_eq!(assessor.observe(&index(false)), None);
    }
}

#[test]
fn a_zfs_scrub_of_the_recording_pool_is_told_with_its_progress() {
    let pool = drive("/tank/rec", "/tank/rec", "tank/rec", "zfs", Media::Unknown);
    let scans = parse_zpool_status(ZPOOL_SCRUBBING).unwrap();
    let status = LinuxAssessor::default()
        .observe(&round(
            scans.into_iter().map(Job::Zfs).collect(),
            vec![pool],
        ))
        .expect("told");
    assert!(status
        .text
        .starts_with("Disk maintenance is running on this computer: ZFS pool tank is being scrubbed (24.4% done)."));
    assert!(!status.text.contains("backup"), "another pool");
    assert!(status.text.contains("zpool scrub -p"));
}

#[test]
fn a_recording_folder_whose_drive_is_not_known_counts_and_says_so() {
    let status = LinuxAssessor::default()
        .observe(&round(
            vec![md("md5", MdAction::Check)],
            vec![LinuxDrive::unknown(PathBuf::from("/rec"))],
        ))
        .expect("told");
    assert!(status
        .text
        .contains("Recording drive: /rec (could not tell which drive it is on)."));
}

#[test]
fn scheduled_maintenance_is_a_note_for_the_drives_it_reaches() {
    let timers = |drives: Vec<LinuxDrive>| LinuxObservation {
        jobs: Some(vec![]),
        timers: Some(parse_list_timers(TIMERS)),
        drives,
        mounts: mounts(),
    };
    let note = LinuxAssessor::default()
        .observe(&timers(vec![ssd_drive()]))
        .expect("a note");
    assert_eq!(note.level, Level::Scheduled);
    assert!(note.text.starts_with(
        "Disk maintenance is scheduled on this computer: fstrim.timer (trims the drives' unused space), plocate-updatedb.timer (indexes every file for locate)."
    ));
    assert!(note
        .text
        .contains("When it runs, it can interrupt or slow continuous video recording"));
    assert!(note.text.contains("sudo systemctl edit fstrim.timer"));
    assert!(!note.text.contains("zfs-scrub"), "not on ZFS");
    assert_eq!(note.jobs, ["fstrim.timer", "plocate-updatedb.timer"]);
    // A hard disk left out of the index: neither timer reaches it.
    let mut hdd = raid_drive();
    hdd.indexed = false;
    assert_eq!(LinuxAssessor::default().observe(&timers(vec![hdd])), None);
    let pool = drive("/tank/rec", "/tank/rec", "tank/rec", "zfs", Media::Unknown);
    let mut unindexed_pool = pool;
    unindexed_pool.indexed = false;
    let zfs = LinuxAssessor::default()
        .observe(&timers(vec![unindexed_pool]))
        .expect("the pool's scrub");
    assert!(zfs
        .text
        .contains("zfs-scrub-weekly@tank.timer (scrubs a ZFS pool)"));
    // Timers not known (no systemd): nothing.
    let unknown = LinuxObservation {
        timers: None,
        ..timers(vec![ssd_drive()])
    };
    assert_eq!(LinuxAssessor::default().observe(&unknown), None);
}

#[test]
fn running_maintenance_outranks_the_schedule_and_the_schedule_returns_after() {
    let mut assessor = LinuxAssessor::default();
    let mut busy = round(vec![md("md0", MdAction::Check)], vec![raid_drive()]);
    busy.timers = Some(vec!["mdcheck_start.timer".into()]);
    assert_eq!(
        assessor.observe(&busy).map(|s| s.level),
        Some(Level::Running)
    );
    let mut calm = busy.clone();
    calm.jobs = Some(vec![]);
    assessor.observe(&calm);
    let after = assessor.observe(&calm).expect("the schedule");
    assert_eq!(after.level, Level::Scheduled);
    assert!(after
        .text
        .contains("mdcheck_start.timer (checks RAID arrays)"));
}

#[test]
fn rounds_that_read_nothing_keep_the_finding_twice_then_say_nothing() {
    let mut assessor = LinuxAssessor::default();
    let told = assessor.observe(&round(vec![md("md0", MdAction::Check)], vec![raid_drive()]));
    assert!(told.is_some());
    let failed = LinuxObservation::default();
    assert_eq!(assessor.observe(&failed), told);
    assert_eq!(assessor.observe(&failed), told);
    assert_eq!(assessor.observe(&failed), None);
    assert_eq!(LinuxAssessor::default().observe(&failed), None);
    // No recording drive at all: nothing to protect.
    assert_eq!(
        LinuxAssessor::default().observe(&round(vec![md("md0", MdAction::Check)], vec![])),
        None
    );
}

#[test]
fn the_cache_reads_timers_and_drives_rarely_and_zpool_only_for_zfs() {
    let t0 = Instant::now();
    let roots = vec![PathBuf::from("/tank/rec")];
    let mut cache = LinuxCache::default();
    let first = cache.request(&roots, t0);
    assert!(first.read_timers && first.drives.is_some() && !first.zfs);
    let pool = drive("/tank/rec", "/tank/rec", "tank/rec", "zfs", Media::Unknown);
    let seen = cache.merge(
        &first,
        Some(LinuxReading {
            jobs: Some(vec![]),
            timers: Some(Some(vec!["fstrim.timer".into()])),
            drives: Some((vec![pool.clone()], mounts())),
        }),
        t0,
    );
    assert_eq!(seen.drives, vec![pool]);
    assert_eq!(
        seen.timers.as_deref(),
        Some(&["fstrim.timer".to_owned()][..])
    );
    let next = cache.request(&roots, t0 + POLL);
    assert!(!next.read_timers && next.drives.is_none());
    assert!(next.zfs, "a recording drive is on ZFS");
    assert!(cache.request(&roots, t0 + SCHEDULE_EVERY).read_timers);
    assert!(cache
        .request(&[PathBuf::from("/other")], t0 + POLL)
        .drives
        .is_some());
    // A failed round: nothing known, timers tried again sooner.
    let mut cache = LinuxCache::default();
    let asked = cache.request(&roots, t0);
    assert_eq!(cache.merge(&asked, None, t0), LinuxObservation::default());
    assert!(!cache.request(&roots, t0 + POLL).read_timers);
    assert!(cache.request(&roots, t0 + SCHEDULE_RETRY).read_timers);
}

#[test]
fn the_linux_status_for_the_system_health_page_lists_jobs_and_drives() {
    let status = LinuxAssessor::default()
        .observe(&round(vec![md("md0", MdAction::Check)], vec![raid_drive()]))
        .expect("told");
    let value = status.to_json();
    assert_eq!(value["state"], "running");
    assert_eq!(value["text"], status.text);
    assert_eq!(value["drives"][0]["path"], "/srv/recordings on /dev/md0");
    assert_eq!(value["drives"][0]["media"], "hard_disk");
    assert_eq!(
        value["jobs"][0],
        "RAID array md0 is checking its disks (8.5% done)"
    );
}

/// The whole texts, as the System Health page and the event show them
/// (the UI tests use the same words).
#[test]
fn the_linux_texts_read_in_full() {
    let mut md0 = raid_drive();
    md0.indexed = false;
    let mut check = md("md0", MdAction::Check);
    if let Job::Md(md) = &mut check {
        md.done_tenths = Some(123);
    }
    let running = LinuxAssessor::default()
        .observe(&round(vec![check], vec![md0]))
        .expect("told");
    assert_eq!(
        running.text,
        "Disk maintenance is running on this computer: RAID array md0 is checking its disks \
         (12.3% done). It can interrupt or slow continuous video recording: it keeps the disk \
         busy, so writing video has to wait its turn and can stall. Recording drive: \
         /srv/recordings on /dev/md0. RAID checks keep the array healthy: let this one finish, \
         and schedule them for a quiet time (the mdadm checkarray cron job or the mdcheck \
         timer) rather than turning them off."
    );
    let mut ssd = ssd_drive();
    ssd.root = PathBuf::from("/var/lib/neurowatch");
    ssd.indexed = false;
    let scheduled = LinuxAssessor::default()
        .observe(&LinuxObservation {
            timers: Some(vec!["fstrim.timer".into()]),
            ..round(vec![], vec![ssd])
        })
        .expect("a note");
    assert_eq!(
        scheduled.text,
        "Disk maintenance is scheduled on this computer: fstrim.timer (trims the drives' unused \
         space). When it runs, it can interrupt or slow continuous video recording: it keeps the \
         disk busy, so writing video has to wait its turn and can stall. Recording drive: \
         /var/lib/neurowatch on /dev/nvme0n1p2. fstrim: run it less often or at a quiet time \
         (sudo systemctl edit fstrim.timer), or leave the recording filesystem out by adding \
         the mount option X-fstrim.notrim to it in /etc/fstab."
    );
}
