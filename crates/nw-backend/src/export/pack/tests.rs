use super::*;
use crate::export::signing::Verdict;

fn temp_dir(name: &str) -> PathBuf {
    let dir =
        std::env::temp_dir().join(format!("nw-pack-{name}-{}", uuid::Uuid::new_v4().simple()));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn camera(id: &str, name: &str, segments: Vec<PlaybackSegment>) -> PackCamera {
    PackCamera {
        id: id.into(),
        name: name.into(),
        segments,
        watermark: None,
        has_onvif: false,
    }
}

fn request(cameras: Vec<PackCamera>, output: Option<PathBuf>) -> PackRequest {
    PackRequest {
        cameras,
        start_ms: 1_000,
        end_ms: 2_000,
        title: "Break-in".into(),
        notes: String::new(),
        format: PackFormat::Folder,
        compatibility: Compatibility::Original,
        burn_timestamp: false,
        source: PackSource {
            kind: "custom".into(),
            event_ids: Vec::new(),
        },
        output,
        recorder_name: "Shop".into(),
        exported_by: "alice".into(),
        events: Vec::new(),
        events_truncated: false,
        clocks: ClockResults::default(),
    }
}

fn segment(path: &str, start_ts: i64, end_ts: i64) -> PlaybackSegment {
    PlaybackSegment {
        path: path.into(),
        start_ts,
        end_ts,
    }
}

#[test]
fn requests_that_cannot_make_a_pack_are_refused() {
    let one = || vec![camera("a", "A", vec![segment("/x.mkv", 0, 5_000)])];
    let refused = |request: PackRequest, expected: &str| {
        let error = request.validate().unwrap_err().to_string();
        assert!(error.contains(expected), "{error}");
    };
    refused(request(Vec::new(), None), "Choose 1 to 16 cameras");
    let many = (0..17)
        .map(|n| camera(&n.to_string(), "C", vec![segment("/x.mkv", 0, 5_000)]))
        .collect();
    refused(request(many, None), "Choose 1 to 16 cameras");
    let mut twice = one();
    twice.extend(one());
    refused(request(twice, None), "chosen twice");
    let mut backwards = request(one(), None);
    backwards.end_ms = backwards.start_ms;
    refused(backwards, "later than its start");
    let mut long = request(one(), None);
    long.title = "x".repeat(MAX_TITLE_CHARS + 1);
    refused(long, "title");
    let mut source = request(one(), None);
    source.source.kind = "other".into();
    refused(source, "source");
    let empty = request(vec![camera("a", "A", Vec::new())], None);
    assert!(matches!(empty.validate(), Err(ExportError::NoRecordings)));
    assert!(request(one(), None).validate().is_ok());
}

/// A pack in its slot of its own: a second is refused, a single export is
/// not, and a restart sees it running.
#[test]
fn one_pack_at_a_time_in_its_own_slot_and_a_restart_never_waits_for_it() {
    let service = ExportService::new();
    let running = Arc::new(PackJob {
        id: "running".into(),
        camera_ids: vec!["a".into()],
        start_ms: 0,
        end_ms: 1,
        created_ms: 0,
        format: PackFormat::Folder,
        path: PathBuf::from("/nonexistent/Evidence"),
        watermarked: false,
        cancel: AtomicBool::new(false),
        full: AtomicBool::new(false),
        progress: AtomicU32::new(0),
        live: Mutex::new(Live {
            step: "exporting",
            step_camera_id: Some("a".into()),
            cameras: Vec::new(),
            warnings: Vec::new(),
        }),
        state: Mutex::new(PackState::Running),
    });
    {
        let mut packs = service.packs.lock().unwrap();
        packs.by_id.insert("running".into(), Arc::clone(&running));
        packs.order.push_back("running".into());
    }
    assert_eq!(service.running(), 0, "the recorder may restart itself");
    let dir = temp_dir("slot");
    let second = request(
        vec![camera("b", "B", vec![segment("/x.mkv", 0, 5_000)])],
        Some(dir.join("Second")),
    );
    match service.start_pack(second) {
        Err(ExportError::Invalid(message)) => assert!(message.contains("Another evidence pack")),
        other => panic!("not refused: {other:?}"),
    }
    assert!(!dir.join("Second").exists());
    let status = service.pack_status("running").unwrap();
    assert_eq!(status.state, "running");
    assert_eq!(status.kind, "evidence_pack");
    assert_eq!(status.step, "exporting");
    assert_eq!(service.pack_list().len(), 1);
    assert!(service.pack_cancel("running"));
    assert!(running.cancelled());
    assert!(!service.pack_cancel("nope"));
    running.finish(PackState::Cancelled);
    assert!(!service.pack_cancel("running"), "ended");
    assert_eq!(service.running(), 0);
    // Backend shutdown stops packs too.
    running.cancel.store(false, Ordering::Relaxed);
    service.cancel_all();
    assert!(running.cancelled());
    // A drive that is almost full stops the pack, and says so.
    running.cancel.store(false, Ordering::Relaxed);
    let space = Space::new(&running);
    space.check(1 << 40);
    assert!(!running.cancelled());
    space.check(1_000_000);
    assert!(running.cancelled() && running.full.load(Ordering::Relaxed));
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn converted_clips_are_expected_larger_than_the_recording() {
    let dir = temp_dir("size");
    let file = dir.join("a.mkv");
    std::fs::write(&file, vec![0_u8; 1_000_000]).unwrap();
    // A minute at about 133 kbit/s.
    let recorded = segment(&file.to_string_lossy(), 0, 60_000);
    let mut asked = request(vec![camera("a", "A", vec![recorded])], None);
    (asked.start_ms, asked.end_ms) = (0, 60_000);
    assert_eq!(asked.estimated_bytes(), 1_000_000, "copied");
    asked.compatibility = Compatibility::H264;
    assert_eq!(asked.estimated_bytes(), 2_000_000, "copied or converted");
    asked.burn_timestamp = true;
    let encoded = u64::from(watermark::export_kbps(1920, 1080)) / 8 * 60_000;
    assert_eq!(asked.estimated_bytes(), encoded);
    assert!(encoded > 10_000_000, "{encoded}");
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn checking_a_packs_files_stops_when_cancelled() {
    let root = temp_dir("stop");
    let files = write_fixture_files(&root);
    let cancel = AtomicBool::new(true);
    assert!(signing::sign_pack(None, &fixture_facts(), &root, &files, &cancel).is_err());
    assert!(!root.join("evidence-pack.manifest.json").exists());
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn old_finished_packs_are_forgotten() {
    let mut packs = PackJobs::default();
    for n in 0..(KEPT_FINISHED + 2) {
        let job = Arc::new(PackJob {
            id: n.to_string(),
            camera_ids: Vec::new(),
            start_ms: 0,
            end_ms: 1,
            created_ms: 0,
            format: PackFormat::Zip,
            path: PathBuf::from(format!("/tmp/{n}.zip")),
            watermarked: false,
            cancel: AtomicBool::new(false),
            full: AtomicBool::new(false),
            progress: AtomicU32::new(0),
            live: Mutex::new(Live {
                step: "finished",
                step_camera_id: None,
                cameras: Vec::new(),
                warnings: Vec::new(),
            }),
            state: Mutex::new(if n == 0 {
                PackState::Running
            } else {
                PackState::Cancelled
            }),
        });
        packs.by_id.insert(job.id.clone(), job);
        packs.order.push_back(n.to_string());
    }
    packs.forget_old();
    assert_eq!(packs.order.len(), KEPT_FINISHED + 1);
    assert_eq!(packs.order.front().map(String::as_str), Some("0"));
}

fn wait_until_finished(service: &ExportService, job_id: &str) -> PackStatus {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(120);
    loop {
        let status = service.pack_status(job_id).expect("pack kept");
        if status.state != "running" || std::time::Instant::now() > deadline {
            return status;
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
}

/// A minute of H.264 a real recorder wrote: no encoder needed to export it.
/// `None` (the test is skipped) where GStreamer lacks what that needs.
fn recorded_segment() -> Option<PlaybackSegment> {
    gstreamer::init().unwrap();
    for factory in ["matroskademux", "parsebin", "h264parse", "mp4mux"] {
        if gstreamer::ElementFactory::find(factory).is_none() {
            eprintln!("skipping: GStreamer element {factory} is not installed");
            return None;
        }
    }
    Some(segment(
        concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../tests/core/fixtures/v0.2.1/rec/cam0/2026-12-01/cam0_1796122529066_0_00000.mkv"
        ),
        1_796_122_529_066,
        1_796_122_589_066,
    ))
}

fn pack_request(dir: &Path, recorded: &PlaybackSegment, format: PackFormat) -> PackRequest {
    let mut asked = request(
        vec![
            camera("cam-1", "Front door", vec![recorded.clone()]),
            camera("cam-2", "Yard", Vec::new()),
        ],
        Some(dir.join("Evidence")),
    );
    asked.format = format;
    asked.start_ms = 1_796_122_531_000;
    asked.end_ms = 1_796_122_534_000;
    asked.events = vec![nw_core::event::EventRecord {
        id: 4,
        camera_id: Some("cam-1".into()),
        kind: nw_core::event::EventKind::Motion,
        source: nw_core::event::EventSource::Builtin,
        start_ms: 1_796_122_532_000,
        end_ms: Some(1_796_122_533_000),
        topic: None,
        score: None,
        zones: Vec::new(),
        bbox: None,
        thumbnail: None,
        detail: None,
        acknowledged: false,
        kept: false,
        detection: false,
        legacy: false,
    }];
    asked
}

#[test]
fn a_pack_folder_holds_every_file_signed_and_notes_a_camera_without_footage() {
    let Some(recorded) = recorded_segment() else {
        return;
    };
    let dir = temp_dir("folder");
    let key = dir.join(signing::KEY_FILE);
    let service = ExportService::new().with_signing_key(key.clone());
    let started = service
        .start_pack(pack_request(&dir, &recorded, PackFormat::Folder))
        .unwrap();
    assert_eq!(started.path, dir.join("Evidence").to_string_lossy());
    let done = wait_until_finished(&service, &started.job_id);
    assert_eq!(done.state, "done", "{:?} {:?}", done.error, done.warnings);
    assert_eq!(done.progress, 1.0);
    let root = dir.join("Evidence");
    let clips: Vec<String> = std::fs::read_dir(root.join("clips"))
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(clips.len(), 1, "{clips:?}");
    assert!(clips[0].starts_with("Front_door_") && clips[0].ends_with(".mp4"));
    assert_eq!(
        done.cameras.iter().map(|c| c.state).collect::<Vec<_>>(),
        ["done", "no_recordings"]
    );
    assert!(done
        .warnings
        .iter()
        .any(|w| w.starts_with("Yard: No recordings")));
    let Some(signing::SignatureStatus::Signed { fingerprint, .. }) = &done.signature else {
        panic!("not signed: {:?}", done.signature);
    };
    // Every file, manifest and signature included.
    let files = layout::files_in(&root).unwrap();
    assert_eq!(done.file_count, Some(files.len()));
    for expected in [
        "summary.json",
        "summary.txt",
        signing::PACK_MANIFEST,
        signing::PACK_SIGNATURE,
    ] {
        assert!(
            files.iter().any(|f| f == expected),
            "{expected} in {files:?}"
        );
    }
    let verified = service.verify(&root);
    assert_eq!(verified.status, Verdict::Valid, "{}", verified.detail);
    assert_eq!(verified.fingerprint.as_deref(), Some(fingerprint.as_str()));
    let summary: serde_json::Value =
        serde_json::from_slice(&std::fs::read(root.join("summary.json")).unwrap()).unwrap();
    assert_eq!(summary["incident"]["title"], "Break-in");
    assert_eq!(summary["exported_by"], "alice");
    assert_eq!(summary["cameras"][0]["name"], "Front door");
    assert_eq!(summary["cameras"][0]["video"], "copied");
    assert_eq!(summary["cameras"][0]["codec_recorded"], "h264");
    assert_eq!(summary["cameras"][0]["clock"]["state"], "not_checked");
    assert_eq!(summary["cameras"][1]["clip"], serde_json::Value::Null);
    assert_eq!(summary["events"][0]["id"], 4);
    // The contact sheet, when this computer can decode the recording.
    let has_sheet = root.join(contact_sheet::FILE).is_file();
    assert_eq!(summary["contact_sheet"].is_string(), has_sheet);
    assert_eq!(summary["contact_sheet_note"].is_string(), !has_sheet);
    if !has_sheet {
        eprintln!(
            "note: no contact sheet here: {}",
            summary["contact_sheet_note"]
        );
    }
    if has_sheet {
        let sheet = image::open(root.join(contact_sheet::FILE)).unwrap();
        assert!(sheet.width() >= contact_sheet::TILE_WIDTH);
    }
    let manifest = verified.manifest.unwrap();
    assert_eq!(
        manifest["cameras"][1],
        serde_json::json!({"id": "cam-2", "name": "Yard", "clip": null})
    );
    assert!(!dir.join(".Evidence.evidence-pack.part").exists());
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn a_pack_archive_is_written_whole_and_verifies() {
    let Some(recorded) = recorded_segment() else {
        return;
    };
    let dir = temp_dir("zip");
    let service = ExportService::new().with_signing_key(dir.join(signing::KEY_FILE));
    let started = service
        .start_pack(pack_request(&dir, &recorded, PackFormat::Zip))
        .unwrap();
    assert_eq!(started.path, dir.join("Evidence.zip").to_string_lossy());
    let done = wait_until_finished(&service, &started.job_id);
    assert_eq!(done.state, "done", "{:?} {:?}", done.error, done.warnings);
    let archive = dir.join("Evidence.zip");
    assert_eq!(
        done.size_bytes,
        Some(std::fs::metadata(&archive).unwrap().len())
    );
    let verified = service.verify(&archive);
    assert_eq!(verified.status, Verdict::Valid, "{}", verified.detail);
    assert_eq!(verified.container, Some("zip"));
    // Only the archive is left.
    let left: Vec<String> = std::fs::read_dir(&dir)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|name| name != signing::KEY_FILE)
        .collect();
    assert_eq!(left, ["Evidence.zip"]);
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn a_cancelled_or_failed_pack_leaves_nothing_behind() {
    let dir = temp_dir("cancel");
    let service = ExportService::new();
    // A recording that cannot be read: no clip, so the pack fails.
    let unreadable = request(
        vec![camera(
            "a",
            "A",
            vec![segment(
                &dir.join("missing.mkv").to_string_lossy(),
                0,
                5_000,
            )],
        )],
        Some(dir.join("Failed")),
    );
    let started = service.start_pack(unreadable).unwrap();
    let failed = wait_until_finished(&service, &started.job_id);
    assert_eq!(failed.state, "failed");
    assert!(failed.error.unwrap().contains("No clip could be made"));
    assert_eq!(failed.cameras[0].state, "failed");
    assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 0, "nothing left");

    if let Some(recorded) = recorded_segment() {
        let started = service
            .start_pack(pack_request(&dir, &recorded, PackFormat::Zip))
            .unwrap();
        assert!(service.pack_cancel(&started.job_id));
        let cancelled = wait_until_finished(&service, &started.job_id);
        assert_eq!(cancelled.state, "cancelled", "{:?}", cancelled.error);
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 0, "nothing left");
    }
    std::fs::remove_dir_all(dir).unwrap();
}

/// Without a hardware or system H.264 encoder a watermarked camera is left
/// out (and noted), never exported without its watermark; the rest of the
/// pack is still made.
#[test]
fn a_watermarked_camera_without_an_encoder_is_left_out_not_unwatermarked() {
    let Some(recorded) = recorded_segment() else {
        return;
    };
    if crate::streams::transcode::ENCODERS
        .iter()
        .any(|e| gstreamer::ElementFactory::find(e.factory).is_some())
    {
        eprintln!("skipping: this computer has a hardware H.264 encoder");
        return;
    }
    let dir = temp_dir("watermark");
    let mut asked = pack_request(&dir, &recorded, PackFormat::Folder);
    let mut marked = camera("cam-3", "Till", vec![recorded.clone()]);
    marked.watermark = Some(Watermark {
        camera_name: "Till".into(),
        site_name: "Shop".into(),
        user: "alice".into(),
        made_ms: 0,
        made: Made::Export,
        position: Position::TopLeft,
        opacity: 80,
    });
    asked.cameras.push(marked);
    // Play anywhere: H.264 recordings are still copied without an encoder.
    asked.compatibility = Compatibility::H264;
    let service = ExportService::new();
    let started = service.start_pack(asked).unwrap();
    assert!(started.watermarked);
    let done = wait_until_finished(&service, &started.job_id);
    assert_eq!(done.state, "done", "{:?}", done.error);
    let till = done.cameras.iter().find(|c| c.id == "cam-3").unwrap();
    assert_eq!(till.state, "skipped");
    assert!(
        till.note.as_deref().unwrap().contains("watermarked"),
        "{till:?}"
    );
    let root = dir.join("Evidence");
    let clips = std::fs::read_dir(root.join("clips")).unwrap().count();
    assert_eq!(clips, 1, "only the unwatermarked camera's clip");
    assert!(matches!(
        done.signature,
        Some(signing::SignatureStatus::Unsigned { .. })
    ));
    // Unsigned, but the checksums are there.
    assert!(root.join(signing::PACK_MANIFEST).is_file());
    assert_eq!(signing::verify(&root, None).status, Verdict::Unsigned);
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn an_unsigned_reason_is_given_when_the_key_cannot_be_used() {
    let Some(recorded) = recorded_segment() else {
        return;
    };
    let dir = temp_dir("bad-key");
    let key = dir.join(signing::KEY_FILE);
    nw_analytics_sdk::secrets::write(&key, b"NeuroWatch export signing key v1", &[7; 31], false)
        .unwrap();
    let service = ExportService::new().with_signing_key(key);
    let started = service
        .start_pack(pack_request(&dir, &recorded, PackFormat::Folder))
        .unwrap();
    let done = wait_until_finished(&service, &started.job_id);
    assert_eq!(done.state, "done", "the footage is saved anyway");
    match &done.signature {
        Some(signing::SignatureStatus::Unsigned { reason }) => {
            assert!(reason.contains("signing key"), "{reason}")
        }
        other => panic!("{other:?}"),
    }
    assert!(done
        .warnings
        .iter()
        .any(|w| w.starts_with("The pack is not signed")));
    std::fs::remove_dir_all(dir).unwrap();
}

/// The evidence pack the standalone verifier's tests read
/// (`tests/ui/test_verify_export_script.py`): small synthetic files, signed
/// with the test key of the signed export fixture.
const PACK_FIXTURE: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../tests/fixtures/evidence-pack"
);
const PACK_ZIP_FIXTURE: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../tests/fixtures/evidence-pack.zip"
);
/// The fixtures' key: a test key, never a recorder's.
const FIXTURE_SEED: [u8; 32] = [1; 32];

fn write_fixture_files(root: &Path) -> Vec<String> {
    std::fs::create_dir_all(root.join(layout::CLIPS)).unwrap();
    std::fs::write(
        root.join("clips/Front_door_2026-12-26_10-55-00.mp4"),
        b"\0\0\0\x18ftypisom synthetic clip for the verifier tests",
    )
    .unwrap();
    std::fs::write(
        root.join("clips/Front_door_2026-12-26_10-55-00.analytics.jsonl"),
        b"{\"box\":[0.1,0.2,0.3,0.4]}\n",
    )
    .unwrap();
    std::fs::write(
        root.join("clips/Yard_2026-12-26_10-55-00.mp4"),
        b"another synthetic clip",
    )
    .unwrap();
    std::fs::write(
        root.join("summary.json"),
        b"{\"format\":\"neurowatch-evidence-pack-summary\"}\n",
    )
    .unwrap();
    std::fs::write(
        root.join("summary.txt"),
        b"NeuroWatch evidence pack (test fixture)\n",
    )
    .unwrap();
    layout::files_in(root).unwrap()
}

fn fixture_facts() -> signing::PackFacts {
    signing::PackFacts {
        recorder_name: "Test Site".into(),
        title: "Test incident".into(),
        notes: "Synthetic files".into(),
        requested_start_ms: 1_798_282_500_000,
        requested_end_ms: 1_798_282_800_000,
        time_zone: "Europe/Berlin".into(),
        cameras: vec![
            serde_json::json!({"id": "cam-1", "name": "Front door",
                "clip": "clips/Front_door_2026-12-26_10-55-00.mp4"}),
            serde_json::json!({"id": "cam-2", "name": "Yard",
                "clip": "clips/Yard_2026-12-26_10-55-00.mp4"}),
            serde_json::json!({"id": "cam-3", "name": "Garage", "clip": null}),
        ],
        exported_at_ms: 1_798_283_000_000,
    }
}

#[test]
#[ignore = "writes the shared fixtures"]
fn write_evidence_pack_fixture() {
    let root = PathBuf::from(PACK_FIXTURE);
    let _ = std::fs::remove_dir_all(&root);
    let key = ed25519_dalek::SigningKey::from_bytes(&FIXTURE_SEED);
    let files = write_fixture_files(&root);
    signing::sign_pack(
        Some(&key),
        &fixture_facts(),
        &root,
        &files,
        &AtomicBool::new(false),
    )
    .unwrap();
    // The archive: the same files, archived from a copy (archiving removes
    // what it archived).
    let copy = temp_dir("fixture");
    let files = write_fixture_files(&copy);
    signing::sign_pack(
        Some(&key),
        &fixture_facts(),
        &copy,
        &files,
        &AtomicBool::new(false),
    )
    .unwrap();
    let archive = PathBuf::from(PACK_ZIP_FIXTURE);
    let _ = std::fs::remove_file(&archive);
    let all = layout::files_in(&copy).unwrap();
    zip::archive(
        &copy,
        &all,
        &archive,
        fixture_facts().exported_at_ms,
        &AtomicBool::new(false),
        &mut |_| {},
    )
    .unwrap();
    std::fs::remove_dir_all(copy).unwrap();
}

#[test]
fn the_shared_evidence_pack_fixtures_verify() {
    let key = ed25519_dalek::SigningKey::from_bytes(&FIXTURE_SEED).verifying_key();
    for path in [
        PathBuf::from(PACK_FIXTURE),
        PathBuf::from(PACK_FIXTURE).join(signing::PACK_MANIFEST),
        PathBuf::from(PACK_FIXTURE).join("clips/Yard_2026-12-26_10-55-00.mp4"),
        PathBuf::from(PACK_ZIP_FIXTURE),
    ] {
        let verified = signing::verify(&path, Some(&key));
        assert_eq!(
            verified.status,
            Verdict::Valid,
            "{path:?}: {}",
            verified.detail
        );
        assert_eq!(verified.files.len(), 5);
        assert_eq!(
            verified.manifest.unwrap()["incident"]["title"],
            "Test incident"
        );
    }
}
