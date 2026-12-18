//! The archive reader against archives made here: the plugin's real layout
//! accepted, every way out of the folder refused.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)] // test code
use super::*;
use std::os::unix::fs::PermissionsExt;

/// Writes tar archives (ustar headers, GNU long names, pax records).
#[derive(Default)]
pub(crate) struct TarWriter {
    out: Vec<u8>,
}

impl TarWriter {
    fn header(&mut self, name: &[u8], kind: u8, size: u64, mode: u32, link: &[u8]) {
        let mut block = [0u8; 512];
        block[..name.len().min(100)].copy_from_slice(&name[..name.len().min(100)]);
        block[100..107].copy_from_slice(format!("{mode:07o}").as_bytes());
        block[108..115].copy_from_slice(b"0001750");
        block[116..123].copy_from_slice(b"0001750");
        block[124..135].copy_from_slice(format!("{size:011o}").as_bytes());
        block[136..147].copy_from_slice(b"14707606400");
        block[156] = kind;
        block[157..157 + link.len().min(100)].copy_from_slice(&link[..link.len().min(100)]);
        block[257..263].copy_from_slice(b"ustar\0");
        block[263..265].copy_from_slice(b"00");
        block[148..156].copy_from_slice(b"        ");
        let sum: u32 = block.iter().map(|b| u32::from(*b)).sum();
        block[148..155].copy_from_slice(format!("{sum:06o}\0").as_bytes());
        self.out.extend_from_slice(&block);
    }

    fn data(&mut self, data: &[u8]) {
        self.out.extend_from_slice(data);
        let padding = (512 - data.len() % 512) % 512;
        self.out.extend(std::iter::repeat_n(0u8, padding));
    }

    pub(crate) fn dir(mut self, name: &str) -> Self {
        self.header(name.as_bytes(), b'5', 0, 0o755, b"");
        self
    }

    pub(crate) fn file(mut self, name: &str, mode: u32, data: &[u8]) -> Self {
        self.header(name.as_bytes(), b'0', data.len() as u64, mode, b"");
        self.data(data);
        self
    }

    pub(crate) fn symlink(mut self, name: &str, target: &str) -> Self {
        self.header(name.as_bytes(), b'2', 0, 0o777, target.as_bytes());
        self
    }

    fn hard_link(mut self, name: &str, target: &str) -> Self {
        self.header(name.as_bytes(), b'1', 0, 0o644, target.as_bytes());
        self
    }

    fn special(mut self, name: &str, kind: u8) -> Self {
        self.header(name.as_bytes(), kind, 0, 0o644, b"");
        self
    }

    /// A file with a name longer than a header holds, GNU style.
    fn long_file(mut self, name: &str, data: &[u8]) -> Self {
        let mut long = name.as_bytes().to_vec();
        long.push(0);
        self.header(b"././@LongLink", b'L', long.len() as u64, 0o644, b"");
        self.data(&long);
        self.header(&name.as_bytes()[..100], b'0', data.len() as u64, 0o644, b"");
        self.data(data);
        self
    }

    /// A file named by a pax record.
    fn pax_file(mut self, name: &str, data: &[u8]) -> Self {
        let body = format!(" path={name}\n");
        // The length counts its own digits.
        let mut length = body.len() + 1;
        while format!("{length}{body}").len() != length {
            length += 1;
        }
        let record = format!("{length}{body}");
        self.header(b"PaxHeaders/x", b'x', record.len() as u64, 0o644, b"");
        self.data(record.as_bytes());
        self.header(b"placeholder", b'0', data.len() as u64, 0o644, b"");
        self.data(data);
        self
    }

    pub(crate) fn finish(mut self) -> Vec<u8> {
        self.out.extend_from_slice(&[0u8; 1024]);
        self.out
    }

    pub(crate) fn gzip(self) -> Vec<u8> {
        let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        encoder.write_all(&self.finish()).unwrap();
        encoder.finish().unwrap()
    }
}

/// The portable archive's layout: `nw-motion/bin/nw-motion`, its libraries,
/// and the `nw-motion -> bin/nw-motion` link at the top.
pub(crate) fn plugin_archive(program: &[u8]) -> TarWriter {
    TarWriter::default()
        .dir("nw-motion/")
        .dir("nw-motion/bin/")
        .file("nw-motion/bin/nw-motion", 0o755, program)
        .symlink("nw-motion/nw-motion", "bin/nw-motion")
        .dir("nw-motion/lib/")
        .file("nw-motion/lib/libgstreamer-1.0.so.0.2405.0", 0o644, b"lib")
        .symlink(
            "nw-motion/lib/libgstreamer-1.0.so.0",
            "libgstreamer-1.0.so.0.2405.0",
        )
        .dir("nw-motion/lib/gstreamer-1.0/")
        .symlink(
            "nw-motion/lib/gstreamer-1.0/core",
            "../libgstreamer-1.0.so.0",
        )
}

