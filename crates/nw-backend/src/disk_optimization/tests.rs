use super::*;

fn hdd(volume: &str) -> Drive {
    Drive {
        root: PathBuf::from(format!("{volume}NeuroWatch")),
        volume: volume.to_owned(),
        media: Media::HardDisk,
    }
}

fn with_media(volume: &str, media: Media) -> Drive {
    Drive {
        media,
        ..hdd(volume)
    }
}

fn round(defrag: bool, schedule: Option<Schedule>, drives: Vec<Drive>) -> Observation {
    Observation {
        processes: Some(Processes {
            defrag,
            optimize_window: false,
        }),
        service: Some(if defrag {
            Service::Running
        } else {
            Service::NotRunning
        }),
        schedule,
        drives,
    }
}

const WEEKLY: Option<Schedule> = Some(Schedule::Enabled(Some(Frequency::Weekly)));

/// The task's XML as `schtasks /query /xml` prints it (shortened).
fn task_xml(settings: &str) -> String {
    format!(
        r#"<?xml version="1.0" encoding="UTF-16"?>
<Task version="1.6" xmlns="http://schemas.microsoft.com/windows/2004/02/mit/task">
  <RegistrationInfo>
    <URI>\Microsoft\Windows\Defrag\ScheduledDefrag</URI>
  </RegistrationInfo>
  <Triggers>
    <CalendarTrigger>
      <Enabled>false</Enabled>
    </CalendarTrigger>
  </Triggers>
  <Settings>
{settings}
  </Settings>
  <Actions Context="Author">
    <Exec>
      <Command>%windir%\system32\defrag.exe</Command>
      <Arguments>-c -h -o -$</Arguments>
    </Exec>
  </Actions>
</Task>"#
    )
}

#[test]
fn defrag_and_the_optimize_drives_window_are_found_by_file_name_in_any_case() {
    assert_eq!(
        processes_from_names(["System", "svchost.exe", "Defrag.exe"]),
        Processes {
            defrag: true,
            optimize_window: false
        }
    );
    assert_eq!(
        processes_from_names([r"C:\Windows\System32\DEFRAG.EXE", "dfrgui.exe"]),
        Processes {
            defrag: true,
            optimize_window: true
        }
    );
    assert_eq!(
        processes_from_names(["defragger.exe", "mydefrag.exe", "nw-backend.exe"]),
        Processes::default(),
        "only Windows' own programs"
    );
    assert_eq!(
        processes_from_names(Vec::<String>::new()),
        Processes::default()
    );
}

#[test]
fn wide_strings_end_at_their_nul() {
    let mut name = [0u16; 16];
    for (slot, unit) in name.iter_mut().zip("Defrag.exe".encode_utf16()) {
        *slot = unit;
    }
    assert_eq!(wide_to_string(&name), "Defrag.exe");
    let full: Vec<u16> = "abc".encode_utf16().collect();
    assert_eq!(wide_to_string(&full), "abc", "no NUL at all");
}

#[test]
fn the_service_runs_only_in_the_running_state() {
    assert_eq!(service_from_state(4), Service::Running);
    for state in [0, 1, 2, 3, 5, 6, 7, 99] {
        assert_eq!(service_from_state(state), Service::NotRunning, "{state}");
    }
}

#[test]
fn an_enabled_task_is_scheduled_with_its_maintenance_period() {
    let xml = task_xml(
        "    <Enabled>true</Enabled>\n    <MaintenanceSettings>\n      <Period>P7D</Period>\n      <Deadline>P1M</Deadline>\n    </MaintenanceSettings>",
    );
    assert_eq!(parse_task_xml(&xml), WEEKLY);
    for (period, frequency) in [
        ("P1D", Frequency::Daily),
        ("P1W", Frequency::Weekly),
        ("P1M", Frequency::Monthly),
        ("P30D", Frequency::Monthly),
        ("P14D", Frequency::EveryDays(14)),
    ] {
        let xml = task_xml(&format!(
            "<MaintenanceSettings><Period>{period}</Period></MaintenanceSettings>"
        ));
        assert_eq!(
            parse_task_xml(&xml),
            Some(Schedule::Enabled(Some(frequency))),
            "{period}"
        );
    }
}

