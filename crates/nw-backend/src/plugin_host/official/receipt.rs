//! What NeuroWatch records when it installs one of its own plugins itself: an
//! `install.json` receipt, kept beside the copy (never in `config.json`).
//!
//! - **Linux**: `<data dir>/neurowatch/plugins/<program>/<version>/install.json`,
//!   in the version folder whose `<program>/bin/<program>` it describes.
//! - **Windows**: `%LOCALAPPDATA%\NeuroWatch\plugins\<program>\install.json`.
//!   The copy itself is in the installer's folder
//!   (`%LOCALAPPDATA%\Programs\<name>`); the receipt stays out of it, so the
//!   plugin's own uninstaller (Windows Settings → Apps) still removes that
//!   folder completely. A receipt left behind then names a program that is
//!   gone, or whose hash differs: it matches nothing.
//!
//! Provenance ([`ReceiptLookup`]) trusts a copy as NeuroWatch's only when the
//! running program's SHA-256 equals the receipt's `binary_sha256`.
use crate::plugin_host::provenance::{self, OfficialPlugin, Receipt, ReceiptLookup};
use serde::{Deserialize, Serialize};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};

/// The receipt's file name.
pub(crate) const FILE: &str = "install.json";
/// Larger receipts are not read.
const LIMIT: u64 = 64 * 1024;

/// One install.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct InstallReceipt {
    /// The plugin's manifest id (`nw.motion`).
    pub plugin: String,
    /// `0.3.2`.
    pub version: String,
    /// The release tag it came from (`v0.3.2`).
    pub tag: String,
    /// The release file installed.
    pub asset: String,
    /// SHA-256 of that file, as its signed checksums list it (hex).
    pub asset_sha256: String,
    /// SHA-256 of the installed program (hex): Linux as it was unpacked,
    /// Windows as the installer left it.
    pub binary_sha256: String,
    /// When (UTC, RFC 3339).
    pub installed_at: String,
}

impl InstallReceipt {
    pub(crate) fn new(
        plugin: OfficialPlugin,
        version: &str,
        tag: &str,
        asset: &str,
        asset_sha256: &[u8; 32],
        binary_sha256: &[u8; 32],
    ) -> Self {
        let installed_at = time::OffsetDateTime::now_utc()
            .format(&time::format_description::well_known::Rfc3339)
            .unwrap_or_default();
        Self {
            plugin: plugin.manifest_id().to_owned(),
            version: version.to_owned(),
            tag: tag.to_owned(),
            asset: asset.to_owned(),
            asset_sha256: hex(asset_sha256),
            binary_sha256: hex(binary_sha256),
            installed_at,
        }
    }

    /// The installed program's SHA-256.
    pub(crate) fn binary_hash(&self) -> Option<[u8; 32]> {
        unhex32(&self.binary_sha256)
    }

    /// Write it to `path`: a temporary file beside it, flushed to disk, then
    /// renamed over it.
    pub(crate) fn write(&self, path: &Path) -> io::Result<()> {
        let text = serde_json::to_vec_pretty(self).map_err(io::Error::other)?;
        let name = path
            .file_name()
            .ok_or_else(|| io::Error::other("a receipt needs a file name"))?;
        let mut temporary_name = name.to_owned();
        temporary_name.push(".tmp");
        let temporary = path.with_file_name(temporary_name);
        let written = write_synced(&temporary, &text);
        if let Err(error) = written.and_then(|()| std::fs::rename(&temporary, path)) {
            let _ = std::fs::remove_file(&temporary);
            return Err(error);
        }
        Ok(())
    }

    /// The receipt at `path`; `None` when missing, too large or unreadable.
    pub(crate) fn read(path: &Path) -> Option<Self> {
        let file = std::fs::File::open(path).ok()?;
        let mut text = Vec::new();
        file.take(LIMIT + 1).read_to_end(&mut text).ok()?;
        if text.len() as u64 > LIMIT {
            return None;
        }
        serde_json::from_slice(&text).ok()
    }
}

/// `bytes` written to a new `path`, flushed to disk.
pub(crate) fn write_synced(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let mut file = std::fs::File::create(path)?;
    file.write_all(bytes)?;
    file.sync_all()
}

