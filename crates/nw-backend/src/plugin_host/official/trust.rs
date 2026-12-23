//! Whether an official plugin may be approved without asking: only when
//! every check passes. Pure; [`super::adopt`] gathers what it is given.
use super::catalogue;
use crate::plugin_host::discovery::address_key;
use crate::plugin_host::provenance::{InstallSource, OfficialPlugin, Provenance};
use nw_analytics_protocol::{address::Address, messages::Manifest};

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum TrustDecision {
    /// Every check passed: the key it proved may be approved.
    Official {
        plugin: OfficialPlugin,
        source: InstallSource,
    },
    /// An administrator approves it on the Plugins page; `reason` says why
    /// it was not approved automatically, in plain words.
    Manual { reason: String },
}

pub(crate) const NOT_LOCAL: &str = "Only a plugin on this computer, reached over its private local connection, can be approved automatically";

/// What was learned about one plugin connection.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Checked<'a> {
    /// The address the server is configured with (the one inspected).
    pub address: &'a str,
    /// The manifest from the signed hello, verified on that connection; or
    /// why there was none.
    pub hello: Result<&'a Manifest, &'a str>,
    /// Where the program behind that same connection was installed from.
    pub provenance: &'a Provenance,
}

/// `Official` only when (a) `checked.address` is `default_address` (never a
/// `tcp:`, `tls:` or `quic:` one), (b) the signed hello was verified and its
/// manifest is `plugin`'s at its minimum version or later, (c) the program
/// behind that connection is `plugin`'s installed copy, and (d) it asks for
/// nothing beyond what `plugin` is known to need. Each failing check gives
/// its own reason, the first in that order.
pub(crate) fn decide(
    plugin: OfficialPlugin,
    default_address: &str,
    checked: &Checked<'_>,
) -> TrustDecision {
    match check(plugin, default_address, checked) {
        Ok(source) => TrustDecision::Official { plugin, source },
        Err(reason) => TrustDecision::Manual { reason },
    }
}

fn check(
    plugin: OfficialPlugin,
    default_address: &str,
    checked: &Checked<'_>,
) -> Result<InstallSource, String> {
    let entry = catalogue::entry(plugin);
    let name = plugin.name();
    // (a) Its own address on this computer.
    match Address::parse(checked.address) {
        Ok(Address::Unix(_) | Address::Pipe(_)) => {}
        _ => return Err(NOT_LOCAL.to_owned()),
    }
    let here = address_key(checked.address).ok();
    if here.is_none() || here != address_key(default_address).ok() {
        return Err(format!(
            "This is not the address {name} listens on by default on this computer"
        ));
    }
    // (b) It proved who it is, and is this plugin at a supported version.
    let manifest = checked
        .hello
        .map_err(|error| format!("{name} did not prove its identity: {error}"))?;
    if manifest.identity.is_none() {
        return Err(format!("{name} did not prove its identity"));
    }
    if manifest.id != plugin.manifest_id() {
        return Err(format!(
            "The plugin at this address is not {name} (it says it is {:?})",
            shown(&manifest.id)
        ));
    }
    if !catalogue::at_least(&manifest.version, entry.min_version) {
        return Err(format!(
            "{name} {} is too old to be approved automatically: update it to {} or later",
            shown(&manifest.version),
            entry.min_version
        ));
    }
    // (c) The program behind that connection is the installed copy.
    let source = match checked.provenance {
        Provenance::Official {
            plugin: found,
            source,
        } if *found == plugin => source.clone(),
        Provenance::Official { .. } => {
            return Err(format!("The program behind this plugin is not {name}"))
        }
        Provenance::Manual { reason } => return Err(reason.clone()),
    };
    // (d) Nothing beyond what it is known to need.
    let extra: Vec<String> = manifest
        .permissions
        .iter()
        .filter(|permission| !entry.permissions.contains(&permission.as_str()))
        .map(|permission| shown(permission.as_str()))
        .collect();
    if !extra.is_empty() {
        return Err(format!(
            "{name} asks for more than it normally needs ({}): approve it yourself only if you expect this",
            extra.join(", ")
        ));
    }
    Ok(source)
}

