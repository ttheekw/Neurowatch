//! NeuroWatch's own copy of a plugin on Linux, from its portable archive.
//!
//! Layout, as provenance expects it (`provenance::managed_version`):
//!
//! ```text
//! <data dir>/neurowatch/plugins/<program>/
//!     <version>/install.json             the receipt
//!     <version>/<program>/bin/<program>  the program (its libraries beside)
//!     current -> <version>               the version the service runs
//! ```
//!
//! A version is unpacked into `<program>/.staging-<random>/`, its
//! `<program> --check` run, its receipt written, and only then renamed to
//! `<program>/<version>`: a version folder is there complete or not at all.
//! `current` is swapped atomically (a new link renamed over it).
//!
//! The service is a per-user systemd unit, `~/.config/systemd/user/<unit>`
//! (`$XDG_CONFIG_HOME/systemd/user`), named as the package's unit
//! (`nw-motion.service`), whose `ExecStart` is
//! `<…>/<program>/current/<program>/bin/<program>`. Its first line marks it
//! as NeuroWatch's: a unit file there without that line is never written
//! over or removed. That folder comes before the package's unit folders, so
//! with both installed this unit would win; NeuroWatch never installs its own
//! copy while the package is installed, and the list reports both when the
//! package is installed later.
use super::receipt::{self, InstallReceipt};
use super::release::Release;
use super::start::{managed_program, Services};
use super::untar::{self, Limits};
use super::{catalogue, Failure};
use crate::plugin_host::provenance::{self, OfficialPlugin};
use std::io::{Read, Seek};
use std::path::{Path, PathBuf};

pub(crate) const INSTALL_FAILED: &str = "install_failed";

/// The first line of every unit file NeuroWatch writes.
pub(crate) const UNIT_MARKER: &str =
    "# Written by NeuroWatch for the copy of this plugin it installed.";

/// Where NeuroWatch's own copies go on this computer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct LinuxTarget {
    /// `<data dir>/neurowatch/plugins`, resolved as provenance resolves it.
    pub root: PathBuf,
    /// The user's systemd unit folder.
    pub unit_dir: PathBuf,
    /// `/` (the package is `<package_root>/opt/<program>/bin/<program>`).
    pub package_root: PathBuf,
}

/// NeuroWatch's copy of a plugin, as found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ManagedCopy {
    pub version: String,
    pub program: PathBuf,
    pub receipt: Option<InstallReceipt>,
}

fn failed(message: impl Into<String>) -> Failure {
    Failure::new(INSTALL_FAILED, message)
}

impl LinuxTarget {
    pub(crate) fn plugin_dir(&self, plugin: OfficialPlugin) -> PathBuf {
        self.root.join(plugin.binary())
    }

    pub(crate) fn version_dir(&self, plugin: OfficialPlugin, version: &str) -> PathBuf {
        self.plugin_dir(plugin).join(version)
    }

    /// `<version>/<program>/bin/<program>`.
    pub(crate) fn program(&self, plugin: OfficialPlugin, version: &str) -> PathBuf {
        program_in(&self.version_dir(plugin, version), plugin)
    }

    fn current_link(&self, plugin: OfficialPlugin) -> PathBuf {
        self.plugin_dir(plugin).join("current")
    }

    pub(crate) fn unit_file(&self, plugin: OfficialPlugin) -> PathBuf {
        self.unit_dir.join(catalogue::entry(plugin).linux_unit)
    }

    /// The Linux package's program is installed.
    pub(crate) fn package_installed(&self, plugin: OfficialPlugin) -> bool {
        self.package_root
            .join("opt")
            .join(plugin.binary())
            .join("bin")
            .join(plugin.binary())
            .is_file()
    }

    /// The version `current` names, when it is a version folder with its
    /// program.
    pub(crate) fn current_version(&self, plugin: OfficialPlugin) -> Option<String> {
        let target = std::fs::read_link(self.current_link(plugin)).ok()?;
        let version = target.to_str()?;
        (provenance::valid_version(version) && self.program(plugin, version).is_file())
            .then(|| version.to_owned())
    }

    /// NeuroWatch's copy, when there is one.
    pub(crate) fn managed(&self, plugin: OfficialPlugin) -> Option<ManagedCopy> {
        let version = self.current_version(plugin)?;
        let store = receipt::ReceiptStore::Linux {
            root: self.root.clone(),
        };
        Some(ManagedCopy {
            program: self.program(plugin, &version),
            receipt: store.read(plugin, Some(&version)),
            version,
        })
    }

