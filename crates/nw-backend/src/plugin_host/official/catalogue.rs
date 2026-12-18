//! What NeuroWatch knows about each of its own plugins before connecting to
//! it: what it is, where its releases are published, how its packages install
//! and start it, where it listens on this computer, and what it may ask for.
use crate::plugin_host::provenance::OfficialPlugin;

/// One official plugin's facts.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Entry {
    pub plugin: OfficialPlugin,
    /// One sentence, for the list of plugins.
    pub summary: &'static str,
    /// `owner/name` on GitHub, where its releases are published.
    pub repository: &'static str,
    /// The systemd unit its Linux packages install, started as the user.
    pub linux_unit: &'static str,
    /// Its socket's file name under `<runtime dir>/neurowatch/plugins/`.
    pub socket_file: &'static str,
    /// Its Windows pipe's name (`\\.\pipe\<name>`).
    pub windows_pipe: &'static str,
    /// The program the Windows installer starts it with at sign-in, in its
    /// `bin` folder.
    pub windows_launcher: &'static str,
    /// The oldest version approved without asking: the first release whose
    /// checksums are signed by its release workflow. Every release speaks
    /// the signed hello.
    pub min_version: &'static str,
    /// Everything it asks for. A copy asking for more is approved by hand.
    pub permissions: &'static [&'static str],
}

static MOTION: Entry = Entry {
    plugin: OfficialPlugin::Motion,
    summary: "Finds movement in your cameras' video and reports motion events.",
    repository: "ttheekw/Neurowatch-Motion",
    linux_unit: "nw-motion.service",
    socket_file: "nw-motion.sock",
    windows_pipe: "neurowatch-motion",
    windows_launcher: "nw-motion-launcher.exe",
    min_version: "0.2.3",
    permissions: &["video", "events", "overlays", "decoded_frames", "web_ui"],
};

static DETECT: Entry = Entry {
    plugin: OfficialPlugin::Detect,
    summary: "Finds people, vehicles, animals and other objects in your cameras' video.",
    repository: "ttheekw/Neurowatch-Detector",
    linux_unit: "nw-detect.service",
    socket_file: "nw-detect.sock",
    windows_pipe: "neurowatch-detect",
    windows_launcher: "nw-detect-launcher.exe",
    min_version: "0.1.1",
    permissions: &["video", "events", "overlays", "decoded_frames"],
};

pub(crate) fn entry(plugin: OfficialPlugin) -> &'static Entry {
    match plugin {
        OfficialPlugin::Motion => &MOTION,
        OfficialPlugin::Detect => &DETECT,
    }
}

impl Entry {
    /// Where its Linux package installs it: `/opt/<program>`.
    pub(crate) fn linux_package_dir(&self) -> String {
        format!("/opt/{}", self.plugin.binary())
    }