/// Where this computer keeps receipts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ReceiptStore {
    /// `<root>/<program>/<version>/install.json`; `root` is the managed root
    /// as provenance resolves it (`<data dir>/neurowatch/plugins`).
    Linux { root: PathBuf },
    /// `<dir>/<program>/install.json` (`%LOCALAPPDATA%\NeuroWatch\plugins`).
    Windows { dir: PathBuf },
    /// Nowhere: no copy is NeuroWatch's.
    None,
}

impl ReceiptStore {
    /// The receipts of the user the recorder runs as.
    pub(crate) fn for_this_user(places: &provenance::InstallPlaces) -> Self {
        match places {
            provenance::InstallPlaces::Linux(places) => match &places.managed_root {
                Some(root) => Self::Linux { root: root.clone() },
                None => Self::None,
            },
            provenance::InstallPlaces::Windows(_) => match dirs::data_local_dir() {
                Some(local) => Self::Windows {
                    dir: local.join("NeuroWatch").join("plugins"),
                },
                None => Self::None,
            },
            provenance::InstallPlaces::Unsupported => Self::None,
        }
    }

    /// Where `plugin`'s receipt is: for `version` on Linux (a version folder
    /// name, or none), the one receipt on Windows.
    pub(crate) fn path(&self, plugin: OfficialPlugin, version: Option<&str>) -> Option<PathBuf> {
        match self {
            Self::Linux { root } => {
                let version = version.filter(|version| provenance::valid_version(version))?;
                Some(root.join(plugin.binary()).join(version).join(FILE))
            }
            Self::Windows { dir } => Some(dir.join(plugin.binary()).join(FILE)),
            Self::None => None,
        }
    }

    /// `plugin`'s receipt, when it is one and (on Linux) for `version`.
    pub(crate) fn read(
        &self,
        plugin: OfficialPlugin,
        version: Option<&str>,
    ) -> Option<InstallReceipt> {
        let receipt = InstallReceipt::read(&self.path(plugin, version)?)?;
        let version_matches = match self {
            Self::Linux { .. } => version == Some(receipt.version.as_str()),
            Self::Windows { .. } | Self::None => true,
        };
        (receipt.plugin == plugin.manifest_id()
            && version_matches
            && provenance::valid_version(&receipt.version)
            && receipt.binary_hash().is_some())
        .then_some(receipt)
    }
}

impl ReceiptLookup for ReceiptStore {
    fn receipt(&self, plugin: OfficialPlugin, version: Option<&str>) -> Option<Receipt> {
        let receipt = self.read(plugin, version)?;
        Some(Receipt {
            binary_sha256: receipt.binary_hash()?,
            version: receipt.version,
        })
    }
}

/// Lower-case hexadecimal.
pub(crate) fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    bytes.iter().fold(String::new(), |mut out, byte| {
        let _ = write!(out, "{byte:02x}");
        out
    })
}

/// Exactly 64 lower-case hexadecimal digits (as [`hex`] writes them); no
/// sign, space or upper case.
pub(crate) fn unhex32(text: &str) -> Option<[u8; 32]> {
    let (pairs, rest) = text.as_bytes().as_chunks::<2>();
    if pairs.len() != 32 || !rest.is_empty() {
        return None;
    }
    let mut out = [0u8; 32];
    for (slot, &[high, low]) in out.iter_mut().zip(pairs) {
        *slot = (hex_digit(high)? << 4) | hex_digit(low)?;
    }
    Some(out)
}

/// The value of one lower-case hexadecimal digit.
fn hex_digit(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        _ => None,
    }
}

/// Platform-neutral: these run on Windows too.
#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)] // test code
mod tests {
    use super::*;
    use crate::plugin_host::provenance::{
        classify, InstallPlaces, InstallSource, LinuxPlaces, PeerProcess, Provenance, SystemFiles,
        WindowsPlaces,
    };

    struct Dir(PathBuf);

    impl Dir {
        fn new() -> Self {
            let dir =
                std::env::temp_dir().join(format!("nw-receipt-{}", uuid::Uuid::new_v4().simple()));
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }
    }