    /// Unpack the verified archive `file` (open, at any position) as
    /// `release`'s version: into a staging folder, check that it runs, write
    /// its receipt, then rename it into place. A complete version folder
    /// already there whose program matches its receipt is kept as it is.
    pub(crate) fn unpack(
        &self,
        plugin: OfficialPlugin,
        file: &mut std::fs::File,
        release: &Release,
        services: &dyn Services,
    ) -> Result<(), Failure> {
        let name = plugin.name();
        let version = release.version.as_str();
        if !provenance::valid_version(version) {
            return Err(failed(format!("{name} {version} has an unusual version")));
        }
        let plugin_dir = self.plugin_dir(plugin);
        make_private_dirs(&plugin_dir).map_err(|error| {
            failed(format!(
                "NeuroWatch could not make {}: {error}",
                plugin_dir.display()
            ))
        })?;
        let staging = Staging::new(&plugin_dir).map_err(|error| failed(error.to_string()))?;
        file.rewind()
            .map_err(|error| failed(format!("The download could not be read: {error}")))?;
        let top = plugin.binary();
        let program_path = format!("{top}/bin/{top}");
        let unpacked = untar::unpack_gz(
            &mut *file as &mut dyn Read,
            staging.path(),
            top,
            &program_path,
            Limits::default(),
        )
        .map_err(|why| failed(format!("{name}'s archive was not installed: {why}")))?;
        let program = program_in(staging.path(), plugin);
        let is_file =
            std::fs::symlink_metadata(&program).is_ok_and(|found| found.file_type().is_file());
        let Some(binary_sha256) = unpacked.program_sha256.filter(|_| is_file) else {
            return Err(failed(format!(
                "{name}'s archive has no {program_path}; it was not installed"
            )));
        };
        services.check_program(&program).map_err(|why| {
            failed(format!(
                "{name} {version} cannot run on this computer: {why}"
            ))
        })?;
        InstallReceipt::new(
            plugin,
            version,
            &release.tag,
            &release.asset,
            &release.digest,
            &binary_sha256,
        )
        .write(&staging.path().join(receipt::FILE))
        .map_err(|error| failed(format!("NeuroWatch could not record the install: {error}")))?;

        let destination = self.version_dir(plugin, version);
        if std::fs::symlink_metadata(&destination).is_ok() {
            if self.intact(plugin, version) {
                // The same version, complete: keep the one there (it may be
                // running).
                return Ok(());
            }
            std::fs::remove_dir_all(&destination).map_err(|error| {
                failed(format!(
                    "NeuroWatch could not replace {}: {error}",
                    destination.display()
                ))
            })?;
        }
        staging.keep_as(&destination).map_err(|error| {
            failed(format!(
                "NeuroWatch could not move {name} into place: {error}"
            ))
        })
    }

    /// `version`'s folder is complete and its program matches its receipt.
    pub(crate) fn intact(&self, plugin: OfficialPlugin, version: &str) -> bool {
        let store = receipt::ReceiptStore::Linux {
            root: self.root.clone(),
        };
        let Some(expected) = store
            .read(plugin, Some(version))
            .and_then(|receipt| receipt.binary_hash())
        else {
            return false;
        };
        hash_file(&self.program(plugin, version)) == Some(expected)
    }

    /// Point `current` at `version`; the version it named before.
    pub(crate) fn activate(
        &self,
        plugin: OfficialPlugin,
        version: &str,
    ) -> Result<Option<String>, Failure> {
        let previous = self.current_version(plugin);
        let link = self.current_link(plugin);
        let fresh = self
            .plugin_dir(plugin)
            .join(format!(".current-{}", uuid::Uuid::new_v4().simple()));
        let swapped = std::os::unix::fs::symlink(version, &fresh)
            .and_then(|()| std::fs::rename(&fresh, &link));
        if let Err(error) = swapped {
            let _ = std::fs::remove_file(&fresh);
            return Err(failed(format!(
                "NeuroWatch could not switch {} to {version}: {error}",
                plugin.name()
            )));
        }
        Ok(previous)
    }