/// Text a plugin sent, short and without control characters.
fn shown(text: &str) -> String {
    text.chars().filter(|c| !c.is_control()).take(64).collect()
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)] // test code
mod tests {
    use super::*;
    use crate::plugin_host::provenance::{
        classify, FileFacts, FileKind, Files, InstallPlaces, LinuxPlaces, NoReceipts, PeerProcess,
        Receipt, ReceiptLookup, SystemFiles, WindowsPlaces, CHANGED, NOT_INSTALLED,
        NOT_SYSTEM_OWNED, NOT_THE_COPY_INSTALLED, NO_RECEIPT, OTHER_USER, REPLACED, UNREADABLE,
    };

    const DEFAULT: &str = "unix:/run/user/1000/neurowatch/plugins/nw-motion.sock";

    fn manifest(id: &str, version: &str, permissions: &[&str]) -> Manifest {
        let mut manifest: Manifest = serde_json::from_value(serde_json::json!({
            "id": id, "name": "Motion", "vendor": "NeuroWatch", "version": version,
            "protocol": 1, "permissions": permissions,
            "media": {"video": {"stream": "sub", "codecs": ["h264"]}}
        }))
        .unwrap();
        nw_analytics_sdk::identity::sign_manifest(
            &mut manifest,
            &nw_analytics_sdk::identity::SigningKey::from_bytes(&[5; 32]),
            "00",
            "",
        )
        .unwrap();
        manifest
    }

    fn good() -> Manifest {
        manifest(
            "nw.motion",
            "0.3.2",
            &["video", "events", "overlays", "decoded_frames", "web_ui"],
        )
    }

    fn package() -> Provenance {
        Provenance::Official {
            plugin: OfficialPlugin::Motion,
            source: InstallSource::LinuxPackage,
        }
    }

    fn manual(reason: &str) -> Provenance {
        Provenance::Manual {
            reason: reason.into(),
        }
    }

    fn decided(
        address: &str,
        hello: Result<&Manifest, &str>,
        provenance: &Provenance,
    ) -> TrustDecision {
        decide(
            OfficialPlugin::Motion,
            DEFAULT,
            &Checked {
                address,
                hello,
                provenance,
            },
        )
    }

    fn reason_of(decision: TrustDecision) -> String {
        match decision {
            TrustDecision::Manual { reason } => reason,
            official => panic!("approved: {official:?}"),
        }
    }

    #[test]
    fn every_check_passing_approves() {
        let motion = good();
        assert_eq!(
            decided(DEFAULT, Ok(&motion), &package()),
            TrustDecision::Official {
                plugin: OfficialPlugin::Motion,
                source: InstallSource::LinuxPackage
            }
        );
        // Fewer permissions than known, the minimum version and a managed
        // copy pass too.
        let fewer = manifest_at("0.2.3", &["video", "events"]);
        let managed = Provenance::Official {
            plugin: OfficialPlugin::Motion,
            source: InstallSource::RecorderManaged {
                version: "0.2.3".into(),
            },
        };
        assert_eq!(
            decided(DEFAULT, Ok(&fewer), &managed),
            TrustDecision::Official {
                plugin: OfficialPlugin::Motion,
                source: InstallSource::RecorderManaged {
                    version: "0.2.3".into()
                }
            }
        );
        let detect = manifest(
            "nw.detect",
            "0.1.1",
            &["video", "events", "overlays", "decoded_frames"],
        );
        assert_eq!(
            decide(
                OfficialPlugin::Detect,
                r"pipe:\\.\pipe\neurowatch-detect",
                &Checked {
                    address: r"pipe:\\.\pipe\NeuroWatch-Detect",
                    hello: Ok(&detect),
                    provenance: &Provenance::Official {
                        plugin: OfficialPlugin::Detect,
                        source: InstallSource::RecorderManaged {
                            version: "0.1.1".into()
                        }
                    },
                }
            ),
            TrustDecision::Official {
                plugin: OfficialPlugin::Detect,
                source: InstallSource::RecorderManaged {
                    version: "0.1.1".into()
                }
            },
            "pipe names compare without case"
        );
    }

