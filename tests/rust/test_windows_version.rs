//! nw-backend.exe's Windows version information: the version build.rs puts in
//! windows.rc (crates/nw-backend/windows_version.rs). Runs on every platform;
//! the resource itself is compiled only for Windows targets.

#[path = "../../crates/nw-backend/windows_version.rs"]
mod windows_version;

use windows_version::{
    numeric_version, resource_header, text_version, HEADER_FILE, RELEASE_VERSION_VAR,
};

#[test]
fn a_build_without_a_release_version_uses_the_crate_version() {
    assert_eq!(text_version(None, "0.3.0").unwrap(), "0.3.0");
    assert_eq!(text_version(Some(""), "0.3.0").unwrap(), "0.3.0");
    assert_eq!(text_version(Some("  "), "0.3.0").unwrap(), "0.3.0");
    assert_eq!(
        text_version(None, env!("CARGO_PKG_VERSION")).unwrap(),
        env!("CARGO_PKG_VERSION")
    );
}

#[test]
fn the_release_version_wins_without_its_v_and_keeps_its_suffix() {
    // The tag v0.3.0-rc.1 of a crate still at 0.3.0: SignPath checks the
    // product version against the release version, suffix included.
    assert_eq!(
        text_version(Some("0.3.0-rc.1"), "0.3.0").unwrap(),
        "0.3.0-rc.1"
    );
    assert_eq!(
        text_version(Some("v0.3.0-rc.1"), "0.3.0").unwrap(),
        "0.3.0-rc.1"
    );
    assert_eq!(text_version(Some("v1.2.3"), "0.3.0").unwrap(), "1.2.3");
    // The pull request installer build's test version.
    assert_eq!(
        text_version(Some("0.0.0-pr.42"), "0.3.0").unwrap(),
        "0.0.0-pr.42"
    );
}

#[test]
fn numeric_versions_have_four_16_bit_fields() {
    assert_eq!(numeric_version("0.3.0").unwrap(), [0, 3, 0, 0]);
    assert_eq!(numeric_version("0.3.0-rc.3").unwrap(), [0, 3, 0, 0]);
    assert_eq!(
        numeric_version("65535.65535.65535").unwrap(),
        [65535, 65535, 65535, 0]
    );
    let error = numeric_version("1.65536.0").unwrap_err();
    assert!(
        error.contains("65536") && error.contains("65535"),
        "{error}"
    );
    assert!(text_version(Some("70000.0.0"), "0.3.0").is_err());
}

#[test]
fn malformed_versions_stop_the_build() {
    for bad in [
        "",
        "v",
        "1",
        "1.2",
        "1.2.3.4",
        "1.2.3-",
        "1.2.3-rc..1",
        "1.2.3-rc_1",
        "1.2.3+build",
        "1.-2.3",
        "a.b.c",
        "1.2.3 ",
        "1.2.3-\"x",
        "1.2.3-x\\y",
        "١.2.3",
    ] {
        assert!(numeric_version(bad).is_err(), "{bad:?}");
    }
    assert!(text_version(Some("release"), "0.3.0").is_err());
    assert!(text_version(None, "0.3").is_err());
}

#[test]
fn the_header_defines_the_text_and_numeric_versions() {
    assert_eq!(
        resource_header("0.3.0-rc.1").unwrap(),
        "// Written by build.rs for windows.rc.\n\
         #define NW_VERSION_TEXT \"0.3.0-rc.1\"\n\
         #define NW_VERSION_NUMBERS 0,3,0,0\n"
    );
    assert!(resource_header("1.2").is_err());
}

#[test]
fn windows_rc_uses_the_header_for_both_versions() {
    let rc = include_str!("../../crates/nw-backend/windows.rc");
    assert!(rc.contains(&format!("#include \"{HEADER_FILE}\"")));
    for line in [
        "FILEVERSION NW_VERSION_NUMBERS",
        "PRODUCTVERSION NW_VERSION_NUMBERS",
        "VALUE \"FileVersion\", NW_VERSION_TEXT",
        "VALUE \"ProductVersion\", NW_VERSION_TEXT",
        "VALUE \"ProductName\", \"NeuroWatch\"",
        "VALUE \"OriginalFilename\", \"nw-backend.exe\"",
    ] {
        assert!(rc.lines().any(|l| l.trim() == line), "{line}");
    }
    // The icon stays.
    assert!(rc.contains("1 ICON \"../../ui/neurowatch/resources/icons/neurowatch.ico\""));
}

#[test]
fn package_windows_ps1_passes_the_release_version_to_the_build() {
    let script = include_str!("../../scripts/package_windows.ps1");
    let set = format!("$env:{RELEASE_VERSION_VAR} = $Version");
    let set_at = script
        .find(&set)
        .expect("package_windows.ps1 sets the release version");
    let build_at = script
        .find("Invoke-Native 'cargo' $CargoArgs")
        .expect("cargo build");
    assert!(set_at < build_at);
}