    /// Remove every version folder but `keep`, and staging leftovers.
    pub(crate) fn remove_other_versions(&self, plugin: OfficialPlugin, keep: &str) {
        let Ok(entries) = std::fs::read_dir(self.plugin_dir(plugin)) else {
            return;
        };
        for entry in entries.flatten() {
            let name = entry.file_name();
            let Some(name) = name.to_str() else {
                continue;
            };
            let is_folder = entry
                .file_type()
                .is_ok_and(|kind| kind.is_dir() && !kind.is_symlink());
            let leftover = name.starts_with(".staging-") || name.starts_with(".current-");
            let old_version = name != keep && provenance::valid_version(name);
            if leftover || (is_folder && old_version) {
                let path = entry.path();
                let removed = if is_folder {
                    std::fs::remove_dir_all(&path)
                } else {
                    std::fs::remove_file(&path)
                };
                if let Err(error) = removed {
                    tracing::warn!(path = %path.display(), %error, "Could not remove an old plugin version");
                }
            }
        }
    }

    /// Remove NeuroWatch's copy entirely (every version, `current`).
    pub(crate) fn remove_all(&self, plugin: OfficialPlugin) -> Result<(), Failure> {
        let dir = self.plugin_dir(plugin);
        match std::fs::remove_dir_all(&dir) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(failed(format!(
                "NeuroWatch could not remove {}: {error}",
                dir.display()
            ))),
        }
    }

    /// The unit file NeuroWatch writes for its copy.
    pub(crate) fn unit_text(&self, plugin: OfficialPlugin) -> Result<String, Failure> {
        let program = managed_program(&self.root, plugin);
        let program = program
            .to_str()
            .filter(|path| !path.chars().any(char::is_control))
            .ok_or_else(|| {
                failed(format!(
                    "NeuroWatch cannot run {} from {} (an unusual folder name)",
                    plugin.name(),
                    program.display()
                ))
            })?;
        Ok(format!(
            "{UNIT_MARKER}\n\
             # NeuroWatch rewrites this file when it updates the plugin and removes it\n\
             # when it uninstalls the plugin.\n\
             [Unit]\n\
             Description={name} (installed by NeuroWatch)\n\
             \n\
             [Service]\n\
             ExecStart=\"{exec}\"\n\
             Restart=on-failure\n\
             RestartSec=5\n\
             \n\
             [Install]\n\
             WantedBy=default.target\n",
            name = plugin.name(),
            exec = systemd_quoted(program),
        ))
    }

    /// Whether the unit file is NeuroWatch's (`Some(true)`), someone
    /// else's (`Some(false)`), or not there (`None`).
    pub(crate) fn unit_is_ours(&self, plugin: OfficialPlugin) -> Option<bool> {
        let path = self.unit_file(plugin);
        std::fs::symlink_metadata(&path).ok()?;
        let mut start = [0u8; 256];
        let read = std::fs::File::open(&path)
            .and_then(|mut file| file.read(&mut start))
            .unwrap_or(0);
        Some(
            start
                .get(..read)
                .unwrap_or_default()
                .starts_with(UNIT_MARKER.as_bytes()),
        )
    }

    /// Write the unit file (unless the same is there); never over one
    /// NeuroWatch did not write. Whether it changed.
    pub(crate) fn write_unit(&self, plugin: OfficialPlugin) -> Result<bool, Failure> {
        let path = self.unit_file(plugin);
        let text = self.unit_text(plugin)?;
        match self.unit_is_ours(plugin) {
            Some(false) => {
                return Err(failed(format!(
                    "A service file NeuroWatch did not write is in the way ({}); remove it, or start {} yourself",
                    path.display(),
                    plugin.name()
                )))
            }
            Some(true) if std::fs::read_to_string(&path).is_ok_and(|now| now == text) => {
                return Ok(false)
            }
            _ => {}
        }
        std::fs::create_dir_all(&self.unit_dir).map_err(|error| {
            failed(format!(
                "NeuroWatch could not make {}: {error}",
                self.unit_dir.display()
            ))
        })?;
        let temporary = self.unit_dir.join(format!(
            ".{}.nw-{}",
            catalogue::entry(plugin).linux_unit,
            uuid::Uuid::new_v4().simple()
        ));
        let written = receipt::write_synced(&temporary, text.as_bytes())
            .and_then(|()| std::fs::rename(&temporary, &path));
        if let Err(error) = written {
            let _ = std::fs::remove_file(&temporary);
            return Err(failed(format!(
                "NeuroWatch could not write {}: {error}",
                path.display()
            )));
        }
        Ok(true)
    }

    /// Remove the unit file when it is NeuroWatch's. Whether it was.
    pub(crate) fn remove_unit(&self, plugin: OfficialPlugin) -> Result<bool, Failure> {
        if self.unit_is_ours(plugin) != Some(true) {
            return Ok(false);
        }
        let path = self.unit_file(plugin);
        std::fs::remove_file(&path).map_err(|error| {
            failed(format!(
                "NeuroWatch could not remove {}: {error}",
                path.display()
            ))
        })?;
        Ok(true)
    }
}

