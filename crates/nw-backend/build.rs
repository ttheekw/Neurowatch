// Windows targets only: the icon and the version information (windows.rc).
mod windows_version;

use std::{env, error::Error, fs, path::PathBuf};

fn main() -> Result<(), Box<dyn Error>> {
    // Build dependencies run on the host, so cfg(windows) would miss cross builds.
    if env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return Ok(());
    }
    println!("cargo:rerun-if-changed=windows.rc");
    println!("cargo:rerun-if-changed=../../ui/neurowatch/resources/icons/neurowatch.ico");
    println!(
        "cargo:rerun-if-env-changed={}",
        windows_version::RELEASE_VERSION_VAR
    );
    let release = env::var(windows_version::RELEASE_VERSION_VAR).ok();
    let version =
        windows_version::text_version(release.as_deref(), &env::var("CARGO_PKG_VERSION")?)?;
    let out_dir = PathBuf::from(env::var("OUT_DIR")?);
    fs::write(
        out_dir.join(windows_version::HEADER_FILE),
        windows_version::resource_header(&version)?,
    )?;
    embed_resource::compile_for("windows.rc", ["nw-backend"], embed_resource::NONE);
    Ok(())
}