    impl Drop for Dir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn receipt(plugin: OfficialPlugin, version: &str, binary: [u8; 32]) -> InstallReceipt {
        InstallReceipt::new(
            plugin,
            version,
            &format!("v{version}"),
            "nw-motion-linux-x86_64.tar.gz",
            &[7; 32],
            &binary,
        )
    }

    #[test]
    fn hex_both_ways() {
        let bytes: [u8; 32] = std::array::from_fn(|i| (i * 9) as u8);
        assert_eq!(unhex32(&hex(&bytes)), Some(bytes));
        assert_eq!(hex(&[0, 0xab, 0x10]), "00ab10");
        assert_eq!(unhex32("00"), None);
        assert_eq!(unhex32(&"zz".repeat(32)), None);
        assert_eq!(unhex32(&"+1".repeat(32)), None);
        assert_eq!(unhex32(&"AB".repeat(32)), None);
        assert_eq!(unhex32(&" 1".repeat(32)), None);
        assert_eq!(unhex32(&"a".repeat(63)), None);
        assert_eq!(unhex32(&"a".repeat(65)), None);
        // 64 bytes but not 64 characters.
        assert_eq!(unhex32(&"é".repeat(32)), None);
    }

    #[test]
    fn a_receipt_is_written_and_read_back() {
        let dir = Dir::new();
        let path = dir.0.join(FILE);
        let written = receipt(OfficialPlugin::Motion, "0.3.2", [3; 32]);
        written.write(&path).unwrap();
        assert!(!dir.0.join("install.json.tmp").exists());
        let read = InstallReceipt::read(&path).unwrap();
        assert_eq!(read, written);
        assert_eq!(read.binary_hash(), Some([3; 32]));
        assert_eq!(read.asset_sha256, "07".repeat(32));
        assert!(read.installed_at.ends_with('Z'), "{}", read.installed_at);
        // Written over: the new one.
        receipt(OfficialPlugin::Motion, "0.3.3", [4; 32])
            .write(&path)
            .unwrap();
        assert_eq!(InstallReceipt::read(&path).unwrap().version, "0.3.3");
        // Unreadable or too large: none.
        std::fs::write(&path, b"{not json").unwrap();
        assert_eq!(InstallReceipt::read(&path), None);
        std::fs::write(&path, vec![b' '; LIMIT as usize + 1]).unwrap();
        assert_eq!(InstallReceipt::read(&path), None);
        assert_eq!(InstallReceipt::read(&dir.0.join("missing.json")), None);
    }

    #[test]
    fn the_store_finds_each_plugins_receipt_where_it_belongs() {
        let dir = Dir::new();
        let linux = ReceiptStore::Linux {
            root: dir.0.join("plugins"),
        };
        let path = linux.path(OfficialPlugin::Motion, Some("0.3.2")).unwrap();
        assert_eq!(path, dir.0.join("plugins/nw-motion/0.3.2/install.json"));
        // No version, or a version that is not a folder name: nowhere.
        assert_eq!(linux.path(OfficialPlugin::Motion, None), None);
        assert_eq!(linux.path(OfficialPlugin::Motion, Some("../x")), None);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        receipt(OfficialPlugin::Motion, "0.3.2", [3; 32])
            .write(&path)
            .unwrap();
        let found = linux
            .receipt(OfficialPlugin::Motion, Some("0.3.2"))
            .unwrap();
        assert_eq!(found.version, "0.3.2");
        assert_eq!(found.binary_sha256, [3; 32]);
        assert_eq!(linux.receipt(OfficialPlugin::Motion, Some("0.3.1")), None);
        assert_eq!(linux.receipt(OfficialPlugin::Detect, Some("0.3.2")), None);
        // A receipt for another version in this folder is not this one's.
        receipt(OfficialPlugin::Motion, "0.3.1", [3; 32])
            .write(&path)
            .unwrap();
        assert_eq!(linux.receipt(OfficialPlugin::Motion, Some("0.3.2")), None);

        let windows = ReceiptStore::Windows {
            dir: dir.0.join("NeuroWatch").join("plugins"),
        };
        let path = windows.path(OfficialPlugin::Detect, None).unwrap();
        assert_eq!(
            path,
            dir.0
                .join("NeuroWatch")
                .join("plugins")
                .join("nw-detect")
                .join(FILE)
        );
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        receipt(OfficialPlugin::Detect, "0.2.2", [5; 32])
            .write(&path)
            .unwrap();
        assert_eq!(
            windows
                .receipt(OfficialPlugin::Detect, None)
                .unwrap()
                .version,
            "0.2.2"
        );
        // A receipt naming the other plugin is no receipt.
        receipt(OfficialPlugin::Motion, "0.2.2", [5; 32])
            .write(&path)
            .unwrap();
        assert_eq!(windows.receipt(OfficialPlugin::Detect, None), None);
        assert_eq!(
            ReceiptStore::None.receipt(OfficialPlugin::Detect, None),
            None
        );
    }

