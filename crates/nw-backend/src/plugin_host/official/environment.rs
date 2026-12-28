//! What a plugin's program is started with: this computer's environment
//! without the recorder's own GStreamer.
//!
//! The recorder runs on the GStreamer shipped with it, named by its
//! environment (`bundled_gstreamer_env` in the UI's `service/manager.py`). A
//! plugin that inherits it loads the recorder's files instead of its own: on
//! Windows it then keeps them open, as it goes on running while the recorder
//! is updated, and the update cannot replace them.
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::process::Command;

/// Always left out: they name one GStreamer, never the plugin's.
const RUNTIME: [&str; 10] = [
    "GST_PLUGIN_PATH",
    "GST_PLUGIN_PATH_1_0",
    "GST_PLUGIN_SYSTEM_PATH",
    "GST_PLUGIN_SYSTEM_PATH_1_0",
    "GST_PLUGIN_SCANNER",
    "GST_PLUGIN_SCANNER_1_0",
    "GST_REGISTRY",
    "GST_REGISTRY_1_0",
    "GST_REGISTRY_FORK",
    "GIO_MODULE_DIR",
];
/// Lists of folders: only the recorder's own are left out.
const FOLDERS: [&str; 2] = ["PATH", "LD_LIBRARY_PATH"];

/// `command` with an environment of its own.
pub(crate) fn separate(command: &mut Command) {
    apply(command, install_folder().as_deref(), |name| {
        std::env::var_os(name)
    });
}

/// The folder a packaged recorder is installed in (`<it>/bin/nw-backend`,
/// `<it>/gstreamer`); None in a checkout.
fn install_folder() -> Option<PathBuf> {
    let program = std::env::current_exe().ok()?;
    let folder = program.parent()?.parent()?;
    folder
        .join("gstreamer")
        .is_dir()
        .then(|| folder.to_path_buf())
}

fn apply(command: &mut Command, own: Option<&Path>, value: impl Fn(&str) -> Option<OsString>) {
    for name in RUNTIME {
        command.env_remove(name);
    }
    let Some(own) = own else { return };
    for name in FOLDERS {
        let Some(folders) = value(name) else { continue };
        let kept: Vec<PathBuf> = std::env::split_paths(&folders)
            .filter(|folder| !inside(folder, own))
            .collect();
        match std::env::join_paths(&kept) {
            Ok(kept) if !kept.is_empty() => command.env(name, kept),
            // Empty would mean the current folder to the loader.
            _ => command.env_remove(name),
        };
    }
}

/// Whether `folder` is `own` or below it (Windows ignores case).
fn inside(folder: &Path, own: &Path) -> bool {
    let same = |a: &OsStr, b: &OsStr| {
        if cfg!(windows) {
            a.eq_ignore_ascii_case(b)
        } else {
            a == b
        }
    };
    let mut parts = folder.components();
    own.components().all(|part| {
        parts
            .next()
            .is_some_and(|other| same(other.as_os_str(), part.as_os_str()))
    })
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)] // test code
mod tests {
    use super::*;

    fn changed(command: &Command, name: &str) -> Option<Option<OsString>> {
        command
            .get_envs()
            .find(|(key, _)| *key == OsStr::new(name))
            .map(|(_, value)| value.map(OsStr::to_os_string))
    }

    #[test]
    fn a_plugin_is_not_pointed_at_the_recorders_gstreamer() {
        let own = std::env::temp_dir().join("NeuroWatch");
        let beside = std::env::temp_dir().join("NeuroWatch Detect");
        let list = |folders: &[PathBuf]| std::env::join_paths(folders).unwrap();
        let path = list(&[
            own.join("gstreamer").join("bin"),
            own.join("bin"),
            beside.join("bin"),
        ]);
        let libraries = list(&[own.join("gstreamer").join("lib")]);
        let mut command = Command::new("nw-detect");
        apply(&mut command, Some(&own), |name| match name {
            "PATH" => Some(path.clone()),
            "LD_LIBRARY_PATH" => Some(libraries.clone()),
            _ => None,
        });
        for name in RUNTIME {
            assert_eq!(changed(&command, name), Some(None), "{name} is left out");
        }
        // A folder whose name only starts the same is not the recorder's.
        assert_eq!(
            changed(&command, "PATH"),
            Some(Some(list(&[beside.join("bin")])))
        );
        assert_eq!(changed(&command, "LD_LIBRARY_PATH"), Some(None));
    }

    #[test]
    fn a_checkouts_folders_stay() {
        let mut command = Command::new("nw-detect");
        apply(&mut command, None, |_| Some("/usr/bin".into()));
        assert_eq!(changed(&command, "PATH"), None);
        assert_eq!(changed(&command, "GST_PLUGIN_PATH_1_0"), Some(None));
    }

    /// Every way a plugin's program or installer is started, for real: what
    /// the started program sees.
    #[cfg(unix)]
    #[test]
    fn the_check_and_the_start_use_it() {
        use super::super::start::{run_check, Services, SystemServices};
        use std::os::unix::fs::PermissionsExt;
        let folder =
            std::env::temp_dir().join(format!("nw-off-env-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&folder).unwrap();
        let program = folder.join("nw-detect");
        std::fs::write(
            &program,
            "#!/bin/sh\necho \"seen:$GST_REGISTRY_FORK\" > \"$0.$1.part\"\nmv \"$0.$1.part\" \"$0.$1.seen\"\n",
        )
        .unwrap();
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
        // Only this variable, which no other test reads.
        std::env::set_var("GST_REGISTRY_FORK", "recorders");
        let checked = run_check(&program);
        let launched = SystemServices.launch(&program);
        let started = folder.join("nw-detect..seen");
        for _ in 0..100 {
            if started.is_file() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        std::env::remove_var("GST_REGISTRY_FORK");
        checked.unwrap();
        launched.unwrap();
        let seen = |name: &str| std::fs::read_to_string(folder.join(name)).unwrap();
        assert_eq!(seen("nw-detect.--check.seen"), "seen:\n");
        assert_eq!(seen("nw-detect..seen"), "seen:\n");
        let _ = std::fs::remove_dir_all(&folder);
    }
}