/// `<dir>/<program>/bin/<program>`.
fn program_in(dir: &Path, plugin: OfficialPlugin) -> PathBuf {
    dir.join(plugin.binary()).join("bin").join(plugin.binary())
}

/// For a double-quoted systemd command: `\` and `"` escaped, `%` and `$`
/// doubled (specifiers and variables).
fn systemd_quoted(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '%' => out.push_str("%%"),
            '$' => out.push_str("$$"),
            c => out.push(c),
        }
    }
    out
}

/// SHA-256 of the file at `path` (at most `provenance::MAX_IMAGE_BYTES`).
pub(crate) fn hash_file(path: &Path) -> Option<[u8; 32]> {
    let file = std::fs::File::open(path).ok()?;
    provenance::sha256_limited(file, provenance::MAX_IMAGE_BYTES).ok()?
}

/// Make `dir` and the folders above it that are missing, private (0700).
fn make_private_dirs(dir: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::DirBuilderExt;
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)
}

/// A staging folder, removed unless kept.
struct Staging {
    path: Option<PathBuf>,
}

impl Staging {
    fn new(plugin_dir: &Path) -> std::io::Result<Self> {
        use std::os::unix::fs::DirBuilderExt;
        let path = plugin_dir.join(format!(".staging-{}", uuid::Uuid::new_v4().simple()));
        std::fs::DirBuilder::new().mode(0o700).create(&path)?;
        Ok(Self { path: Some(path) })
    }

    fn path(&self) -> &Path {
        self.path.as_deref().unwrap_or(Path::new(""))
    }

    /// Rename it to `destination` (which must not exist).
    fn keep_as(mut self, destination: &Path) -> std::io::Result<()> {
        let path = self.path.take().unwrap_or_default();
        let renamed = std::fs::rename(&path, destination);
        if renamed.is_err() {
            let _ = std::fs::remove_dir_all(&path);
        }
        renamed
    }
}

impl Drop for Staging {
    fn drop(&mut self) {
        if let Some(path) = self.path.take() {
            let _ = std::fs::remove_dir_all(path);
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)] // test code
mod tests {
    use super::*;

    #[test]
    fn systemd_paths_are_quoted() {
        assert_eq!(systemd_quoted("/home/ann/x"), "/home/ann/x");
        assert_eq!(
            systemd_quoted(r#"/home/a b/100%/$HOME/"q"\"#),
            r#"/home/a b/100%%/$$HOME/\"q\"\\"#
        );
    }

    #[test]
    fn the_unit_runs_the_current_version_and_says_whose_it_is() {
        let target = LinuxTarget {
            root: PathBuf::from("/home/ann/.local/share/neurowatch/plugins"),
            unit_dir: PathBuf::from("/home/ann/.config/systemd/user"),
            package_root: PathBuf::from("/"),
        };
        let text = target.unit_text(OfficialPlugin::Motion).unwrap();
        assert!(text.starts_with(UNIT_MARKER));
        assert!(text.contains(
            "ExecStart=\"/home/ann/.local/share/neurowatch/plugins/nw-motion/current/nw-motion/bin/nw-motion\"\n"
        ));
        assert!(text.contains("WantedBy=default.target\n"));
        assert!(text.contains("Description=NeuroWatch Motion (installed by NeuroWatch)\n"));
        assert_eq!(
            target.unit_file(OfficialPlugin::Detect),
            PathBuf::from("/home/ann/.config/systemd/user/nw-detect.service")
        );
        let odd = LinuxTarget {
            root: PathBuf::from("/home/ann\n/x"),
            ..target
        };
        assert_eq!(
            odd.unit_text(OfficialPlugin::Motion).unwrap_err().code,
            INSTALL_FAILED
        );
    }
}