    /// Provenance, given the store, tells a managed copy by its receipt.
    #[test]
    fn provenance_recognises_a_managed_copy_by_its_receipt() {
        let dir = Dir::new();
        let root = dir.0.join("plugins");
        let store = ReceiptStore::Linux { root: root.clone() };
        let places = InstallPlaces::Linux(LinuxPlaces {
            managed_root: Some(root.clone()),
            package_root: dir.0.join("root"),
            trusted_owner: 0,
        });
        let program = root.join("nw-motion/0.3.2/nw-motion/bin/nw-motion");
        let peer = |hash: [u8; 32]| PeerProcess {
            pid: 1,
            same_user: true,
            image: Some(program.clone()),
            image_sha256: Some(hash),
            deleted: false,
            image_file: None,
        };
        let check = |peer: &PeerProcess| classify(peer, "nw.motion", &places, &store, &SystemFiles);
        assert_eq!(
            check(&peer([3; 32])),
            Provenance::Manual {
                reason: provenance::NO_RECEIPT.into()
            }
        );
        let path = store.path(OfficialPlugin::Motion, Some("0.3.2")).unwrap();
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        receipt(OfficialPlugin::Motion, "0.3.2", [3; 32])
            .write(&path)
            .unwrap();
        assert_eq!(
            check(&peer([3; 32])),
            Provenance::Official {
                plugin: OfficialPlugin::Motion,
                source: InstallSource::RecorderManaged {
                    version: "0.3.2".into()
                }
            }
        );
        assert_eq!(
            check(&peer([4; 32])),
            Provenance::Manual {
                reason: provenance::CHANGED.into()
            }
        );

        // Windows: the install folder, official only with a receipt whose
        // hash matches the running program.
        let programs = dir.0.join("Programs");
        let windows_places = InstallPlaces::Windows(WindowsPlaces {
            programs: Some(programs.to_string_lossy().into_owned()),
        });
        let windows_store = ReceiptStore::Windows {
            dir: dir.0.join("receipts"),
        };
        let exe = PeerProcess {
            image: Some(PathBuf::from(format!(
                "{}\\NeuroWatch Motion\\bin\\nw-motion.exe",
                programs.to_string_lossy()
            ))),
            ..peer([6; 32])
        };
        let check = || {
            classify(
                &exe,
                "nw.motion",
                &windows_places,
                &windows_store,
                &SystemFiles,
            )
        };
        assert_eq!(
            check(),
            Provenance::Manual {
                reason: provenance::NO_RECEIPT.into()
            }
        );
        let path = windows_store.path(OfficialPlugin::Motion, None).unwrap();
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        // A receipt for another program (the installer ran over the copy).
        receipt(OfficialPlugin::Motion, "0.3.1", [5; 32])
            .write(&path)
            .unwrap();
        assert_eq!(
            check(),
            Provenance::Manual {
                reason: provenance::NOT_THE_COPY_INSTALLED.into()
            }
        );
        receipt(OfficialPlugin::Motion, "0.3.2", [6; 32])
            .write(&path)
            .unwrap();
        assert_eq!(
            check(),
            Provenance::Official {
                plugin: OfficialPlugin::Motion,
                source: InstallSource::RecorderManaged {
                    version: "0.3.2".into()
                }
            }
        );
        // An unreadable receipt is none.
        std::fs::write(&path, b"{not json").unwrap();
        assert_eq!(
            check(),
            Provenance::Manual {
                reason: provenance::NO_RECEIPT.into()
            }
        );
    }
}