#[test]
fn a_task_without_its_enabled_element_is_enabled_and_a_trigger_does_not_decide() {
    // The schema's default; the disabled calendar trigger is not the task.
    let xml = task_xml("    <AllowStartOnDemand>true</AllowStartOnDemand>");
    assert_eq!(parse_task_xml(&xml), Some(Schedule::Enabled(None)));
    let odd_period = task_xml("<MaintenanceSettings><Period>PT5M</Period></MaintenanceSettings>");
    assert_eq!(parse_task_xml(&odd_period), Some(Schedule::Enabled(None)));
}

#[test]
fn a_disabled_task_is_disabled() {
    let xml = task_xml(
        "    <Enabled>false</Enabled>\n    <MaintenanceSettings><Period>P7D</Period></MaintenanceSettings>",
    );
    assert_eq!(parse_task_xml(&xml), Some(Schedule::Disabled));
    assert_eq!(
        parse_task_xml(&task_xml("<Enabled>0</Enabled>")),
        Some(Schedule::Disabled)
    );
}

#[test]
fn malformed_or_foreign_output_is_not_known() {
    for text in [
        "",
        "ERROR: The system cannot find the file specified.",
        "ERROR: Access is denied.",
        "<Task><Settings><Enabled>true</Enabled>",
        "<Task><Settings><Enabled>maybe</Enabled></Settings></Task>",
        "<Task></Task>",
        "<html><body>Task</body></html>",
    ] {
        assert_eq!(parse_task_xml(text), None, "{text:?}");
    }
}

#[test]
fn a_missing_task_a_refusal_or_a_failed_run_is_not_known() {
    let xml = task_xml("<Enabled>true</Enabled>");
    assert_eq!(
        schedule_from_schtasks(Some(0), xml.as_bytes()),
        Some(Schedule::Enabled(None))
    );
    // schtasks exits 1 for a task that is not there and for "Access is
    // denied" alike; killed, it has no code.
    assert_eq!(schedule_from_schtasks(Some(1), xml.as_bytes()), None);
    assert_eq!(schedule_from_schtasks(None, xml.as_bytes()), None);
    assert_eq!(
        schedule_from_schtasks(Some(0), b"\xff\xfe\x00garbage"),
        None
    );
}

#[test]
fn output_is_read_as_utf16_with_or_without_its_mark_and_as_utf8() {
    let xml = task_xml("<Enabled>false</Enabled>");
    let utf16: Vec<u8> = xml.encode_utf16().flat_map(u16::to_le_bytes).collect();
    let mut marked = vec![0xFF, 0xFE];
    marked.extend_from_slice(&utf16);
    let mut utf8_marked = "\u{feff}".as_bytes().to_vec();
    utf8_marked.extend_from_slice(xml.as_bytes());
    for bytes in [utf16, marked, xml.clone().into_bytes(), utf8_marked] {
        assert_eq!(decode_output(&bytes), xml);
        assert_eq!(
            schedule_from_schtasks(Some(0), &bytes),
            Some(Schedule::Disabled)
        );
    }
}

#[test]
fn drives_are_hard_disks_ssds_shares_or_not_known() {
    const FIXED: u32 = 3;
    const REMOTE: u32 = 4;
    assert_eq!(media_from(FIXED, Some(true)), Media::HardDisk);
    assert_eq!(media_from(FIXED, Some(false)), Media::SolidState);
    assert_eq!(media_from(FIXED, None), Media::Unknown);
    assert_eq!(media_from(REMOTE, Some(true)), Media::Remote);
    assert!(Media::HardDisk.affected() && Media::Unknown.affected());
    assert!(!Media::SolidState.affected() && !Media::Remote.affected());
    assert!(is_network_path(Path::new(r"\\nas\recordings")));
    assert!(is_network_path(Path::new("//nas/recordings")));
    assert!(is_network_path(Path::new(r"\\?\UNC\nas\recordings")));
    assert!(!is_network_path(Path::new(r"\\?\D:\recordings")));
    assert!(!is_network_path(Path::new(r"\\.\D:")));
    assert!(!is_network_path(Path::new(r"D:\recordings")));
}