    /// Receipts NeuroWatch kept: (plugin, version, hash).
    struct Kept(Vec<(OfficialPlugin, &'static str, [u8; 32])>);

    impl ReceiptLookup for Kept {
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

    /// What the program behind `image` is, as `adopt` asks, then the decision
    /// with every other check passing.
    fn decided_for(
        image: &str,
        hash: Option<[u8; 32]>,
        places: &InstallPlaces,
        receipts: &dyn ReceiptLookup,
        files: &dyn Files,
    ) -> TrustDecision {
        let peer = PeerProcess {
            pid: 1234,
            same_user: true,
            image: Some(image.into()),
            image_sha256: hash,
            deleted: false,
            image_file: Some(FileFacts {
                kind: FileKind::File,
                owner: 0,
                mode: 0o100_755,
                device: 1,
                inode: 42,
            }),
        };
        let provenance = classify(&peer, "nw.motion", places, receipts, files);
        decided(DEFAULT, Ok(&good()), &provenance)
    }

    #[test]
    fn a_windows_copy_is_approved_only_when_its_program_matches_neurowatchs_receipt() {
        let places = InstallPlaces::Windows(WindowsPlaces {
            programs: Some(r"C:\Users\Ann\AppData\Local\Programs".into()),
        });
        let installed =
            r"\\?\C:\Users\Ann\AppData\Local\Programs\NeuroWatch Motion\bin\nw-motion.exe";
        let receipt = Kept(vec![(OfficialPlugin::Motion, "0.3.2", [3; 32])]);
        let check = |hash: Option<[u8; 32]>, receipts: &dyn ReceiptLookup| {
            decided_for(installed, hash, &places, receipts, &SystemFiles)
        };
        // Installed by NeuroWatch from a signed release and unchanged.
        assert_eq!(
            check(Some([3; 32]), &receipt),
            TrustDecision::Official {
                plugin: OfficialPlugin::Motion,
                source: InstallSource::RecorderManaged {
                    version: "0.3.2".into()
                }
            }
        );
        // The user can write to that folder: without a receipt whose hash
        // matches, the copy waits for an administrator, with the reason.
        assert_eq!(reason_of(check(Some([3; 32]), &NoReceipts)), NO_RECEIPT);
        assert_eq!(
            reason_of(check(Some([4; 32]), &receipt)),
            NOT_THE_COPY_INSTALLED
        );
        assert_eq!(reason_of(check(None, &receipt)), UNREADABLE);
        assert_eq!(reason_of(check(None, &NoReceipts)), NO_RECEIPT);
    }

    #[test]
    fn linux_package_and_managed_copies_are_still_approved() {
        let places = InstallPlaces::Linux(LinuxPlaces {
            managed_root: Some("/home/ann/.local/share/neurowatch/plugins".into()),
            package_root: "/".into(),
            trusted_owner: 0,
        });
        let package = PackageFiles;
        let opt = "/opt/nw-motion/bin/nw-motion";
        assert_eq!(
            decided_for(opt, Some([3; 32]), &places, &NoReceipts, &package),
            TrustDecision::Official {
                plugin: OfficialPlugin::Motion,
                source: InstallSource::LinuxPackage
            }
        );
        let managed =
            "/home/ann/.local/share/neurowatch/plugins/nw-motion/0.3.2/nw-motion/bin/nw-motion";
        let receipt = Kept(vec![(OfficialPlugin::Motion, "0.3.2", [3; 32])]);
        assert_eq!(
            decided_for(managed, Some([3; 32]), &places, &receipt, &package),
            TrustDecision::Official {
                plugin: OfficialPlugin::Motion,
                source: InstallSource::RecorderManaged {
                    version: "0.3.2".into()
                }
            }
        );
        let changed = decided_for(managed, Some([4; 32]), &places, &receipt, &package);
        assert_eq!(reason_of(changed), CHANGED);
    }

    /// The Linux package's files as installed: plain, root's, 0755, and the
    /// program the running one.
    struct PackageFiles;

    impl Files for PackageFiles {
        fn facts(&self, path: &std::path::Path) -> Option<FileFacts> {
            let file = path == std::path::Path::new("/opt/nw-motion/bin/nw-motion");
            Some(FileFacts {
                kind: if file {
                    FileKind::File
                } else {
                    FileKind::Directory
                },
                owner: 0,
                mode: if file { 0o100_755 } else { 0o40_755 },
                device: 1,
                inode: if file { 42 } else { 9 },
            })
        }
    }

    fn manifest_at(version: &str, permissions: &[&str]) -> Manifest {
        manifest("nw.motion", version, permissions)
    }

    /// One failing check: its name, the address, what the hello gave, the
    /// program's provenance and the text the reason must contain.
    type FailingCase<'a> = (
        &'a str,
        &'a str,
        Result<&'a Manifest, &'a str>,
        Provenance,
        &'a str,
    );

    #[test]
    fn each_failing_check_alone_leaves_approval_manual_with_its_reason() {
        let ok = good();
        let mut unsigned = good();
        unsigned.identity = None;
        let wrong_id = manifest("nw.detect", "0.3.2", &["video"]);
        let lookalike = manifest("nw.motion.extra", "0.3.2", &["video"]);
        let old = manifest_at("0.2.2", &["video"]);
        let pre = manifest_at("0.2.3-rc.1", &["video"]);
        let unreadable = manifest_at("latest", &["video"]);
        let audio = manifest_at(
            "0.3.2",
            &[
                "video",
                "events",
                "overlays",
                "decoded_frames",
                "web_ui",
                "audio",
            ],
        );
        let audio_alone = manifest_at("0.3.2", &["video", "audio"]);
        let other_plugin = Provenance::Official {
            plugin: OfficialPlugin::Detect,
            source: InstallSource::LinuxPackage,
        };
        let cases: Vec<FailingCase<'_>> = vec![
            (
                "another socket on this computer",
                "unix:/tmp/elsewhere/nw-motion.sock",
                Ok(&ok),
                package(),
                "not the address NeuroWatch Motion listens on by default",
            ),
            ("quic:", "quic:motion.example.test:7690", Ok(&ok), package(), NOT_LOCAL),
            ("tls:", "tls:motion.example.test:7690", Ok(&ok), package(), NOT_LOCAL),
            ("tcp:", "tcp:127.0.0.1:7690", Ok(&ok), package(), NOT_LOCAL),
            ("not an address", "motion", Ok(&ok), package(), NOT_LOCAL),
            (
                "no signed hello",
                DEFAULT,
                Err("The plugin did not prove its session identity"),
                package(),
                "NeuroWatch Motion did not prove its identity: The plugin did not prove its session identity",
            ),
            (
                "a manifest without its identity",
                DEFAULT,
                Ok(&unsigned),
                package(),
                "NeuroWatch Motion did not prove its identity",
            ),
            (
                "another plugin's manifest id",
                DEFAULT,
                Ok(&wrong_id),
                package(),
                "The plugin at this address is not NeuroWatch Motion (it says it is \"nw.detect\")",
            ),
            (
                "a lookalike manifest id",
                DEFAULT,
                Ok(&lookalike),
                package(),
                "is not NeuroWatch Motion",
            ),
            (
                "below the minimum version",
                DEFAULT,
                Ok(&old),
                package(),
                "NeuroWatch Motion 0.2.2 is too old to be approved automatically: update it to 0.2.3 or later",
            ),
            ("a pre-release of the minimum", DEFAULT, Ok(&pre), package(), "too old"),
            ("a version that is not one", DEFAULT, Ok(&unreadable), package(), "too old"),
            (
                "an extra permission",
                DEFAULT,
                Ok(&audio),
                package(),
                "NeuroWatch Motion asks for more than it normally needs (audio)",
            ),
            (
                "only the extra permission is named",
                DEFAULT,
                Ok(&audio_alone),
                package(),
                "(audio)",
            ),
            (
                "the other official plugin's program",
                DEFAULT,
                Ok(&ok),
                other_plugin,
                "The program behind this plugin is not NeuroWatch Motion",
            ),
            ("another user's copy", DEFAULT, Ok(&ok), manual(OTHER_USER), OTHER_USER),
            ("a copy run from elsewhere", DEFAULT, Ok(&ok), manual(NOT_INSTALLED), NOT_INSTALLED),
            ("a deleted program", DEFAULT, Ok(&ok), manual(REPLACED), REPLACED),
            ("a hash unlike its receipt", DEFAULT, Ok(&ok), manual(CHANGED), CHANGED),
            (
                "a package file not owned by root",
                DEFAULT,
                Ok(&ok),
                manual(NOT_SYSTEM_OWNED),
                NOT_SYSTEM_OWNED,
            ),
        ];
        for (name, address, hello, provenance, expected) in cases {
            let reason = reason_of(decided(address, hello, &provenance));
            assert!(reason.contains(expected), "{name}: {reason}");
        }
    }

    #[test]
    fn what_a_plugin_sent_is_shown_short_and_plain() {
        let long = format!("nw.\u{1b}[31m{}", "x".repeat(200));
        let manifest = manifest(&long, "0.3.2", &["video"]);
        let reason = reason_of(decided(DEFAULT, Ok(&manifest), &package()));
        assert!(!reason.contains('\u{1b}'), "{reason}");
        assert!(reason.len() < 200, "{reason}");
    }
}