struct Dir(PathBuf);

impl Dir {
    fn new() -> Self {
        let dir = std::env::temp_dir().join(format!("nw-untar-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

const PROGRAM: &str = "nw-motion/bin/nw-motion";

fn unpacked(tar: &[u8], dest: &Path) -> Result<Unpacked, String> {
    unpack(tar, dest, "nw-motion", PROGRAM, Limits::default())
}

#[test]
fn the_plugins_layout_unpacks_with_its_links() {
    let dir = Dir::new();
    let archive = plugin_archive(b"#!/bin/sh\nexit 0\n").gzip();
    let out = unpack_gz(
        archive.as_slice(),
        &dir.0,
        "nw-motion",
        PROGRAM,
        Limits::default(),
    )
    .unwrap();
    assert_eq!(out.entries, 9);
    assert_eq!(
        out.program_sha256,
        Some(Sha256::digest(b"#!/bin/sh\nexit 0\n").into())
    );
    let program = dir.0.join(PROGRAM);
    assert_eq!(std::fs::read(&program).unwrap(), b"#!/bin/sh\nexit 0\n");
    let mode = std::fs::metadata(&program).unwrap().permissions().mode();
    assert_eq!(mode & 0o111, 0o111, "executable");
    assert_eq!(
        std::fs::read_link(dir.0.join("nw-motion/nw-motion")).unwrap(),
        PathBuf::from("bin/nw-motion")
    );
    // The top link reaches the program; the library links reach the library.
    assert_eq!(
        std::fs::read(dir.0.join("nw-motion/nw-motion")).unwrap(),
        b"#!/bin/sh\nexit 0\n"
    );
    assert_eq!(
        std::fs::read(dir.0.join("nw-motion/lib/gstreamer-1.0/core")).unwrap(),
        b"lib"
    );
}

#[test]
fn long_names_and_pax_names_are_read() {
    let dir = Dir::new();
    let long = format!("nw-motion/lib/{}/plugin.so", "gstreamer-1.0-".repeat(10));
    let pax = format!("nw-motion/share/{}/data", "x".repeat(120));
    let tar = TarWriter::default()
        .long_file(&long, b"long")
        .pax_file(&pax, b"pax")
        .finish();
    let out = unpacked(&tar, &dir.0).unwrap();
    assert_eq!(out.entries, 2);
    assert_eq!(std::fs::read(dir.0.join(&long)).unwrap(), b"long");
    assert_eq!(std::fs::read(dir.0.join(&pax)).unwrap(), b"pax");
    assert_eq!(out.program_sha256, None, "no program in this archive");
}

#[test]
fn set_id_bits_and_others_write_are_dropped() {
    let dir = Dir::new();
    let tar = TarWriter::default()
        .file("nw-motion/bin/nw-motion", 0o6777, b"x")
        .finish();
    unpacked(&tar, &dir.0).unwrap();
    let mode = std::fs::metadata(dir.0.join(PROGRAM))
        .unwrap()
        .permissions()
        .mode();
    assert_eq!(mode & 0o7000, 0);
    assert_eq!(mode & 0o022, 0);
}

/// Each refused archive leaves the error's words, and nothing outside `dest`.
#[test]
fn every_way_out_is_refused() {
    let cases: Vec<(&str, Vec<u8>, &str)> = vec![
        (
            "parent path",
            TarWriter::default()
                .file("nw-motion/../evil", 0o644, b"x")
                .finish(),
            "leading out",
        ),
        (
            "absolute path",
            TarWriter::default().file("/tmp/evil", 0o644, b"x").finish(),
            "absolute",
        ),
        (
            "outside the top folder",
            TarWriter::default()
                .file("other/file", 0o644, b"x")
                .finish(),
            "not in the nw-motion folder",
        ),
        (
            "absolute link",
            TarWriter::default()
                .symlink("nw-motion/l", "/etc/passwd")
                .finish(),
            "absolute",
        ),
        (
            "link climbing out",
            TarWriter::default()
                .symlink("nw-motion/l", "../outside")
                .finish(),
            "leading out",
        ),
        (
            "link climbing out from deeper",
            TarWriter::default()
                .dir("nw-motion/lib/")
                .symlink("nw-motion/lib/l", "../../outside")
                .finish(),
            "leading out",
        ),
        (
            "link climbing after descending",
            TarWriter::default()
                .dir("nw-motion/lib/")
                .symlink("nw-motion/lib/l", "a/../../..")
                .finish(),
            "climbs after descending",
        ),
        (
            "writing through a link",
            TarWriter::default()
                .symlink("nw-motion/l", "bin")
                .dir("nw-motion/bin/")
                .file("nw-motion/l/x", 0o644, b"x")
                .finish(),
            "through a link",
        ),
        (
            "an entry over an earlier one",
            TarWriter::default()
                .file("nw-motion/a", 0o644, b"1")
                .symlink("nw-motion/a", "b")
                .finish(),
            "twice",
        ),
        (
            "hard link outside",
            TarWriter::default()
                .hard_link("nw-motion/h", "../etc/passwd")
                .finish(),
            "leading out",
        ),
        (
            "hard link to a folder",
            TarWriter::default()
                .dir("nw-motion/d/")
                .hard_link("nw-motion/h", "nw-motion/d")
                .finish(),
            "not a file",
        ),
        (
            "hard link through a link",
            TarWriter::default()
                .dir("nw-motion/bin/")
                .file("nw-motion/bin/f", 0o644, b"x")
                .symlink("nw-motion/s", "bin")
                .hard_link("nw-motion/h", "nw-motion/s/f")
                .finish(),
            "through a link",
        ),
        (
            "character device",
            TarWriter::default().special("nw-motion/dev", b'3').finish(),
            "device",
        ),
        (
            "block device",
            TarWriter::default().special("nw-motion/dev", b'4').finish(),
            "device",
        ),
        (
            "FIFO",
            TarWriter::default()
                .special("nw-motion/fifo", b'6')
                .finish(),
            "FIFO",
        ),
        (
            "sparse file",
            TarWriter::default()
                .special("nw-motion/sparse", b'S')
                .finish(),
            "unsupported",
        ),
    ];
    for (case, tar, words) in cases {
        let dir = Dir::new();
        let dest = dir.0.join("dest");
        std::fs::create_dir(&dest).unwrap();
        let error = unpacked(&tar, &dest).expect_err(case);
        assert!(error.contains(words), "{case}: {error}");
        let outside: Vec<_> = std::fs::read_dir(&dir.0)
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert_eq!(outside, vec![std::ffi::OsString::from("dest")], "{case}");
    }
}

#[test]
fn limits_are_kept() {
    let dir = Dir::new();
    let many = (0..5).fold(TarWriter::default(), |tar, at| {
        tar.file(&format!("nw-motion/{at}"), 0o644, b"x")
    });
    let error = unpack(
        many.finish().as_slice(),
        &dir.0,
        "nw-motion",
        PROGRAM,
        Limits {
            entries: 4,
            bytes: MAX_BYTES,
        },
    )
    .unwrap_err();
    assert!(error.contains("more than 4 entries"), "{error}");

    let dir = Dir::new();
    let big = TarWriter::default()
        .file("nw-motion/a", 0o644, &[1; 600])
        .file("nw-motion/b", 0o644, &[2; 600])
        .finish();
    let error = unpack(
        big.as_slice(),
        &dir.0,
        "nw-motion",
        PROGRAM,
        Limits {
            entries: MAX_ENTRIES,
            bytes: 1000,
        },
    )
    .unwrap_err();
    assert!(error.contains("more than"), "{error}");
    assert!(
        !dir.0.join("nw-motion/b").exists(),
        "refused before writing"
    );
}

#[test]
fn damaged_archives_are_refused() {
    let dir = Dir::new();
    let mut tar = TarWriter::default()
        .file("nw-motion/a", 0o644, b"data")
        .finish();
    tar[0] ^= 0x20;
    assert!(unpacked(&tar, &dir.0).unwrap_err().contains("checksum"));

    let dir = Dir::new();
    let tar = TarWriter::default()
        .file("nw-motion/a", 0o644, &[7; 2000])
        .finish();
    let cut = &tar[..512 + 1000];
    assert!(unpacked(cut, &dir.0).unwrap_err().contains("ended early"));

    let dir = Dir::new();
    let half_header = &tar[..300];
    assert!(unpacked(half_header, &dir.0)
        .unwrap_err()
        .contains("ended early"));
    // Not gzip at all.
    let dir = Dir::new();
    assert!(unpack_gz(
        &b"plain text"[..],
        &dir.0,
        "nw-motion",
        PROGRAM,
        Limits::default()
    )
    .is_err());
}

#[test]
fn numbers_and_records_are_read_strictly() {
    assert_eq!(octal(b"0000644\0").unwrap(), 0o644);
    assert_eq!(octal(b"  644 \0").unwrap(), 0o644);
    assert_eq!(octal(b"\0\0\0").unwrap(), 0);
    assert!(octal(b"0009").is_err());
    let mut big = [0u8; 12];
    big[0] = 0x80;
    big[11] = 5;
    big[10] = 1;
    assert_eq!(number(&big).unwrap(), 261);
    assert!(number(&[0xff; 12]).is_err(), "negative");
    let pax = Pax::parse(b"16 path=a/b/cde\n12 size=123\n").unwrap();
    assert_eq!(pax.path.as_deref(), Some(&b"a/b/cde"[..]));
    assert_eq!(pax.size, Some(123));
    assert!(Pax::parse(b"99 path=x\n").is_err());
    assert!(Pax::parse(b"x path=x\n").is_err());
}
