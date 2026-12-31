//! The version in nw-backend.exe's Windows version information (the
//! VERSIONINFO block in windows.rc). build.rs writes it, for Windows targets
//! only, as the macros of [`HEADER_FILE`]; tests/rust/test_windows_version.rs
//! tests it.

/// Set by scripts/package_windows.ps1 to the release version (`-Version`
/// without its `v`, for example `0.3.0-rc.1`), which the SignPath artifact
/// configurations require as the product version. A plain `cargo build` has
/// none and uses the crate version.
pub const RELEASE_VERSION_VAR: &str = "NW_RELEASE_VERSION";

/// The header windows.rc includes, written into OUT_DIR.
pub const HEADER_FILE: &str = "nw_backend_version.h";

/// The text version: `release` without a leading `v` when it is set and not
/// empty, otherwise `crate_version`. It must be `MAJOR.MINOR.PATCH` with an
/// optional `-PRERELEASE` of dot-separated letters and digits, as
/// package_windows.ps1 accepts, with each number at most 65535.
pub fn text_version(release: Option<&str>, crate_version: &str) -> Result<String, String> {
    let version = match release.map(str::trim) {
        Some(release) if !release.is_empty() => release.strip_prefix('v').unwrap_or(release),
        _ => crate_version,
    };
    numeric_version(version)?;
    Ok(version.to_owned())
}

/// The numeric file and product version: `MAJOR, MINOR, PATCH, 0`. Each field
/// of a Windows version is 16 bits, so a number over 65535 is an error.
pub fn numeric_version(version: &str) -> Result<[u16; 4], String> {
    let invalid = || {
        format!(
            "invalid version {version:?} for the Windows version information: expected \
             MAJOR.MINOR.PATCH or MAJOR.MINOR.PATCH-PRERELEASE"
        )
    };
    let (core, prerelease) = match version.split_once('-') {
        Some((core, prerelease)) => (core, Some(prerelease)),
        None => (version, None),
    };
    if let Some(prerelease) = prerelease {
        let valid = |id: &str| !id.is_empty() && id.bytes().all(|b| b.is_ascii_alphanumeric());
        if !prerelease.split('.').all(valid) {
            return Err(invalid());
        }
    }
    let parts: Vec<&str> = core.split('.').collect();
    let [major, minor, patch] = parts.as_slice() else {
        return Err(invalid());
    };
    let number = |part: &str| -> Result<u16, String> {
        if part.is_empty() || !part.bytes().all(|b| b.is_ascii_digit()) {
            return Err(invalid());
        }
        part.parse::<u16>().map_err(|_| {
            format!(
                "version {version:?}: {part} does not fit a Windows version field (at most 65535)"
            )
        })
    };
    Ok([number(major)?, number(minor)?, number(patch)?, 0])
}

/// The contents of [`HEADER_FILE`]: `NW_VERSION_TEXT`, the version as text
/// (FileVersion and ProductVersion), and `NW_VERSION_NUMBERS`, the numeric
/// FILEVERSION and PRODUCTVERSION.
pub fn resource_header(version: &str) -> Result<String, String> {
    let [major, minor, patch, build] = numeric_version(version)?;
    // A valid version is letters, digits, dots and hyphens only: nothing to escape.
    Ok(format!(
        "// Written by build.rs for windows.rc.\n\
         #define NW_VERSION_TEXT \"{version}\"\n\
         #define NW_VERSION_NUMBERS {major},{minor},{patch},{build}\n"
    ))
}
