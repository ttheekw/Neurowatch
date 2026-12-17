//! The `nw-release-verify` command: OK and exit 0, or the reason and exit 1.

#![allow(clippy::unwrap_used, clippy::indexing_slicing)]

use std::path::PathBuf;
use std::process::{Command, Output};

fn fixture(dir: &str, file: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures")
        .join(dir)
        .join(file)
}

fn run(args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_nw-release-verify"))
        .args(args)
        .output()
        .unwrap()
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

#[test]
fn verifies_a_release() {
    let sums = fixture("motion-v0.3.2", "SHA256SUMS");
    let bundle = fixture("motion-v0.3.2", "SHA256SUMS.sigstore.json");
    let output = run(&[
        "--repository",
        "ttheekw/Neurowatch-Motion",
        "--tag",
        "v0.3.2",
        sums.to_str().unwrap(),
        bundle.to_str().unwrap(),
    ]);
    assert_eq!(output.status.code(), Some(0), "{}", text(&output.stderr));
    let stdout = text(&output.stdout);
    assert!(stdout.starts_with("OK: "), "{stdout}");
    assert!(
        stdout.contains(
            "https://github.com/ttheekw/Neurowatch-Motion/.github/workflows/release.yml@refs/tags/v0.3.2"
        ),
        "{stdout}"
    );

    let output = run(&[
        "--workflow",
        ".github/workflows/release.yml",
        "--tag",
        "v0.3.2",
        "--repository",
        "ttheekw/Neurowatch-Motion",
        "--",
        sums.to_str().unwrap(),
        bundle.to_str().unwrap(),
    ]);
    assert_eq!(output.status.code(), Some(0), "{}", text(&output.stderr));
}

#[test]
fn refuses_with_the_reason() {
    let sums = fixture("motion-v0.3.2", "SHA256SUMS");
    let bundle = fixture("motion-v0.3.2", "SHA256SUMS.sigstore.json");
    let output = run(&[
        "--repository",
        "ttheekw/Neurowatch-Detector",
        "--tag",
        "v0.3.2",
        sums.to_str().unwrap(),
        bundle.to_str().unwrap(),
    ]);
    assert_eq!(output.status.code(), Some(1));
    assert!(output.stdout.is_empty());
    assert!(
        text(&output.stderr).contains("not from the expected release"),
        "{}",
        text(&output.stderr)
    );
}

#[test]
fn refuses_a_release_without_a_bundle() {
    let sums = fixture("motion-v0.2.1", "SHA256SUMS");
    let bundle = fixture("motion-v0.2.1", "SHA256SUMS.sigstore.json");
    let output = run(&[
        "--repository",
        "ttheekw/Neurowatch-Motion",
        "--tag",
        "v0.2.1",
        sums.to_str().unwrap(),
        bundle.to_str().unwrap(),
    ]);
    assert_eq!(output.status.code(), Some(1));
    assert!(
        text(&output.stderr).contains("cannot read"),
        "{}",
        text(&output.stderr)
    );
}

#[test]
fn refuses_bad_arguments() {
    for args in [
        &[][..],
        &["--repository", "a/b", "x", "y"],
        &["--repository", "a/b", "--tag", "v1.0.0", "x"],
        &["--repository", "a/b", "--tag", "v1.0.0", "x", "y", "z"],
        &[
            "--repository",
            "a/b",
            "--repository",
            "a/b",
            "--tag",
            "v1.0.0",
            "x",
            "y",
        ],
        &["--repository", "a/b", "--tag"],
        &["--unknown"],
        &["--repository", "a/b", "--tag", "main", "x", "y"],
        &["--repository", "a/b", "--tag", "v1.0.0-rc.1", "x", "y"],
    ] {
        let output = run(args);
        assert_eq!(output.status.code(), Some(1), "{args:?}");
        assert!(!output.stderr.is_empty(), "{args:?}");
    }
    let help = run(&["--help"]);
    assert_eq!(help.status.code(), Some(0));
    assert!(text(&help.stdout).starts_with("usage: nw-release-verify"));
}

/// An argument that is not Unicode is refused, not a panic (exit 101).
#[cfg(unix)]
#[test]
fn refuses_arguments_that_are_not_unicode() {
    use std::os::unix::ffi::OsStrExt;
    let output = Command::new(env!("CARGO_BIN_EXE_nw-release-verify"))
        .arg(std::ffi::OsStr::from_bytes(b"\xff"))
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1));
    assert!(
        text(&output.stderr).contains("valid Unicode"),
        "{}",
        text(&output.stderr)
    );
}