#[test]
fn defrag_running_on_a_hard_disk_is_a_warning_until_it_has_stopped_for_two_rounds() {
    let mut assessor = Assessor::default();
    let running = assessor
        .observe(&round(true, WEEKLY, vec![hdd(r"D:\")]))
        .expect("running");
    assert_eq!(running.level, Level::Running);
    assert_eq!(running.drives, vec![hdd(r"D:\")]);
    assert!(running.text.starts_with(
        "Windows disk defragmentation (Optimize Drives) is running on this computer."
    ));
    assert!(running
        .text
        .contains(r"Recording drive: D:\ (a hard disk)."));
    assert!(running
        .text
        .contains("interrupt or slow continuous video recording"));
    assert!(running.text.contains("dfrgui"));
    assert!(running.text.contains("Change settings"));
    assert!(running.text.contains("untick the recording drive"));
    assert!(running.text.contains("ScheduledDefrag"));
    assert!(running
        .text
        .contains("Task Scheduler Library > Microsoft > Windows > Defrag"));
    // Unchanged while it runs.
    assert_eq!(
        assessor.observe(&round(true, WEEKLY, vec![hdd(r"D:\")])),
        Some(running.clone())
    );
    // One round without it: still running (a moment between passes).
    assert_eq!(
        assessor
            .observe(&round(false, WEEKLY, vec![hdd(r"D:\")]))
            .map(|s| s.level),
        Some(Level::Running)
    );
    // Two: over; the schedule is what is left to say.
    let after = assessor
        .observe(&round(false, WEEKLY, vec![hdd(r"D:\")]))
        .expect("scheduled");
    assert_eq!(after.level, Level::Scheduled);
}

#[test]
fn defrag_runs_even_when_its_schedule_is_off_or_unknown() {
    for schedule in [None, Some(Schedule::Disabled)] {
        let mut assessor = Assessor::default();
        assert_eq!(
            assessor
                .observe(&round(true, schedule, vec![hdd(r"E:\")]))
                .map(|s| s.level),
            Some(Level::Running),
            "{schedule:?}"
        );
    }
}

#[test]
fn an_enabled_schedule_alone_is_a_note_naming_how_often() {
    let mut assessor = Assessor::default();
    let note = assessor
        .observe(&round(false, WEEKLY, vec![hdd(r"D:\")]))
        .expect("a note");
    assert_eq!(note.level, Level::Scheduled);
    assert!(note.text.starts_with(
        "Windows disk defragmentation (Optimize Drives) is scheduled to run every week on this computer."
    ));
    assert!(note.text.contains(STEPS));
    let mut assessor = Assessor::default();
    let unknown_period = assessor
        .observe(&round(
            false,
            Some(Schedule::Enabled(None)),
            vec![hdd(r"D:\")],
        ))
        .expect("a note");
    assert!(unknown_period
        .text
        .contains("scheduled to run automatically"));
}

#[test]
fn a_disabled_or_unreadable_schedule_with_nothing_running_says_nothing() {
    for schedule in [Some(Schedule::Disabled), None] {
        let mut assessor = Assessor::default();
        assert_eq!(
            assessor.observe(&round(false, schedule, vec![hdd(r"D:\")])),
            None,
            "{schedule:?}"
        );
    }
}

#[test]
fn ssds_and_network_shares_are_not_warned_about() {
    let mut assessor = Assessor::default();
    let drives = vec![
        with_media(r"C:\", Media::SolidState),
        with_media(r"\\nas\rec", Media::Remote),
    ];
    assert_eq!(assessor.observe(&round(true, WEEKLY, drives.clone())), None);
    assert_eq!(assessor.observe(&round(false, WEEKLY, drives)), None);
    // A hard disk among them is named alone.
    let mixed = vec![with_media(r"C:\", Media::SolidState), hdd(r"D:\")];
    let status = assessor.observe(&round(true, WEEKLY, mixed)).expect("D:");
    assert_eq!(status.drives, vec![hdd(r"D:\")]);
    assert!(!status.text.contains(r"C:\"));
}

#[test]
fn a_drive_whose_kind_cannot_be_told_is_warned_about_and_says_so() {
    let mut assessor = Assessor::default();
    let drives = vec![hdd(r"D:\"), with_media(r"E:\", Media::Unknown)];
    let status = assessor
        .observe(&round(true, None, drives))
        .expect("warned");
    assert!(status.text.contains(
        r"Recording drives: D:\ (a hard disk), E:\ (could not tell whether it is a hard disk or an SSD)."
    ));
}

#[test]
fn without_a_recording_drive_nothing_is_said() {
    let mut assessor = Assessor::default();
    assert_eq!(assessor.observe(&round(true, WEEKLY, vec![])), None);
}

#[test]
fn the_service_alone_counts_after_two_rounds_and_never_while_its_window_is_open() {
    let service_only = |window: bool| Observation {
        processes: Some(Processes {
            defrag: false,
            optimize_window: window,
        }),
        service: Some(Service::Running),
        schedule: Some(Schedule::Disabled),
        drives: vec![hdd(r"D:\")],
    };
    let mut assessor = Assessor::default();
    assert_eq!(assessor.observe(&service_only(false)), None, "one round");
    assert_eq!(
        assessor.observe(&service_only(false)).map(|s| s.level),
        Some(Level::Running)
    );
    // Someone opened Optimize Drives (perhaps to follow the advice).
    let mut assessor = Assessor::default();
    for _ in 0..5 {
        assert_eq!(assessor.observe(&service_only(true)), None);
    }
    // The process list unreadable: the service still counts, after two rounds.
    let mut assessor = Assessor::default();
    let blind = Observation {
        processes: None,
        ..service_only(false)
    };
    assert_eq!(assessor.observe(&blind), None);
    assert!(assessor.observe(&blind).is_some());
}

#[test]
fn rounds_that_read_nothing_keep_the_finding_twice_then_say_nothing() {
    let mut assessor = Assessor::default();
    let running = assessor.observe(&round(true, WEEKLY, vec![hdd(r"D:\")]));
    assert!(running.is_some());
    let failed = Observation::default();
    assert_eq!(assessor.observe(&failed), running, "first failure");
    assert_eq!(assessor.observe(&failed), running, "second failure");
    assert_eq!(assessor.observe(&failed), None, "then not known");
    assert_eq!(assessor.observe(&failed), None);
    // Only the cached schedule known: running is not known, so it is not
    // worn down by failed reads either.
    let mut assessor = Assessor::default();
    let running = assessor.observe(&round(true, WEEKLY, vec![hdd(r"D:\")]));
    let blind = Observation {
        processes: None,
        service: None,
        ..round(false, WEEKLY, vec![hdd(r"D:\")])
    };
    assert_eq!(assessor.observe(&blind), running);
    assert_eq!(assessor.observe(&blind), running);
    assert_eq!(assessor.observe(&blind), None);
    // Nothing ever read: nothing said.
    assert_eq!(Assessor::default().observe(&failed), None);
}

#[test]
fn the_status_for_the_system_health_page_has_its_state_text_and_drives() {
    let mut assessor = Assessor::default();
    let status = assessor
        .observe(&round(true, None, vec![hdd(r"D:\")]))
        .expect("running");
    let value = status.to_json();
    assert_eq!(value["state"], "running");
    assert_eq!(value["text"], status.text);
    assert_eq!(
        value["drives"],
        serde_json::json!([{ "path": r"D:\", "media": "hard_disk" }])
    );
    let note = Assessor::default()
        .observe(&round(
            false,
            WEEKLY,
            vec![with_media(r"D:\", Media::Unknown)],
        ))
        .expect("note");
    assert_eq!(note.to_json()["state"], "scheduled");
    assert_eq!(note.to_json()["drives"][0]["media"], "unknown");
}

#[test]
fn the_cache_reads_the_schedule_and_drives_rarely_and_again_when_locations_change() {
    let t0 = Instant::now();
    let roots = vec![PathBuf::from(r"D:\rec")];
    let mut cache = Cache::default();
    let first = cache.request(&roots, t0);
    assert!(first.read_schedule);
    assert_eq!(first.drives.as_deref(), Some(roots.as_slice()));
    let seen = cache.merge(
        &first,
        Some(Reading {
            processes: Some(Processes::default()),
            service: Some(Service::NotRunning),
            schedule: Some(WEEKLY),
            drives: Some(vec![hdd(r"D:\")]),
        }),
        t0,
    );
    assert_eq!(seen.schedule, WEEKLY);
    assert_eq!(seen.drives, vec![hdd(r"D:\")]);

    let later = t0 + POLL;
    let next = cache.request(&roots, later);
    assert!(!next.read_schedule, "the schedule is kept for hours");
    assert!(next.drives.is_none());
    let seen = cache.merge(
        &next,
        Some(Reading {
            processes: Some(Processes {
                defrag: true,
                optimize_window: false,
            }),
            service: Some(Service::Running),
            schedule: None,
            drives: None,
        }),
        later,
    );
    assert_eq!(seen.schedule, WEEKLY, "kept");
    assert_eq!(seen.drives, vec![hdd(r"D:\")], "kept");

    let moved = vec![PathBuf::from(r"E:\rec")];
    assert_eq!(
        cache.request(&moved, later).drives.as_deref(),
        Some(moved.as_slice())
    );
    assert!(cache.request(&roots, t0 + SCHEDULE_EVERY).read_schedule);
    assert!(cache.request(&roots, t0 + DRIVES_EVERY).drives.is_some());
}

#[test]
fn a_failed_round_reads_nothing_and_a_failed_schedule_is_tried_again_sooner() {
    let t0 = Instant::now();
    let roots = vec![PathBuf::from(r"D:\rec")];
    let mut cache = Cache::default();
    let asked = cache.request(&roots, t0);
    assert_eq!(cache.merge(&asked, None, t0), Observation::default());
    assert!(!cache.request(&roots, t0 + POLL).read_schedule);
    assert!(cache.request(&roots, t0 + SCHEDULE_RETRY).read_schedule);

    let asked = cache.request(&roots, t0 + SCHEDULE_RETRY);
    let seen = cache.merge(
        &asked,
        Some(Reading {
            processes: Some(Processes::default()),
            service: None,
            schedule: Some(None),
            drives: Some(vec![]),
        }),
        t0 + SCHEDULE_RETRY,
    );
    assert_eq!(seen.schedule, None, "asked, not known");
    assert!(
        cache.request(&roots, t0 + SCHEDULE_RETRY * 2).read_schedule,
        "tried again after the retry wait, not six hours"
    );
}

#[tokio::test]
async fn a_probe_that_hangs_or_panics_is_given_up_on_in_time() {
    let started = Instant::now();
    let hung = bounded(
        || {
            std::thread::sleep(Duration::from_secs(3));
            1
        },
        Duration::from_millis(100),
    )
    .await;
    assert_eq!(hung, None);
    assert!(started.elapsed() < Duration::from_secs(2), "not waited for");
    assert_eq!(bounded(|| 7, Duration::from_secs(5)).await, Some(7));
    let panicked: Option<u8> = bounded(|| panic!("probe failed"), Duration::from_secs(5)).await;
    assert_eq!(panicked, None);
}

#[cfg(unix)]
#[test]
fn a_subprocess_is_read_or_killed_at_its_limit() {
    let mut command = std::process::Command::new("sh");
    command.args(["-c", "printf '<Task/>'; exit 3"]);
    assert_eq!(
        run_bounded(command, Duration::from_secs(10), 1024),
        Some((Some(3), b"<Task/>".to_vec()))
    );
    let started = Instant::now();
    let mut command = std::process::Command::new("sleep");
    command.arg("30");
    assert_eq!(run_bounded(command, Duration::from_millis(200), 1024), None);
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "killed at the limit"
    );
    let mut command = std::process::Command::new("sh");
    command.args(["-c", "head -c 5000 /dev/zero"]);
    let (_code, output) = run_bounded(command, Duration::from_secs(10), 100).expect("ran");
    assert_eq!(output.len(), 100, "output capped");
    let missing = std::process::Command::new("/nonexistent/schtasks.exe");
    assert_eq!(run_bounded(missing, Duration::from_secs(1), 1024), None);
}

/// Unit tests never start the check (it would probe this machine), so no
/// finding exists unless a round of the real check ran.
#[tokio::test]
async fn starting_in_tests_probes_nothing_and_reports_nothing() {
    let (tx, rx) = broadcast::channel(1);
    start(rx);
    note_recording_roots(&[PathBuf::from("/srv/recordings")]);
    tokio::task::yield_now().await;
    assert_eq!(current(), None);
    assert_eq!(running_warning(), None);
    assert_eq!(status_json(), None);
    drop(tx);
}

#[tokio::test]
async fn a_round_still_running_is_never_joined_by_another() {
    let rounds = OneAtATime::default();
    let hung = rounds
        .run(
            || std::thread::sleep(Duration::from_millis(600)),
            Duration::from_millis(50),
        )
        .await;
    assert_eq!(hung, None, "given up on");
    assert_eq!(
        rounds.run(|| 1, Duration::from_secs(5)).await,
        None,
        "the hung round still holds its turn"
    );
    tokio::time::sleep(Duration::from_millis(900)).await;
    assert_eq!(rounds.run(|| 2, Duration::from_secs(5)).await, Some(2));
    let panicked: Option<u8> = rounds
        .run(|| panic!("probe failed"), Duration::from_secs(5))
        .await;
    assert_eq!(panicked, None);
    assert_eq!(
        rounds.run(|| 3, Duration::from_secs(5)).await,
        Some(3),
        "a panic gives the turn back"
    );
}

#[test]
fn the_windows_status_names_its_job_for_the_page() {
    let running = Assessor::default()
        .observe(&round(true, None, vec![hdd(r"D:\")]))
        .expect("running");
    assert_eq!(
        running.to_json()["jobs"],
        serde_json::json!(["Optimize Drives"])
    );
    let note = Assessor::default()
        .observe(&round(false, WEEKLY, vec![hdd(r"D:\")]))
        .expect("note");
    assert_eq!(note.jobs, vec![TASK_PATH.to_owned()]);
}

/// A task limited to other drives leaves the recording drive alone: no note.
/// Running is still told (it may have been started by hand).
#[test]
fn a_task_that_names_its_drives_is_a_note_only_for_those() {
    let task = |arguments: &str| {
        parse_task_xml(&format!(
            "<Task><Settings><Enabled>true</Enabled><MaintenanceSettings><Period>P7D</Period>\
             </MaintenanceSettings></Settings><Actions><Exec><Command>defrag.exe</Command>\
             <Arguments>{arguments}</Arguments></Exec></Actions></Task>"
        ))
    };
    let all = Some(Schedule::Enabled(Some(Frequency::Weekly)));
    for every_drive in ["-c -h -o -$", "/C /H", "-e C:", r"C: \\?\Volume{1}\", "-h"] {
        assert_eq!(task(every_drive), all, "{every_drive}");
    }
    let round = |schedule, defrag| Observation {
        processes: Some(Processes {
            defrag,
            optimize_window: false,
        }),
        service: Some(Service::NotRunning),
        schedule,
        drives: vec![Drive {
            root: PathBuf::from(r"E:\Record"),
            volume: r"E:\".to_owned(),
            media: Media::HardDisk,
        }],
    };
    let level = |schedule, defrag| {
        Assessor::default()
            .observe(&round(schedule, defrag))
            .map(|s| s.level)
    };
    assert_eq!(level(task("C: F: -h -o"), false), None);
    assert_eq!(level(task("C: F: -h -o"), true), Some(Level::Running));
    assert_eq!(level(task(r"c: e:\ -o"), false), Some(Level::Scheduled));
    assert_eq!(level(all, false), Some(Level::Scheduled));
}