    /// Its folder under `%LOCALAPPDATA%\Programs` (the per-user installer's).
    pub(crate) fn windows_folder(&self) -> &'static str {
        self.plugin.name()
    }

    /// The release file NeuroWatch installs it from on `platform`: the
    /// portable Linux archive (it runs from any folder, with its own
    /// GStreamer) or the per-user Windows installer. Each release also
    /// publishes copies with the version in the name, with the same bytes.
    pub(crate) fn asset(&self, platform: &Platform) -> Option<String> {
        let program = self.plugin.binary();
        match (platform.os, platform.arch.as_str()) {
            (Os::Linux, "x86_64") => Some(format!("{program}-linux-x86_64.tar.gz")),
            (Os::Linux, "aarch64") => Some(format!("{program}-linux-arm64.tar.gz")),
            (Os::Windows, "x86_64") => Some(format!("{program}-windows-x86_64-setup.exe")),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Os {
    Linux,
    Windows,
    Other,
}

/// The system the recorder runs on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Platform {
    pub os: Os,
    /// `std::env::consts::ARCH`: `x86_64`, `aarch64`, …
    pub arch: String,
}

impl Platform {
    pub(crate) fn this() -> Self {
        let os = if cfg!(target_os = "linux") {
            Os::Linux
        } else if cfg!(windows) {
            Os::Windows
        } else {
            Os::Other
        };
        Self {
            os,
            arch: std::env::consts::ARCH.to_owned(),
        }
    }

    /// Whether `plugin` is published for this system; why not, in plain words.
    pub(crate) fn supported(&self, plugin: OfficialPlugin) -> Result<(), String> {
        let published = matches!(
            (self.os, self.arch.as_str()),
            (Os::Linux, "x86_64" | "aarch64") | (Os::Windows, "x86_64")
        );
        if published {
            Ok(())
        } else {
            Err(format!(
                "{} is published for Windows on 64-bit PCs and for Linux on 64-bit PCs and ARM, not for this computer",
                plugin.name()
            ))
        }
    }
}

/// The address `plugin` listens on by default on a computer running `os`,
/// with `runtime_dir` its user's runtime folder (see [`runtime_dir`]).
pub(crate) fn default_address(plugin: OfficialPlugin, os: Os, runtime_dir: &str) -> String {
    let entry = entry(plugin);
    match os {
        Os::Windows => format!(r"pipe:\\.\pipe\{}", entry.windows_pipe),
        Os::Linux | Os::Other => format!(
            "unix:{runtime_dir}/neurowatch/plugins/{}",
            entry.socket_file
        ),
    }
}

/// `$XDG_RUNTIME_DIR`, else `/tmp`: the folder the recorder expects a
/// plugin's default socket in, as `legacy_motion::standalone_address` and the
/// desktop's Add Plugin do.
pub(crate) fn runtime_dir() -> String {
    std::env::var("XDG_RUNTIME_DIR")
        .ok()
        .filter(|dir| !dir.is_empty())
        .unwrap_or_else(|| "/tmp".into())
}

/// `version` is `minimum` or later. Versions are `MAJOR.MINOR.PATCH` with an
/// optional `v` before, `-pre-release` (older than the release) and
/// `+build` (ignored) after. A version that cannot be read is not.
pub(crate) fn at_least(version: &str, minimum: &str) -> bool {
    match (version_key(version), version_key(minimum)) {
        (Some(version), Some(minimum)) => version >= minimum,
        _ => false,
    }
}

/// `version` is later than `than` (both readable; build data ignored).
pub(crate) fn newer(version: &str, than: &str) -> bool {
    at_least(version, than) && !at_least(than, version)
}

/// `(major, minor, patch, is a release)`: a release sorts after its
/// pre-releases.
fn version_key(text: &str) -> Option<(u64, u64, u64, bool)> {
    let text = text.trim();
    let text = text.strip_prefix('v').unwrap_or(text);
    let text = text.split_once('+').map_or(text, |(version, _)| version);
    let (core, release) = match text.split_once('-') {
        Some((core, pre)) if !pre.is_empty() => (core, false),
        Some(_) => return None,
        None => (text, true),
    };
    let mut parts = core.split('.');
    let mut number = || -> Option<u64> {
        let part = parts.next()?;
        if part.is_empty() || part.len() > 20 || !part.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        part.parse().ok()
    };
    let key = (number()?, number()?, number()?, release);
    parts.next().is_none().then_some(key)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn versions_compare_as_releases_do() {
        for (version, minimum, expected) in [
            ("0.2.3", "0.2.3", true),
            ("0.3.2", "0.2.3", true),
            ("1.0.0", "0.9.9", true),
            ("0.10.0", "0.9.0", true),
            ("v0.2.3", "0.2.3", true),
            ("0.2.3+build.5", "0.2.3", true),
            ("0.2.2", "0.2.3", false),
            ("0.2.3-rc.1", "0.2.3", false),
            ("0.2.4-rc.1", "0.2.3", true),
            ("0.1.0", "0.1.1", false),
            ("0.2", "0.2.3", false),
            ("0.2.3.4", "0.2.3", false),
            ("0.2.x", "0.2.3", false),
            ("", "0.2.3", false),
            ("0.2.3-", "0.2.3", false),
            ("-1.0.0", "0.2.3", false),
        ] {
            assert_eq!(
                at_least(version, minimum),
                expected,
                "{version} >= {minimum}"
            );
        }
    }

    #[test]
    fn newer_is_strictly_later() {
        assert!(newer("0.3.2", "0.3.1"));
        assert!(newer("0.3.2", "0.3.2-rc.1"));
        assert!(!newer("0.3.2", "0.3.2"));
        assert!(!newer("0.3.2+build.1", "0.3.2"));
        assert!(!newer("0.3.1", "0.3.2"));
        assert!(!newer("0.3.x", "0.3.1"));
        assert!(!newer("0.3.2", "unknown"));
    }

    #[test]
    fn each_release_file_is_named_for_its_platform() {
        let platform = |os, arch: &str| Platform {
            os,
            arch: arch.into(),
        };
        let motion = entry(OfficialPlugin::Motion);
        let detect = entry(OfficialPlugin::Detect);
        assert_eq!(
            motion.asset(&platform(Os::Linux, "x86_64")).as_deref(),
            Some("nw-motion-linux-x86_64.tar.gz")
        );
        assert_eq!(
            motion.asset(&platform(Os::Linux, "aarch64")).as_deref(),
            Some("nw-motion-linux-arm64.tar.gz")
        );
        assert_eq!(
            detect.asset(&platform(Os::Windows, "x86_64")).as_deref(),
            Some("nw-detect-windows-x86_64-setup.exe")
        );
        assert_eq!(motion.asset(&platform(Os::Windows, "aarch64")), None);
        assert_eq!(detect.asset(&platform(Os::Other, "x86_64")), None);
        // Every platform it is published for has a release file.
        for (os, arch) in [
            (Os::Linux, "x86_64"),
            (Os::Linux, "aarch64"),
            (Os::Windows, "x86_64"),
        ] {
            let platform = platform(os, arch);
            assert!(platform.supported(OfficialPlugin::Motion).is_ok());
            assert!(motion.asset(&platform).is_some());
        }
    }

    #[test]
    fn each_plugin_has_its_own_facts() {
        for plugin in OfficialPlugin::ALL {
            let entry = entry(plugin);
            assert_eq!(entry.plugin, plugin);
            assert!(entry.linux_unit.starts_with(plugin.binary()));
            assert!(entry.socket_file.starts_with(plugin.binary()));
            assert!(entry.windows_launcher.starts_with(plugin.binary()));
            assert_eq!(
                entry.linux_package_dir(),
                format!("/opt/{}", plugin.binary())
            );
            assert_eq!(entry.windows_folder(), plugin.name());
            assert!(version_key(entry.min_version).is_some());
            for permission in entry.permissions {
                assert!(
                    [
                        "video",
                        "audio",
                        "decoded_frames",
                        "events",
                        "overlays",
                        "web_ui"
                    ]
                    .contains(permission),
                    "{permission}"
                );
            }
            assert!(!entry.permissions.contains(&"audio"));
        }
        assert_eq!(
            entry(OfficialPlugin::Detect).windows_pipe,
            "neurowatch-detect"
        );
    }

    #[test]
    fn default_addresses() {
        assert_eq!(
            default_address(OfficialPlugin::Detect, Os::Linux, "/run/user/1000"),
            "unix:/run/user/1000/neurowatch/plugins/nw-detect.sock"
        );
        assert_eq!(
            default_address(OfficialPlugin::Motion, Os::Windows, "ignored"),
            r"pipe:\\.\pipe\neurowatch-motion"
        );
        assert_eq!(
            default_address(OfficialPlugin::Detect, Os::Windows, "ignored"),
            r"pipe:\\.\pipe\neurowatch-detect"
        );
    }

    /// A bundled-era Motion server is moved to this very address
    /// (`legacy_motion::migrate`), so Enable finds it there.
    #[test]
    fn motions_default_address_is_where_the_bundled_era_server_was_moved() {
        assert_eq!(
            default_address(OfficialPlugin::Motion, Platform::this().os, &runtime_dir()),
            crate::plugin_host::legacy_motion::standalone_address()
        );
    }

    #[test]
    fn published_platforms() {
        let platform = |os, arch: &str| Platform {
            os,
            arch: arch.into(),
        };
        for (os, arch) in [
            (Os::Linux, "x86_64"),
            (Os::Linux, "aarch64"),
            (Os::Windows, "x86_64"),
        ] {
            assert!(platform(os, arch).supported(OfficialPlugin::Motion).is_ok());
        }
        for (os, arch) in [
            (Os::Linux, "arm"),
            (Os::Linux, "riscv64"),
            (Os::Windows, "aarch64"),
            (Os::Windows, "x86"),
            (Os::Other, "aarch64"),
        ] {
            let reason = platform(os, arch)
                .supported(OfficialPlugin::Detect)
                .unwrap_err();
            assert!(
                reason.starts_with("NeuroWatch Detect is published"),
                "{reason}"
            );
        }
    }
}
