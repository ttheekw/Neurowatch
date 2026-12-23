//! Where an official plugin's running copy came from, decided from fixed
//! facts; and the peer check and the hello over one connection.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)] // test code
use super::*;
use std::collections::HashMap;

const HASH: [u8; 32] = [7; 32];
const RUNNING: (u64, u64) = (1, 42);

fn facts(kind: FileKind, owner: u32, mode: u32, inode: u64) -> FileFacts {
    FileFacts {
        kind,
        owner,
        mode,
        device: RUNNING.0,
        inode,
    }
}

fn peer(image: &str) -> PeerProcess {
    PeerProcess {
        pid: 1234,
        same_user: true,
        image: Some(PathBuf::from(image)),
        image_sha256: Some(HASH),
        deleted: false,
        image_file: Some(facts(FileKind::File, 0, 0o100_755, RUNNING.1)),
    }
}

/// Files by path, as given.
#[derive(Default, Clone)]
struct FakeFiles(HashMap<PathBuf, FileFacts>);

impl FakeFiles {
    fn with(mut self, path: &str, facts: FileFacts) -> Self {
        self.0.insert(PathBuf::from(path), facts);
        self
    }

    /// A sound package for `binary`: root-owned, 0755, the running file.
    fn package(binary: &str) -> Self {
        let dir = |owner| facts(FileKind::Directory, owner, 0o40_755, 9);
        Self::default()
            .with("/", dir(0))
            .with("/opt", dir(0))
            .with(&format!("/opt/{binary}"), dir(0))
            .with(&format!("/opt/{binary}/bin"), dir(0))
            .with(
                &format!("/opt/{binary}/bin/{binary}"),
                facts(FileKind::File, 0, 0o100_755, RUNNING.1),
            )
    }
}

impl Files for FakeFiles {
    fn facts(&self, path: &Path) -> Option<FileFacts> {
        self.0.get(path).copied()
    }
}

/// Receipts NeuroWatch kept: (plugin, version, hash).
struct Receipts(Vec<(OfficialPlugin, &'static str, [u8; 32])>);

impl ReceiptLookup for Receipts {
    fn receipt(&self, plugin: OfficialPlugin, version: Option<&str>) -> Option<Receipt> {
        self.0
            .iter()
            .find(|(p, v, _)| *p == plugin && version.is_none_or(|version| version == *v))
            .map(|(_, version, hash)| Receipt {
                version: (*version).to_owned(),
                binary_sha256: *hash,
            })
    }
}

const MANAGED: &str = "/home/ann/.local/share/neurowatch/plugins";

fn linux() -> InstallPlaces {
    InstallPlaces::Linux(LinuxPlaces {
        managed_root: Some(PathBuf::from(MANAGED)),
        package_root: PathBuf::from("/"),
        trusted_owner: 0,
    })
}

fn official(plugin: OfficialPlugin, source: InstallSource) -> Provenance {
    Provenance::Official { plugin, source }
}

fn manual_because(reason: &str) -> Provenance {
    Provenance::Manual {
        reason: reason.to_owned(),
    }
}

#[test]
fn linux_copies_are_told_apart_by_where_they_run_from() {
    let receipts = Receipts(vec![
        (OfficialPlugin::Motion, "0.2.3", HASH),
        (OfficialPlugin::Detect, "0.1.1", [9; 32]),
    ]);
    let motion = FakeFiles::package("nw-motion");
    let detect = FakeFiles::package("nw-detect");
    let managed = |rest: &str| format!("{MANAGED}/{rest}");
    let cases: Vec<(&str, PeerProcess, &str, &FakeFiles, Provenance)> = vec![
        (
            "managed copy matching its receipt",
            peer(&managed("nw-motion/0.2.3/nw-motion/bin/nw-motion")),
            "nw.motion",
            &motion,
            official(
                OfficialPlugin::Motion,
                InstallSource::RecorderManaged {
                    version: "0.2.3".into(),
                },
            ),
        ),
        (
            "managed copy that changed since",
            peer(&managed("nw-detect/0.1.1/nw-detect/bin/nw-detect")),
            "nw.detect",
            &detect,
            manual_because(CHANGED),
        ),
        (
            "managed folder of a version with no receipt",
            peer(&managed("nw-motion/0.9.0/nw-motion/bin/nw-motion")),
            "nw.motion",
            &motion,
            manual_because(NO_RECEIPT),
        ),
        (
            "managed root, not the managed layout",
            peer(&managed("nw-motion/0.2.3/bin/nw-motion")),
            "nw.motion",
            &motion,
            manual_because(NOT_INSTALLED),
        ),
        (
            "managed root, a version name that is not one",
            peer(&managed("nw-motion/.hidden/nw-motion/bin/nw-motion")),
            "nw.motion",
            &motion,
            manual_because(NOT_INSTALLED),
        ),
        (
            "Motion package",
            peer("/opt/nw-motion/bin/nw-motion"),
            "nw.motion",
            &motion,
            official(OfficialPlugin::Motion, InstallSource::LinuxPackage),
        ),
        (
            "Detect package",
            peer("/opt/nw-detect/bin/nw-detect"),
            "nw.detect",
            &detect,
            official(OfficialPlugin::Detect, InstallSource::LinuxPackage),
        ),
        (
            "the other plugin's package",
            peer("/opt/nw-detect/bin/nw-detect"),
            "nw.motion",
            &detect,
            manual_because("The program behind this plugin is not NeuroWatch Motion"),
        ),
        (
            "the other plugin's managed copy",
            peer(&managed("nw-motion/0.2.3/nw-motion/bin/nw-motion")),
            "nw.detect",
            &motion,
            manual_because("The program behind this plugin is not NeuroWatch Detect"),
        ),
        (
            "portable copy run by hand",
            peer("/home/ann/Downloads/nw-motion-linux-x86_64/nw-motion"),
            "nw.motion",
            &motion,
            manual_because(NOT_INSTALLED),
        ),
        (
            "build folder",
            peer("/home/ann/src/Neurowatch-Motion/target/release/nw-motion"),
            "nw.motion",
            &motion,
            manual_because(NOT_INSTALLED),
        ),
        (
            "renamed program",
            peer("/opt/nw-motion/bin/motion"),
            "nw.motion",
            &motion,
            manual_because(NOT_INSTALLED),
        ),
        (
            "not an official plugin",
            peer("/opt/nw-motion/bin/nw-motion"),
            "nw.test",
            &motion,
            manual_because(NOT_OFFICIAL),
        ),
        (
            "another user's process",
            PeerProcess {
                same_user: false,
                image: None,
                image_sha256: None,
                image_file: None,
                ..peer("/opt/nw-motion/bin/nw-motion")
            },
            "nw.motion",
            &motion,
            manual_because(OTHER_USER),
        ),
        (
            "deleted since it started",
            PeerProcess {
                deleted: true,
                ..peer("/opt/nw-motion/bin/nw-motion")
            },
            "nw.motion",
            &motion,
            manual_because(REPLACED),
        ),
        (
            "program unreadable",
            PeerProcess {
                image: None,
                ..peer("/opt/nw-motion/bin/nw-motion")
            },
            "nw.motion",
            &motion,
            manual_because(UNREADABLE),
        ),
        (
            "managed copy whose hash could not be read",
            PeerProcess {
                image_sha256: None,
                ..peer(&managed("nw-motion/0.2.3/nw-motion/bin/nw-motion"))
            },
            "nw.motion",
            &motion,
            manual_because(UNREADABLE),
        ),
    ];
    for (name, peer, id, files, expected) in cases {
        assert_eq!(
            classify(&peer, id, &linux(), &receipts, files),
            expected,
            "{name}"
        );
    }
}

#[test]
fn a_package_must_be_roots_and_unwritable_by_others_all_the_way_down() {
    let path = "/opt/nw-motion/bin/nw-motion";
    let dir = |owner, mode| facts(FileKind::Directory, owner, mode, 9);
    let file = |owner, mode, inode| facts(FileKind::File, owner, mode, inode);
    let link = facts(FileKind::Symlink, 0, 0o120_777, 9);
    let cases: Vec<(&str, FakeFiles, &str)> = vec![
        (
            "group-writable program",
            FakeFiles::package("nw-motion").with(path, file(0, 0o100_775, RUNNING.1)),
            WRITABLE,
        ),
        (
            "world-writable program",
            FakeFiles::package("nw-motion").with(path, file(0, 0o100_757, RUNNING.1)),
            WRITABLE,
        ),
        (
            "group-writable bin",
            FakeFiles::package("nw-motion").with("/opt/nw-motion/bin", dir(0, 0o40_775)),
            WRITABLE,
        ),
        (
            "world-writable /opt",
            FakeFiles::package("nw-motion").with("/opt", dir(0, 0o41_777)),
            WRITABLE,
        ),
        (
            "program owned by a user",
            FakeFiles::package("nw-motion").with(path, file(1000, 0o100_755, RUNNING.1)),
            NOT_SYSTEM_OWNED,
        ),
        (
            "folder owned by a user",
            FakeFiles::package("nw-motion").with("/opt/nw-motion", dir(1000, 0o40_755)),
            NOT_SYSTEM_OWNED,
        ),
        (
            "root folder owned by a user",
            FakeFiles::package("nw-motion").with("/", dir(1000, 0o40_755)),
            NOT_SYSTEM_OWNED,
        ),
        (
            "a link in the path",
            FakeFiles::package("nw-motion").with("/opt/nw-motion/bin", link),
            LINKED,
        ),
        (
            "the program is a link",
            FakeFiles::package("nw-motion").with(path, link),
            LINKED,
        ),
        (
            "another file at the path than the one running",
            FakeFiles::package("nw-motion").with(path, file(0, 0o100_755, RUNNING.1 + 1)),
            NOT_THE_INSTALLED_FILE,
        ),
        (
            "a folder missing",
            {
                let mut files = FakeFiles::package("nw-motion");
                files.0.remove(Path::new("/opt/nw-motion"));
                files
            },
            UNREADABLE,
        ),
    ];
    for (name, files, reason) in cases {
        assert_eq!(
            classify(&peer(path), "nw.motion", &linux(), &NoReceipts, &files),
            manual_because(reason),
            "{name}"
        );
    }
    // Without the running file's identity, the package cannot be matched.
    assert_eq!(
        classify(
            &PeerProcess {
                image_file: None,
                ..peer(path)
            },
            "nw.motion",
            &linux(),
            &NoReceipts,
            &FakeFiles::package("nw-motion")
        ),
        manual_because(UNREADABLE)
    );
}

#[test]
fn without_a_data_folder_nothing_is_recorder_managed() {
    let places = InstallPlaces::Linux(LinuxPlaces {
        managed_root: None,
        package_root: PathBuf::from("/"),
        trusted_owner: 0,
    });
    let receipts = Receipts(vec![(OfficialPlugin::Motion, "0.2.3", HASH)]);
    assert_eq!(
        classify(
            &peer(&format!(
                "{MANAGED}/nw-motion/0.2.3/nw-motion/bin/nw-motion"
            )),
            "nw.motion",
            &places,
            &receipts,
            &FakeFiles::package("nw-motion")
        ),
        manual_because(NOT_INSTALLED)
    );
}

#[test]
fn version_folders() {
    for good in ["0.2.3", "1.0.0-rc.1", "0.3.0+build.5", "v1", "2026_12"] {
        assert!(valid_version(good), "{good}");
    }
    let long = "1".repeat(65);
    for bad in [
        "",
        ".",
        "..",
        ".hidden",
        "-1",
        "a b",
        "1/2",
        "é",
        long.as_str(),
    ] {
        assert!(!valid_version(bad), "{bad}");
    }
}

const PROGRAMS: &str = r"C:\Users\Ann\AppData\Local\Programs";

fn windows() -> InstallPlaces {
    InstallPlaces::Windows(WindowsPlaces {
        programs: Some(PROGRAMS.into()),
    })
}

#[test]
fn windows_copies_are_told_apart_by_where_they_run_from() {
    let installed = r"\\?\C:\Users\Ann\AppData\Local\Programs\NeuroWatch Motion\bin\nw-motion.exe";
    let detect = r"\\?\C:\Users\Ann\AppData\Local\Programs\NeuroWatch Detect\bin\nw-detect.exe";
    let cased = r"\\?\c:\users\ann\appdata\local\programs\neurowatch motion\BIN\NW-MOTION.EXE";
    let no_receipt: &dyn ReceiptLookup = &NoReceipts;
    let matching: &dyn ReceiptLookup = &Receipts(vec![
        (OfficialPlugin::Motion, "0.2.3", HASH),
        (OfficialPlugin::Detect, "0.1.1", HASH),
    ]);
    let motion_only: &dyn ReceiptLookup = &Receipts(vec![(OfficialPlugin::Motion, "0.2.3", HASH)]);
    let stale: &dyn ReceiptLookup = &Receipts(vec![(OfficialPlugin::Motion, "0.2.2", [1; 32])]);
    let unhashed = PeerProcess {
        image_sha256: None,
        ..peer(installed)
    };
    let managed = |plugin, version: &str| {
        official(
            plugin,
            InstallSource::RecorderManaged {
                version: version.into(),
            },
        )
    };
    let cases: Vec<(&str, PeerProcess, &str, &dyn ReceiptLookup, Provenance)> = vec![
        (
            "installed by NeuroWatch, matching its receipt",
            peer(installed),
            "nw.motion",
            matching,
            managed(OfficialPlugin::Motion, "0.2.3"),
        ),
        (
            "installed by NeuroWatch, path in another case",
            peer(cased),
            "nw.motion",
            matching,
            managed(OfficialPlugin::Motion, "0.2.3"),
        ),
        (
            "Detect installed by NeuroWatch",
            peer(detect),
            "nw.detect",
            matching,
            managed(OfficialPlugin::Detect, "0.1.1"),
        ),
        // The install folder is the user's own: where the program runs from
        // proves nothing about its contents without a matching receipt.
        (
            "the plugin's own installer's copy: no receipt",
            peer(installed),
            "nw.motion",
            no_receipt,
            manual_because(NO_RECEIPT),
        ),
        (
            "no receipt, path in another case",
            peer(cased),
            "nw.motion",
            no_receipt,
            manual_because(NO_RECEIPT),
        ),
        (
            "Detect from its own installer, only Motion's receipt",
            peer(detect),
            "nw.detect",
            motion_only,
            manual_because(NO_RECEIPT),
        ),
        (
            "a receipt from before the installer ran over it",
            peer(installed),
            "nw.motion",
            stale,
            manual_because(NOT_THE_COPY_INSTALLED),
        ),
        (
            "a receipt, but the program could not be hashed",
            unhashed.clone(),
            "nw.motion",
            matching,
            manual_because(UNREADABLE),
        ),
        (
            "no receipt, and the program could not be hashed",
            unhashed,
            "nw.motion",
            no_receipt,
            manual_because(NO_RECEIPT),
        ),
        (
            "the other plugin's program",
            peer(detect),
            "nw.motion",
            matching,
            manual_because("The program behind this plugin is not NeuroWatch Motion"),
        ),
        (
            "portable zip run by hand, even with the receipt's hash",
            peer(r"\\?\C:\Users\Ann\Downloads\nw-motion-windows-x86_64\nw-motion.exe"),
            "nw.motion",
            matching,
            manual_because(NOT_INSTALLED),
        ),
        (
            "another user's install folder",
            peer(r"\\?\C:\Users\Bob\AppData\Local\Programs\NeuroWatch Motion\bin\nw-motion.exe"),
            "nw.motion",
            matching,
            manual_because(NOT_INSTALLED),
        ),
        (
            "machine-wide folder",
            peer(r"\\?\C:\Program Files\NeuroWatch Motion\bin\nw-motion.exe"),
            "nw.motion",
            matching,
            manual_because(NOT_INSTALLED),
        ),
        (
            "another user's process",
            PeerProcess {
                same_user: false,
                image: None,
                image_sha256: None,
                ..peer(installed)
            },
            "nw.motion",
            matching,
            manual_because(OTHER_USER),
        ),
    ];
    for (name, peer, id, receipts, expected) in cases {
        assert_eq!(
            classify(&peer, id, &windows(), receipts, &FakeFiles::default()),
            expected,
            "{name}"
        );
    }
    let nowhere = InstallPlaces::Windows(WindowsPlaces { programs: None });
    assert_eq!(
        classify(
            &peer(installed),
            "nw.motion",
            &nowhere,
            matching,
            &FakeFiles::default()
        ),
        manual_because(NOT_INSTALLED)
    );
}

#[test]
fn windows_paths_compare_without_prefix_or_case() {
    assert_eq!(
        windows_path_key(r"\\?\C:\Users\Ann\nw-motion.exe"),
        r"c:\users\ann\nw-motion.exe"
    );
    assert_eq!(
        windows_path_key(r"\\?\UNC\server\share\nw-motion.exe"),
        r"\\server\share\nw-motion.exe"
    );
    assert_eq!(windows_path_key("C:/Users/Ann/"), r"c:\users\ann");
}

#[test]
fn a_peer_that_could_not_be_read_stays_manual() {
    assert_eq!(
        provenance(
            &Err("The plugin's process has ended".into()),
            "nw.motion",
            &linux(),
            &NoReceipts,
            &FakeFiles::package("nw-motion")
        ),
        manual_because("The plugin's process has ended")
    );
    assert_eq!(
        provenance(
            &Ok(peer("/opt/nw-motion/bin/nw-motion")),
            "nw.motion",
            &InstallPlaces::Unsupported,
            &NoReceipts,
            &FakeFiles::default()
        ),
        manual_because(UNSUPPORTED)
    );
}

#[test]
fn official_plugins_by_manifest_id() {
    assert_eq!(
        OfficialPlugin::from_manifest_id("nw.motion"),
        Some(OfficialPlugin::Motion)
    );
    assert_eq!(
        OfficialPlugin::from_manifest_id("nw.detect"),
        Some(OfficialPlugin::Detect)
    );
    for other in ["nw.counter", "nw.motion.extra", "NW.MOTION", ""] {
        assert_eq!(OfficialPlugin::from_manifest_id(other), None, "{other}");
    }
    for plugin in OfficialPlugin::ALL {
        assert_eq!(
            OfficialPlugin::from_manifest_id(plugin.manifest_id()),
            Some(plugin)
        );
    }
}

#[test]
fn hashing_is_sha256_and_stops_at_its_limit() {
    let abc = sha256_limited(&b"abc"[..], 3).unwrap().unwrap();
    assert_eq!(
        abc[..4],
        [0xba, 0x78, 0x16, 0xbf],
        "SHA-256(\"abc\") starts ba7816bf"
    );
    assert_eq!(sha256_limited(&b"abcd"[..], 3).unwrap(), None);
    assert!(sha256_limited(&b""[..], 0).unwrap().is_some());
}

#[cfg(target_os = "linux")]
#[test]
fn the_places_for_this_user_are_the_data_folder_and_opt() {
    let InstallPlaces::Linux(places) = InstallPlaces::for_this_user() else {
        panic!("Linux places");
    };
    assert_eq!(places.package_root, PathBuf::from("/"));
    assert_eq!(places.trusted_owner, 0);
    let root = places.managed_root.expect("a data folder");
    assert!(root.ends_with("neurowatch/plugins"), "{}", root.display());
}

#[cfg(unix)]
#[test]
fn a_path_resolves_through_its_existing_part() {
    let dir = std::env::temp_dir().join(format!(
        "nw-provenance-resolve-{}",
        uuid::Uuid::new_v4().simple()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let dir = std::fs::canonicalize(&dir).unwrap();
    let real = dir.join("real");
    std::fs::create_dir_all(&real).unwrap();
    let link = dir.join("link");
    std::os::unix::fs::symlink(&real, &link).unwrap();

    assert_eq!(resolved(link.clone()), real);
    // Parts not created yet follow the resolved existing part.
    assert_eq!(
        resolved(link.join("neurowatch").join("plugins")),
        real.join("neurowatch").join("plugins")
    );
    // A missing `..` cannot be resolved without its folder: as given.
    let back = link.join("missing").join("..");
    assert_eq!(resolved(back.clone()), back);
    // Nothing of it exists: as given.
    let nowhere = PathBuf::from("nw-provenance-nowhere/plugins");
    assert_eq!(resolved(nowhere.clone()), nowhere);
    let _ = std::fs::remove_dir_all(dir);
}

/// A package under a fake root in a temporary folder, on the real file
/// system, owned by this user (standing in for root).
#[cfg(unix)]
mod package_on_disk {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    struct Root(PathBuf);

    impl Drop for Root {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn chmod(path: &Path, mode: u32) {
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
    }

    /// `<root>/opt/nw-motion/bin/nw-motion`, every part mode 0755.
    fn install() -> (Root, PathBuf) {
        let root = std::env::temp_dir().join(format!(
            "nw-provenance-root-{}",
            uuid::Uuid::new_v4().simple()
        ));
        let bin = root.join("opt").join("nw-motion").join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let root = std::fs::canonicalize(&root).unwrap();
        let bin = root.join("opt").join("nw-motion").join("bin");
        let program = bin.join("nw-motion");
        std::fs::write(&program, b"#!/bin/sh\n").unwrap();
        for path in [
            root.clone(),
            root.join("opt"),
            root.join("opt").join("nw-motion"),
            bin,
        ] {
            chmod(&path, 0o755);
        }
        chmod(&program, 0o755);
        (Root(root), program)
    }

    fn places(root: &Path) -> InstallPlaces {
        InstallPlaces::Linux(LinuxPlaces {
            managed_root: None,
            package_root: root.to_path_buf(),
            // SAFETY: geteuid has no preconditions and cannot fail.
            trusted_owner: unsafe { libc::geteuid() },
        })
    }

    fn running(program: &Path) -> PeerProcess {
        PeerProcess {
            pid: 1234,
            same_user: true,
            image: Some(program.to_path_buf()),
            image_sha256: None,
            deleted: false,
            image_file: Some(FileFacts::of(&std::fs::metadata(program).unwrap())),
        }
    }

    fn check(root: &Root, peer: &PeerProcess) -> Provenance {
        classify(
            peer,
            "nw.motion",
            &places(&root.0),
            &NoReceipts,
            &SystemFiles,
        )
    }

    #[test]
    fn a_sound_package_is_official() {
        let (root, program) = install();
        assert_eq!(
            check(&root, &running(&program)),
            official(OfficialPlugin::Motion, InstallSource::LinuxPackage)
        );
    }

    #[test]
    fn writable_parts_make_it_manual() {
        let (root, program) = install();
        let peer = running(&program);
        let opt = root.0.join("opt");
        let bin = opt.join("nw-motion").join("bin");
        for (path, mode) in [
            (program.clone(), 0o775),
            (program.clone(), 0o757),
            (bin.clone(), 0o775),
            (opt.clone(), 0o777),
            (root.0.clone(), 0o775),
        ] {
            chmod(&path, mode);
            assert_eq!(
                check(&root, &peer),
                manual_because(WRITABLE),
                "{} {mode:o}",
                path.display()
            );
            chmod(&path, 0o755);
        }
        assert_eq!(
            check(&root, &peer),
            official(OfficialPlugin::Motion, InstallSource::LinuxPackage)
        );
    }

    #[test]
    fn a_link_in_the_path_makes_it_manual() {
        let (root, program) = install();
        let peer = running(&program);
        let bin = root.0.join("opt").join("nw-motion").join("bin");
        let elsewhere = root.0.join("opt").join("nw-motion").join("real-bin");
        std::fs::rename(&bin, &elsewhere).unwrap();
        std::os::unix::fs::symlink(&elsewhere, &bin).unwrap();
        assert_eq!(check(&root, &peer), manual_because(LINKED));
    }

    #[test]
    fn a_new_file_at_the_path_is_not_the_one_running() {
        let (root, program) = install();
        let peer = running(&program);
        // Moved aside, not deleted: its inode stays taken, so the new file
        // cannot be given the same number.
        std::fs::rename(&program, program.with_extension("old")).unwrap();
        std::fs::write(&program, b"#!/bin/sh\n# other\n").unwrap();
        chmod(&program, 0o755);
        assert_eq!(check(&root, &peer), manual_because(NOT_THE_INSTALLED_FILE));
    }
}

/// A plugin that answers one hello with a signed manifest.
#[cfg(any(target_os = "linux", windows))]
fn answer_hello(conn: &mut (impl std::io::Read + std::io::Write), id: &str) {
    use nw_analytics_protocol::{
        frame::{read_frame, write_frame, Frame},
        method,
        rpc::{Message, RpcError},
    };
    let Frame::Message(value) = read_frame(&mut *conn).unwrap() else {
        panic!("expected hello");
    };
    let Message::Request {
        id: request,
        method: name,
        params,
    } = Message::from_value(value).unwrap()
    else {
        panic!("expected a request");
    };
    assert_eq!(name, method::HELLO);
    assert!(
        params["locality"].is_null(),
        "inspection offers no locality"
    );
    let mut manifest: nw_analytics_protocol::messages::Manifest =
        serde_json::from_value(serde_json::json!({
            "id": id, "name": "Test", "vendor": "NeuroWatch", "version": "0.0.1",
            "protocol": 1, "permissions": ["video", "events"],
            "media": {"video": {"stream": "main", "codecs": ["h264"]}},
            "event_kinds": [{"id": "motion", "label": "Motion"}]
        }))
        .unwrap();
    nw_analytics_sdk::identity::sign_manifest(
        &mut manifest,
        &nw_analytics_sdk::identity::SigningKey::from_bytes(&[5; 32]),
        params["challenge"].as_str().unwrap(),
        "",
    )
    .unwrap();
    write_frame(
        &mut *conn,
        &Frame::Message(Message::reply(request, Ok::<_, RpcError>(manifest)).to_value()),
    )
    .unwrap();
}

#[test]
fn only_a_local_address_is_inspected_with_its_process() {
    use nw_analytics_protocol::address::Address;
    for remote in [
        "tcp:127.0.0.1:7690",
        "tls:analytics.example:7690",
        "quic:analytics.example:7690",
    ] {
        let address = Address::parse(remote).unwrap();
        let Err(error) = crate::plugin_host::session::inspect_local(&address) else {
            panic!("{remote} was inspected");
        };
        assert!(error.contains("on this computer"), "{remote}: {error}");
    }
}

#[cfg(target_os = "linux")]
#[test]
fn the_peer_check_and_the_hello_share_one_unix_connection() {
    use nw_analytics_protocol::address::Address;
    use std::os::unix::net::UnixListener;
    let dir = std::env::temp_dir().join(format!("nw-provenance-{}", uuid::Uuid::new_v4().simple()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("p.sock");
    let listener = UnixListener::bind(&path).unwrap();
    let server = {
        let listener = listener.try_clone().unwrap();
        std::thread::spawn(move || {
            let (mut conn, _) = listener.accept().unwrap();
            conn.set_read_timeout(Some(std::time::Duration::from_secs(10)))
                .unwrap();
            answer_hello(&mut conn, "nw.motion");
        })
    };
    let inspected = crate::plugin_host::session::inspect_local(&Address::Unix(path)).unwrap();
    server.join().unwrap();
    // One connection only: nothing else is waiting to be accepted.
    listener.set_nonblocking(true).unwrap();
    assert_eq!(
        listener.accept().map(drop).unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock
    );

    assert_eq!(inspected.manifest.id, "nw.motion");
    let peer = inspected.peer.as_ref().unwrap();
    // The listener is this test process.
    assert_eq!(peer.pid, std::process::id());
    assert!(peer.same_user);
    assert_eq!(
        peer.image.as_deref(),
        Some(std::env::current_exe().unwrap().as_path())
    );
    // The test program is no installed copy.
    assert_eq!(
        provenance(
            &inspected.peer,
            &inspected.manifest.id,
            &InstallPlaces::for_this_user(),
            &NoReceipts,
            &SystemFiles
        ),
        manual_because(NOT_INSTALLED)
    );
    let _ = std::fs::remove_dir_all(dir);
}

#[cfg(windows)]
#[test]
fn the_peer_check_and_the_hello_share_one_pipe_connection() {
    use nw_analytics_protocol::address::Address;
    let name = format!(r"\\.\pipe\nw-provenance-{}", uuid::Uuid::new_v4().simple());
    let mut listener = nw_analytics_sdk::pipe::Listener::bind(&name).unwrap();
    let server = std::thread::spawn(move || {
        let mut pipe = listener.accept().unwrap();
        answer_hello(&mut pipe, "nw.detect");
    });
    let inspected = crate::plugin_host::session::inspect_local(&Address::Pipe(name)).unwrap();
    server.join().unwrap();

    assert_eq!(inspected.manifest.id, "nw.detect");
    let peer = inspected.peer.as_ref().unwrap();
    assert_eq!(peer.pid, std::process::id());
    assert!(peer.same_user);
    let exe = std::fs::canonicalize(std::env::current_exe().unwrap()).unwrap();
    assert_eq!(
        windows_path_key(&peer.image.as_ref().unwrap().to_string_lossy()),
        windows_path_key(&exe.to_string_lossy())
    );
    assert_eq!(
        provenance(
            &inspected.peer,
            &inspected.manifest.id,
            &InstallPlaces::for_this_user(),
            &NoReceipts,
            &SystemFiles
        ),
        manual_because(NOT_INSTALLED)
    );
}
