//! Signed exports: a manifest of every exported file, signed by this
//! recorder, so anyone can later check that the files are the ones it wrote
//! (`docs/signed-exports.md` says what that does and does not prove).
//!
//! An export `<dir>/<stem>.mp4` gets two more files beside it:
//!
//! - `<stem>.manifest.json`: the manifest (format below). Its bytes, exactly
//!   as stored, are what is signed; a verifier never rebuilds them.
//! - `<stem>.manifest.sig`: the raw 64-byte Ed25519 signature of those bytes.
//!
//! The manifest is canonical JSON (object keys in byte order, no spaces,
//! UTF-8, whole numbers only), so the same export always gives the same
//! bytes. It names the recorder's public key, so an export can be checked on
//! its own; whether that key is the recorder's must be checked separately,
//! by its fingerprint (SHA-256 of the 32-byte key, hex).
//!
//! The key is this recorder's own, made on the first signed export and kept
//! in `<config dir>/export-signing.key` like the recorder's other secrets
//! (`nw_analytics_sdk::secrets`): an owner-only file on Unix, encrypted for
//! the Windows account (DPAPI) on Windows. It signs nothing but manifests.
//!
//! An evidence pack ([`crate::export::pack`]) has one manifest for all its
//! files, `evidence-pack.manifest.json` (and `.sig`) at the pack's root:
//! version 2, kind `evidence-pack`, its files named by their path in the pack
//! (`clips/Front_door_2026-12-26_10-55-00.mp4`). A pack is checked as a
//! folder or as the `.zip` archive it was saved as. Version 1 manifests (one
//! clip) are written and read exactly as before.

use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

use ed25519_dalek::{Signature, Signer, SigningKey, VerifyingKey};
use nw_analytics_sdk::identity::{fingerprint, hex, unhex};
use serde::Serialize;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use super::TimelapseOptions;

/// `format` of every manifest.
pub const FORMAT: &str = "neurowatch-export-manifest";
/// The manifest version of one export (a clip or timelapse).
pub const VERSION: u64 = 1;
/// The manifest version of an evidence pack.
pub const PACK_VERSION: u64 = 2;
/// `kind` of an evidence pack's manifest.
pub const PACK_KIND: &str = "evidence-pack";
/// An evidence pack's manifest and signature, at the pack's root.
pub const PACK_MANIFEST: &str = "evidence-pack.manifest.json";
pub const PACK_SIGNATURE: &str = "evidence-pack.manifest.sig";
/// The key file, in the folder of the recorder's `config.json`.
pub const KEY_FILE: &str = "export-signing.key";
/// What the key is for, bound into its Windows (DPAPI) encryption so no other
/// secret of the same account can stand in for it.
const KEY_PURPOSE: &[u8] = b"NeuroWatch export signing key v1";
/// Larger manifest files are not read.
pub(crate) const MAX_MANIFEST_BYTES: u64 = 1024 * 1024;
const MANIFEST_SUFFIX: &str = ".manifest.json";
const SIGNATURE_SUFFIX: &str = ".manifest.sig";
/// Files an export of `<stem>` can hold besides its manifest: `<stem>` plus
/// one of these. A file so named that the manifest does not list was added.
const EXPORT_SUFFIXES: [&str; 2] = [".mp4", ".analytics.jsonl"];

/// The signing key of the recorder whose settings are at `config_path`.
pub fn key_path(config_path: &Path) -> PathBuf {
    config_path
        .parent()
        .unwrap_or_else(|| Path::new("."))
        .join(KEY_FILE)
}

/// The recorder's signing key, made (once) when there is none yet.
pub fn load_or_create_key(path: &Path) -> io::Result<SigningKey> {
    match load_key(path)? {
        Some(key) => Ok(key),
        None => {
            let mut seed = [0_u8; 32];
            getrandom::getrandom(&mut seed).map_err(io::Error::other)?;
            // Never replaces a key: a second recorder thread that made its
            // own at the same moment reads the one that was stored first.
            match nw_analytics_sdk::secrets::write(path, KEY_PURPOSE, &seed, false) {
                Ok(()) => Ok(SigningKey::from_bytes(&seed)),
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                    load_key(path)?.ok_or_else(|| io::Error::other("the key file vanished"))
                }
                Err(error) => Err(error),
            }
        }
    }
}

/// The recorder's signing key, or `None` when it has never signed. Refuses a
/// key file other users could read (Unix) or that is not this account's
/// (Windows).
pub fn load_key(path: &Path) -> io::Result<Option<SigningKey>> {
    match nw_analytics_sdk::secrets::read(path, KEY_PURPOSE) {
        Ok(bytes) => {
            let seed: [u8; 32] = bytes
                .try_into()
                .map_err(|_| io::Error::other("the signing key file is not a key"))?;
            Ok(Some(SigningKey::from_bytes(&seed)))
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

/// `<stem>` of an export's main file: its name without the extension.
fn stem(clip: &Path) -> String {
    clip.file_stem()
        .map(|stem| stem.to_string_lossy().into_owned())
        .unwrap_or_default()
}

/// `<dir>/<stem>.manifest.json` for the export `<dir>/<stem>.mp4`.
pub fn manifest_path(clip: &Path) -> PathBuf {
    clip.with_file_name(format!("{}{MANIFEST_SUFFIX}", stem(clip)))
}

/// `<dir>/<stem>.manifest.sig` for the export `<dir>/<stem>.mp4`.
pub fn signature_path(clip: &Path) -> PathBuf {
    clip.with_file_name(format!("{}{SIGNATURE_SUFFIX}", stem(clip)))
}

/// Remove the manifest and signature of an earlier export at `clip`'s name:
/// they must never seem to vouch for a new file.
pub fn remove_signature(clip: &Path) {
    for path in [manifest_path(clip), signature_path(clip)] {
        match std::fs::remove_file(&path) {
            Ok(()) => {
                tracing::info!(path = %path.display(), "Removed an earlier export's manifest")
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => {
                tracing::warn!(path = %path.display(), %error, "Could not remove an earlier export's manifest")
            }
        }
    }
}

/// Canonical JSON: object keys sorted by their UTF-8 bytes, no whitespace,
/// strings and numbers as `serde_json` writes them.
pub fn canonical_json(value: &Value) -> Vec<u8> {
    fn write(value: &Value, out: &mut Vec<u8>) {
        match value {
            Value::Object(object) => {
                let mut entries: Vec<(&String, &Value)> = object.iter().collect();
                entries.sort_by(|a, b| a.0.as_bytes().cmp(b.0.as_bytes()));
                out.push(b'{');
                for (index, (key, value)) in entries.into_iter().enumerate() {
                    if index > 0 {
                        out.push(b',');
                    }
                    out.extend(serde_json::to_vec(key).unwrap_or_default());
                    out.push(b':');
                    write(value, out);
                }
                out.push(b'}');
            }
            Value::Array(items) => {
                out.push(b'[');
                for (index, item) in items.iter().enumerate() {
                    if index > 0 {
                        out.push(b',');
                    }
                    write(item, out);
                }
                out.push(b']');
            }
            other => out.extend(serde_json::to_vec(other).unwrap_or_default()),
        }
    }
    let mut out = Vec::new();
    write(value, &mut out);
    out
}

/// `YYYY-MM-DDTHH:MM:SS.mmmZ`.
pub fn utc_text(ms: i64) -> String {
    let at = time::OffsetDateTime::from_unix_timestamp_nanos(i128::from(ms) * 1_000_000)
        .unwrap_or(time::OffsetDateTime::UNIX_EPOCH);
    format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}.{:03}Z",
        at.year(),
        u8::from(at.month()),
        at.day(),
        at.hour(),
        at.minute(),
        at.second(),
        at.millisecond()
    )
}

/// SHA-256 (hex) and size of a file.
pub(crate) fn digest_file(path: &Path) -> io::Result<(String, u64)> {
    digest_reader(std::fs::File::open(path)?)
}

/// SHA-256 (hex) and size of everything `reader` gives.
pub(crate) fn digest_reader(mut reader: impl Read) -> io::Result<(String, u64)> {
    let mut hasher = Sha256::new();
    let mut buffer = vec![0_u8; 1024 * 1024];
    let mut size = 0_u64;
    loop {
        let read = reader.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        hasher.update(buffer.get(..read).unwrap_or_default());
        size += read as u64;
    }
    Ok((hex(&hasher.finalize()), size))
}

/// Reads until `cancel` is set: checking gigabytes stops when asked.
struct Stoppable<'a, R>(R, &'a AtomicBool);

impl<R: Read> Read for Stoppable<'_, R> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        if self.1.load(Ordering::Relaxed) {
            return Err(io::Error::other("cancelled"));
        }
        self.0.read(buffer)
    }
}

/// What an export's manifest says beyond its files.
#[derive(Debug, Clone)]
pub struct ExportFacts {
    pub camera_id: String,
    pub camera_name: String,
    /// The recorder's name (its site name).
    pub recorder_name: String,
    pub timelapse: Option<TimelapseOptions>,
    pub requested_start_ms: i64,
    pub requested_end_ms: i64,
    /// Recording time of the first and last picture in the clip.
    pub first_ms: i64,
    pub last_ms: i64,
    /// When the export was signed, by the recorder's clock.
    pub exported_at_ms: i64,
    /// The visible watermark drawn into the pictures, when there is one
    /// (`crate::export::watermark`).
    pub watermark: Option<WatermarkFacts>,
}

/// What a watermarked export's manifest says about its watermark.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WatermarkFacts {
    /// The user the watermark names (an account name, `local user` or
    /// `web portal`).
    pub user: String,
    /// The corner (`top-right`, ...).
    pub position: String,
    /// Percent.
    pub opacity: u8,
}

/// The manifest of `files` (each in the same folder as the manifest).
pub fn manifest(key: &VerifyingKey, facts: &ExportFacts, files: &[PathBuf]) -> io::Result<Value> {
    let mut listed = Vec::with_capacity(files.len());
    for path in files {
        let name = path
            .file_name()
            .and_then(|name| name.to_str())
            .ok_or_else(|| io::Error::other("an exported file has no usable name"))?;
        let (sha256, size) = digest_file(path)?;
        listed.push(json!({"name": name, "sha256": sha256, "size": size}));
    }
    let public_key = hex(key.as_bytes());
    let mut manifest = json!({
        "format": FORMAT,
        "version": VERSION,
        "app": {"name": "NeuroWatch", "version": env!("CARGO_PKG_VERSION")},
        "recorder": {"name": facts.recorder_name},
        "signer": {
            "algorithm": "ed25519",
            "fingerprint": fingerprint(&public_key).unwrap_or_default(),
            "public_key": public_key,
        },
        "camera": {"id": facts.camera_id, "name": facts.camera_name},
        "kind": if facts.timelapse.is_some() { "timelapse" } else { "clip" },
        "range": {
            "requested_start": utc_text(facts.requested_start_ms),
            "requested_start_ms": facts.requested_start_ms,
            "requested_end": utc_text(facts.requested_end_ms),
            "requested_end_ms": facts.requested_end_ms,
            "first": utc_text(facts.first_ms),
            "first_ms": facts.first_ms,
            "last": utc_text(facts.last_ms),
            "last_ms": facts.last_ms,
        },
        "exported_at": utc_text(facts.exported_at_ms),
        "exported_at_ms": facts.exported_at_ms,
        "files": listed,
    });
    if let (Some(options), Some(object)) = (facts.timelapse, manifest.as_object_mut()) {
        object.insert(
            "timelapse".into(),
            json!({"interval_sec": options.interval_sec, "fps": options.fps}),
        );
    }
    // Only for a watermarked export: every other manifest stays as it was.
    if let (Some(watermark), Some(object)) = (&facts.watermark, manifest.as_object_mut()) {
        object.insert(
            "watermark".into(),
            json!({
                "opacity": watermark.opacity,
                "position": watermark.position,
                "user": watermark.user,
            }),
        );
    }
    Ok(manifest)
}

/// How an export was signed, as the job status reports it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum SignatureStatus {
    Signed {
        manifest_path: String,
        signature_path: String,
        public_key: String,
        /// SHA-256 of the public key, hex.
        fingerprint: String,
    },
    /// The files were saved without a manifest; why.
    Unsigned { reason: String },
}

/// Write `<stem>.manifest.json` and `<stem>.manifest.sig` for the export
/// whose main file is `files[0]`.
pub fn sign_export(
    key: &SigningKey,
    facts: &ExportFacts,
    files: &[PathBuf],
) -> io::Result<SignatureStatus> {
    let clip = files
        .first()
        .ok_or_else(|| io::Error::other("nothing to sign"))?;
    let verifying = key.verifying_key();
    let bytes = canonical_json(&manifest(&verifying, facts, files)?);
    let signature = key.sign(&bytes);
    let (manifest_at, signature_at) = (manifest_path(clip), signature_path(clip));
    write_new(&signature_at, &signature.to_bytes())?;
    if let Err(error) = write_new(&manifest_at, &bytes) {
        let _ = std::fs::remove_file(&signature_at);
        return Err(error);
    }
    let public_key = hex(verifying.as_bytes());
    Ok(SignatureStatus::Signed {
        manifest_path: manifest_at.to_string_lossy().into_owned(),
        signature_path: signature_at.to_string_lossy().into_owned(),
        fingerprint: fingerprint(&public_key).unwrap_or_default(),
        public_key,
    })
}

/// Write `path` whole: through `<path>.part` (which the exports folder's
/// cleanup removes if left behind), then moved into place.
fn write_new(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let mut name = path.file_name().unwrap_or_default().to_os_string();
    name.push(".part");
    let part = path.with_file_name(name);
    let result = std::fs::write(&part, bytes).and_then(|()| std::fs::rename(&part, path));
    if result.is_err() {
        let _ = std::fs::remove_file(&part);
    }
    result
}

/// What an evidence pack's manifest says beyond its files.
#[derive(Debug, Clone)]
pub struct PackFacts {
    /// The recorder's name (its site name).
    pub recorder_name: String,
    pub title: String,
    pub notes: String,
    pub requested_start_ms: i64,
    pub requested_end_ms: i64,
    /// The recorder's time zone (IANA name, else its abbreviation).
    pub time_zone: String,
    /// One entry per camera asked for: `{id, name, clip}` (`clip` null when
    /// it has none in the pack), with `watermark` for a watermarked one.
    pub cameras: Vec<Value>,
    pub exported_at_ms: i64,
}

/// The `files` entry of `name`, a file at `root/name` (`/` between folders).
fn listed_file(root: &Path, name: &str, cancel: &AtomicBool) -> io::Result<Value> {
    let file = std::fs::File::open(pack_path(root, name))?;
    let (sha256, size) = digest_reader(Stoppable(file, cancel))?;
    Ok(json!({"name": name, "sha256": sha256, "size": size}))
}

/// `root/name`, `name` a path in a pack (`/` between folders).
pub(crate) fn pack_path(root: &Path, name: &str) -> PathBuf {
    name.split('/')
        .fold(root.to_path_buf(), |path, part| path.join(part))
}

/// An evidence pack's manifest: `files` (paths in the pack under `root`,
/// sorted) with their checksums, signed by `key` when given. A pack whose
/// key cannot be used still lists its checksums, without a `signer`.
pub fn pack_manifest(
    key: Option<&VerifyingKey>,
    facts: &PackFacts,
    root: &Path,
    files: &[String],
    cancel: &AtomicBool,
) -> io::Result<Value> {
    let mut names: Vec<&String> = files.iter().collect();
    names.sort();
    names.dedup();
    let mut listed = Vec::with_capacity(names.len());
    for name in names {
        if !pack_name_ok(name) {
            return Err(io::Error::other(format!(
                "{name:?} cannot be named in a pack"
            )));
        }
        listed.push(listed_file(root, name, cancel)?);
    }
    let mut manifest = json!({
        "format": FORMAT,
        "version": PACK_VERSION,
        "kind": PACK_KIND,
        "app": {"name": "NeuroWatch", "version": env!("CARGO_PKG_VERSION")},
        "recorder": {"name": facts.recorder_name},
        "incident": {"title": facts.title, "notes": facts.notes},
        "range": {
            "requested_start": utc_text(facts.requested_start_ms),
            "requested_start_ms": facts.requested_start_ms,
            "requested_end": utc_text(facts.requested_end_ms),
            "requested_end_ms": facts.requested_end_ms,
            "time_zone": facts.time_zone,
        },
        "cameras": facts.cameras,
        "exported_at": utc_text(facts.exported_at_ms),
        "exported_at_ms": facts.exported_at_ms,
        "files": listed,
    });
    if let (Some(key), Some(object)) = (key, manifest.as_object_mut()) {
        let public_key = hex(key.as_bytes());
        object.insert(
            "signer".into(),
            json!({
                "algorithm": "ed25519",
                "fingerprint": fingerprint(&public_key).unwrap_or_default(),
                "public_key": public_key,
            }),
        );
    }
    Ok(manifest)
}

/// Write `evidence-pack.manifest.json` for the pack at `root` and, with a
/// `key`, `evidence-pack.manifest.sig`. `None` key: the manifest alone
/// (checksums, nothing vouching for them); the result is then `None`. Fails
/// soon after `cancel` is set.
pub fn sign_pack(
    key: Option<&SigningKey>,
    facts: &PackFacts,
    root: &Path,
    files: &[String],
    cancel: &AtomicBool,
) -> io::Result<Option<SignatureStatus>> {
    let verifying = key.map(SigningKey::verifying_key);
    let bytes = canonical_json(&pack_manifest(
        verifying.as_ref(),
        facts,
        root,
        files,
        cancel,
    )?);
    let (manifest_at, signature_at) = (root.join(PACK_MANIFEST), root.join(PACK_SIGNATURE));
    let (Some(key), Some(verifying)) = (key, verifying) else {
        write_new(&manifest_at, &bytes)?;
        return Ok(None);
    };
    write_new(&signature_at, &key.sign(&bytes).to_bytes())?;
    if let Err(error) = write_new(&manifest_at, &bytes) {
        let _ = std::fs::remove_file(&signature_at);
        return Err(error);
    }
    let public_key = hex(verifying.as_bytes());
    Ok(Some(SignatureStatus::Signed {
        manifest_path: manifest_at.to_string_lossy().into_owned(),
        signature_path: signature_at.to_string_lossy().into_owned(),
        fingerprint: fingerprint(&public_key).unwrap_or_default(),
        public_key,
    }))
}

// ---------------------------------------------------------------------------
// Verifying
// ---------------------------------------------------------------------------

/// What checking an export found.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Verdict {
    /// Signed by this recorder; every file as signed.
    Valid,
    /// Signed and intact, but with a key that is not this recorder's.
    OtherRecorder,
    /// The signature holds, but a file changed, is missing or was added.
    Modified,
    /// No manifest, or no signature: nothing vouches for the files.
    Unsigned,
    /// The signature does not match the manifest (or is not a signature).
    BadSignature,
    /// The manifest cannot be read as one.
    Invalid,
}

/// One exported file's state.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct FileCheck {
    pub name: String,
    /// `ok`, `changed`, `missing` or `added`.
    pub state: &'static str,
}

/// The result of [`verify`] (`export.verify`, `nw-backend --verify-export`).
#[derive(Debug, Clone, Serialize)]
pub struct Verification {
    pub status: Verdict,
    /// One sentence on what was found.
    pub detail: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub manifest_path: Option<String>,
    /// The signer's public key and its fingerprint, once the signature holds.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub public_key: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fingerprint: Option<String>,
    /// This recorder's key fingerprint, when it has a key.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub recorder_fingerprint: Option<String>,
    pub files: Vec<FileCheck>,
    /// The manifest, once the signature holds.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub manifest: Option<Value>,
    /// `evidence_pack` for an evidence pack; absent for one export.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub kind: Option<&'static str>,
    /// An evidence pack checked as a `folder` or a `zip` archive.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub container: Option<&'static str>,
}

impl Verification {
    pub(crate) fn new(status: Verdict, detail: impl Into<String>) -> Self {
        Self {
            status,
            detail: detail.into(),
            manifest_path: None,
            public_key: None,
            fingerprint: None,
            recorder_fingerprint: None,
            files: Vec::new(),
            manifest: None,
            kind: None,
            container: None,
        }
    }

    /// Signed, and every file as signed (by whichever key).
    pub fn intact(&self) -> bool {
        matches!(self.status, Verdict::Valid | Verdict::OtherRecorder)
    }
}

/// The manifest that covers `path`: `path` itself when it is a manifest (or
/// its signature), else `<stem>.manifest.json` for the longest `<stem>` the
/// name starts with (up to a dot) that has one (`a.b.mp4` -> `a.b.manifest.json`,
/// `a.analytics.jsonl` -> `a.manifest.json`). Failing that, an evidence pack's
/// manifest: in the folder `path` is (a pack folder), or beside it, or in the
/// folder above (`clips/`). An export's own manifest always comes first.
pub fn find_manifest(path: &Path) -> Option<PathBuf> {
    if path.is_dir() {
        return Some(path.join(PACK_MANIFEST)).filter(|found| found.is_file());
    }
    let name = path.file_name()?.to_str()?;
    if let Some(stem) = name
        .strip_suffix(MANIFEST_SUFFIX)
        .or_else(|| name.strip_suffix(SIGNATURE_SUFFIX))
    {
        return Some(path.with_file_name(format!("{stem}{MANIFEST_SUFFIX}")));
    }
    name.char_indices()
        .rev()
        .filter(|(_, c)| *c == '.')
        .filter_map(|(at, _)| name.get(..at))
        .map(|stem| path.with_file_name(format!("{stem}{MANIFEST_SUFFIX}")))
        .find(|candidate| candidate.is_file())
        .or_else(|| {
            let folder = path.parent()?;
            [Some(folder), folder.parent()]
                .into_iter()
                .flatten()
                .map(|folder| folder.join(PACK_MANIFEST))
                .find(|candidate| candidate.is_file())
        })
}

/// Whether `path` names a `.zip` archive (an evidence pack saved as one).
fn is_zip(path: &Path) -> bool {
    path.extension()
        .is_some_and(|extension| extension.eq_ignore_ascii_case("zip"))
        && path.is_file()
}

/// A path an evidence pack's manifest may name: relative, `/` between at
/// most two parts, each a plain name on every system (no `\`, `:` or NUL
/// anywhere, so a pack checks the same on Windows), never the manifest or
/// its signature.
pub fn pack_name_ok(name: &str) -> bool {
    let parts: Vec<&str> = name.split('/').collect();
    !name.contains(['\\', ':', '\0'])
        && (1..=2).contains(&parts.len())
        && parts
            .iter()
            .all(|part| !part.is_empty() && *part != "." && *part != "..")
        && name != PACK_MANIFEST
        && name != PACK_SIGNATURE
}

/// A file name a manifest may list: a plain name in the manifest's folder.
/// `\` and `:` are ordinary in Linux file names (a clip may be saved as
/// `10:55.mp4`) but lead out of the folder on Windows.
pub(crate) fn plain_name(name: &str) -> bool {
    let not_plain: &[char] = if cfg!(windows) {
        &['/', '\\', ':', '\0']
    } else {
        &['/', '\0']
    };
    !name.is_empty() && name != "." && name != ".." && !name.contains(not_plain)
}

/// Whether two names in one folder are the same file's (Windows ignores case).
pub(crate) fn same_name(a: &str, b: &str) -> bool {
    if cfg!(windows) {
        a.eq_ignore_ascii_case(b)
    } else {
        a == b
    }
}

/// Check the export `path` belongs to (its MP4, drawings file, manifest or
/// signature). `recorder` is this recorder's key, when it has one.
pub fn verify(path: &Path, recorder: Option<&VerifyingKey>) -> Verification {
    let mut result = check(path, recorder);
    result.recorder_fingerprint = recorder.and_then(|key| fingerprint(&hex(key.as_bytes())));
    result
}

/// After [`verify`]: whether the signer is the key with this fingerprint
/// (hex, spaces and case ignored) instead of this recorder's.
pub fn expect_fingerprint(result: &mut Verification, expected: &str) {
    let expected: String = expected
        .split_whitespace()
        .collect::<String>()
        .to_ascii_lowercase();
    if !result.intact() {
        return;
    }
    if result.fingerprint.as_deref() == Some(expected.as_str()) {
        result.status = Verdict::Valid;
        result.detail = "Signed by the expected key; every file is as it was exported.".into();
    } else {
        result.status = Verdict::OtherRecorder;
        result.detail =
            "Every file is as it was signed, but by another key than the one expected.".into();
    }
}

fn check(path: &Path, recorder: Option<&VerifyingKey>) -> Verification {
    if is_zip(path) {
        let mut result = super::pack::verify::check_zip(path, recorder);
        result.manifest_path = Some(path.to_string_lossy().into_owned());
        return result;
    }
    let Some(manifest_at) = find_manifest(path).filter(|found| found.is_file()) else {
        return Verification::new(
            Verdict::Unsigned,
            "No manifest was found beside this file: it was exported without a signature, \
             by an older version, or the manifest was removed.",
        );
    };
    let shown = manifest_at.to_string_lossy().into_owned();
    let mut result = check_manifest(&manifest_at, recorder);
    if result.kind.is_some() {
        let folder = manifest_at.parent().unwrap_or_else(|| Path::new("."));
        if result.intact() && !super::pack::verify::vouches(&result, folder, path) {
            result = Verification::new(
                Verdict::Unsigned,
                "The evidence pack's manifest beside this file does not list it.",
            );
        }
        result.manifest_path = Some(shown);
        return result;
    }
    // `clip.mp4.mp4` next to an intact `clip.mp4` finds `clip.manifest.json`,
    // which vouches for `clip.mp4` only.
    let chosen = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or_default();
    let manifest_name = manifest_at
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or_default();
    let signature_name = manifest_name
        .strip_suffix(MANIFEST_SUFFIX)
        .map(|stem| format!("{stem}{SIGNATURE_SUFFIX}"))
        .unwrap_or_default();
    let vouched = [manifest_name, signature_name.as_str()]
        .into_iter()
        .chain(result.files.iter().map(|file| file.name.as_str()))
        .any(|name| same_name(name, chosen));
    if result.intact() && !vouched {
        result = Verification::new(
            Verdict::Unsigned,
            format!(
                "The manifest beside this file does not list it: it vouches only for {}.",
                result
                    .files
                    .iter()
                    .map(|file| file.name.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
        );
    }
    result.manifest_path = Some(shown);
    result
}

/// The value at a JSON pointer (`/signer/public_key`), or null.
pub(crate) fn field<'a>(value: &'a Value, pointer: &str) -> &'a Value {
    static NULL: Value = Value::Null;
    value.pointer(pointer).unwrap_or(&NULL)
}

pub(crate) fn read_limited(path: &Path, limit: u64) -> io::Result<Vec<u8>> {
    read_limited_from(std::fs::File::open(path)?, limit)
}

/// What `reader` gives, refused when it is more than `limit` bytes.
pub(crate) fn read_limited_from(reader: impl Read, limit: u64) -> io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    reader.take(limit + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > limit {
        return Err(io::Error::other("the file is too large"));
    }
    Ok(bytes)
}

/// A manifest whose signature holds, in the one canonical form.
pub(crate) struct Signed {
    pub manifest: Value,
    pub key: VerifyingKey,
    pub public_key: String,
    pub fingerprint: String,
}

impl Signed {
    /// An evidence pack's manifest (version 2, kind `evidence-pack`).
    pub fn is_pack(&self) -> bool {
        field(&self.manifest, "/version") == PACK_VERSION
            && field(&self.manifest, "/kind") == PACK_KIND
    }

    /// A verification of this manifest whose files are still to be added.
    pub fn verification(&self) -> Verification {
        let mut result = Verification::new(Verdict::Valid, "");
        result.public_key = Some(self.public_key.clone());
        result.fingerprint = Some(self.fingerprint.clone());
        result
    }
}

/// Check a manifest's `bytes` against its `signature` (as read: `NotFound`
/// when there is none): the format, the key it names, the signature and the
/// canonical form. `Err` is the verification to report (boxed: it is large).
pub(crate) fn open_signed(
    bytes: &[u8],
    signature: io::Result<Vec<u8>>,
) -> Result<Signed, Box<Verification>> {
    let invalid = |why: String| Box::new(Verification::new(Verdict::Invalid, why));
    let signature = match signature {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return Err(Box::new(Verification::new(
                Verdict::Unsigned,
                "The manifest has no signature file beside it, so nothing vouches for it.",
            )))
        }
        Err(_) => {
            return Err(Box::new(Verification::new(
                Verdict::BadSignature,
                "The signature file is not a signature.",
            )))
        }
    };
    let manifest: Value = match serde_json::from_slice(bytes) {
        Ok(value) => value,
        Err(error) => return Err(invalid(format!("The manifest is not JSON: {error}"))),
    };
    if field(&manifest, "/format") != FORMAT {
        return Err(invalid("This is not a NeuroWatch export manifest.".into()));
    }
    let version = field(&manifest, "/version");
    if version != VERSION && version != PACK_VERSION {
        return Err(invalid(format!(
            "The manifest is version {version}; this NeuroWatch reads versions {VERSION} and \
             {PACK_VERSION}."
        )));
    }
    if field(&manifest, "/signer/algorithm") != "ed25519" {
        return Err(invalid(
            "The manifest names a signing method this NeuroWatch does not know.".into(),
        ));
    }
    let public_key = field(&manifest, "/signer/public_key")
        .as_str()
        .unwrap_or_default()
        .to_owned();
    let Some(key) =
        unhex::<32>(&public_key).and_then(|bytes| VerifyingKey::from_bytes(&bytes).ok())
    else {
        return Err(invalid(
            "The manifest's public key is not an Ed25519 key.".into(),
        ));
    };
    let Some(signer_fingerprint) = fingerprint(&public_key) else {
        return Err(invalid(
            "The manifest's public key is not an Ed25519 key.".into(),
        ));
    };
    if field(&manifest, "/signer/fingerprint") != signer_fingerprint.as_str() {
        return Err(invalid(
            "The manifest's key fingerprint does not match its key.".into(),
        ));
    }
    let Ok(signature) = <[u8; 64]>::try_from(signature.as_slice()) else {
        return Err(Box::new(Verification::new(
            Verdict::BadSignature,
            "The signature file is not a signature.",
        )));
    };
    if key
        .verify_strict(bytes, &Signature::from_bytes(&signature))
        .is_err()
    {
        return Err(Box::new(Verification::new(
            Verdict::BadSignature,
            "The signature does not match the manifest: the manifest was edited, or signed by \
             another key than the one it names.",
        )));
    }

    // The signature holds: the manifest is as the signer wrote it. Only the
    // one form the recorder writes is read, so every JSON reader (this one,
    // the script's, `jq`) sees the same fields: no repeated keys, no spaces.
    if canonical_json(&manifest) != bytes {
        return Err(invalid(
            "The manifest is not in the canonical form the recorder writes.".into(),
        ));
    }
    Ok(Signed {
        manifest,
        key,
        public_key,
        fingerprint: signer_fingerprint,
    })
}

fn check_manifest(manifest_at: &Path, recorder: Option<&VerifyingKey>) -> Verification {
    let invalid = |why: String| Verification::new(Verdict::Invalid, why);
    let bytes = match read_limited(manifest_at, MAX_MANIFEST_BYTES) {
        Ok(bytes) => bytes,
        Err(error) => return invalid(format!("The manifest could not be read: {error}")),
    };
    let manifest_name = manifest_at
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or_default();
    let signature_at = manifest_at.with_file_name(
        manifest_name
            .strip_suffix(MANIFEST_SUFFIX)
            .map(|stem| format!("{stem}{SIGNATURE_SUFFIX}"))
            .unwrap_or_default(),
    );
    let signed = match open_signed(&bytes, read_limited(&signature_at, 64)) {
        Ok(signed) => signed,
        Err(result) => return *result,
    };
    if signed.is_pack() {
        if manifest_name != PACK_MANIFEST {
            return invalid(format!(
                "An evidence pack's manifest must be named {PACK_MANIFEST}."
            ));
        }
        let folder = manifest_at.parent().unwrap_or_else(|| Path::new("."));
        return super::pack::verify::check_folder(folder, signed, recorder);
    }
    if field(&signed.manifest, "/version") != VERSION {
        return invalid(format!(
            "The manifest is version {}; this NeuroWatch reads version {VERSION} for one \
             export and version {PACK_VERSION} for an evidence pack.",
            field(&signed.manifest, "/version")
        ));
    }
    let mut result = signed.verification();
    let manifest = &signed.manifest;
    let Some(listed) = field(manifest, "/files")
        .as_array()
        .filter(|files| !files.is_empty())
    else {
        return invalid("The manifest lists no files.".into());
    };
    let folder = manifest_at.parent().unwrap_or_else(|| Path::new("."));
    let mut names = std::collections::HashSet::new();
    for entry in listed {
        let (Some(name), Some(sha256), Some(size)) = (
            entry["name"].as_str(),
            entry["sha256"].as_str(),
            entry["size"].as_u64(),
        ) else {
            return invalid("A file in the manifest has no name, hash or size.".into());
        };
        if !plain_name(name) || !names.insert(name.to_owned()) {
            return invalid(format!("The manifest names the file {name:?} unsafely."));
        }
        let state = match digest_file(&folder.join(name)) {
            Ok((digest, length)) if length == size && digest.eq_ignore_ascii_case(sha256) => "ok",
            Ok(_) => "changed",
            Err(error) if error.kind() == io::ErrorKind::NotFound => "missing",
            Err(_) => "changed",
        };
        result.files.push(FileCheck {
            name: name.to_owned(),
            state,
        });
    }
    // A file named as this export would name one, but not in its manifest.
    let stem = manifest_at
        .file_name()
        .and_then(|name| name.to_str())
        .and_then(|name| name.strip_suffix(MANIFEST_SUFFIX))
        .unwrap_or_default()
        .to_owned();
    if let Ok(entries) = std::fs::read_dir(folder) {
        let mut added: Vec<String> = entries
            .flatten()
            .filter_map(|entry| entry.file_name().to_str().map(str::to_owned))
            .filter(|name| !names.contains(name))
            .filter(|name| {
                name.strip_prefix(stem.as_str()).is_some_and(|rest| {
                    EXPORT_SUFFIXES
                        .iter()
                        .any(|suffix| rest.eq_ignore_ascii_case(suffix))
                })
            })
            .collect();
        added.sort();
        result.files.extend(added.into_iter().map(|name| FileCheck {
            name,
            state: "added",
        }));
    }
    conclude(result, signed, recorder)
}

/// The verdict on `result`, whose files were all checked against `signed`:
/// modified when one is not as signed, else valid when `recorder` signed
/// it, else intact by another key.
pub(crate) fn conclude(
    mut result: Verification,
    signed: Signed,
    recorder: Option<&VerifyingKey>,
) -> Verification {
    let key = signed.key;
    let problems: Vec<String> = result
        .files
        .iter()
        .filter(|file| file.state != "ok")
        .map(|file| format!("{} {}", file.name, file.state))
        .collect();
    result.manifest = Some(signed.manifest);
    if !problems.is_empty() {
        result.status = Verdict::Modified;
        result.detail = format!(
            "The signature holds, but the files are not as signed: {}.",
            problems.join(", ")
        );
    } else if recorder.is_some_and(|own| own == &key) {
        result.detail = "Signed by this recorder; every file is as it was exported.".into();
    } else {
        // Anyone can sign with a key of their own: only the fingerprint
        // says whose key it is.
        result.status = Verdict::OtherRecorder;
        result.detail = if recorder.is_some() {
            "Every file is as it was signed, but by another key than this recorder's: compare \
             the fingerprint with the recorder that should have signed it."
        } else {
            "Every file is as it was signed, but this computer has no recorder key to compare \
             the signer with: compare the fingerprint with the recorder that should have \
             signed it."
        }
        .into();
    }
    result
}

// ---------------------------------------------------------------------------
// Command line: `nw-backend --verify-export <path> [--json]`
// ---------------------------------------------------------------------------

const VERIFY_FLAG: &str = "--verify-export";
const EXPECT_FLAG: &str = "--expect-fingerprint";

/// `Some(exit code)` when the command line asks to verify an export (done
/// here, without starting the recorder); `None` otherwise.
pub fn command_line(config_path: impl FnOnce() -> PathBuf) -> Option<i32> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if !args.iter().any(|arg| arg == VERIFY_FLAG) {
        return None;
    }
    let json_output = args.iter().any(|arg| arg == "--json");
    let value_of = |flag: &str| {
        args.iter()
            .skip_while(|arg| *arg != flag)
            .nth(1)
            .filter(|arg| !arg.starts_with("--"))
    };
    let expected = value_of(EXPECT_FLAG);
    let expected_given = args.iter().any(|arg| arg == EXPECT_FLAG);
    let Some(path) = value_of(VERIFY_FLAG).filter(|_| expected.is_some() || !expected_given) else {
        eprintln!(
            "usage: nw-backend {VERIFY_FLAG} <exported file, manifest, evidence pack folder or .zip> \
             [{EXPECT_FLAG} <fingerprint>] [--json]"
        );
        return Some(2);
    };
    // Read only: checking never makes a key.
    let recorder = load_key(&key_path(&config_path()))
        .ok()
        .flatten()
        .map(|key| key.verifying_key());
    let mut result = verify(Path::new(path), recorder.as_ref());
    if let Some(expected) = expected {
        expect_fingerprint(&mut result, expected);
    }
    if json_output {
        println!(
            "{}",
            serde_json::to_string_pretty(&result).unwrap_or_default()
        );
    } else {
        print!("{}", describe(&result));
    }
    // A signature by some other key proves nothing about this recorder.
    Some(if result.status == Verdict::Valid {
        0
    } else {
        1
    })
}

/// `ab12 cd34 …`: a fingerprint in groups of four, as the app shows it.
pub fn grouped(fingerprint: &str) -> String {
    fingerprint
        .as_bytes()
        .chunks(4)
        .map(|chunk| String::from_utf8_lossy(chunk).into_owned())
        .collect::<Vec<_>>()
        .join(" ")
}

/// A verification as plain text, for people.
pub fn describe(result: &Verification) -> String {
    let headline = match result.status {
        Verdict::Valid => "VALID",
        Verdict::OtherRecorder => "INTACT, SIGNER NOT CONFIRMED",
        Verdict::Modified => "MODIFIED",
        Verdict::Unsigned => "UNSIGNED",
        Verdict::BadSignature => "BAD SIGNATURE",
        Verdict::Invalid => "INVALID MANIFEST",
    };
    let mut text = format!("{headline}: {}\n", result.detail);
    if let Some(path) = &result.manifest_path {
        let label = if result.container == Some("zip") {
            "Archive"
        } else {
            "Manifest"
        };
        text.push_str(&format!("{label}: {path}\n"));
    }
    if let Some(fingerprint) = &result.fingerprint {
        text.push_str(&format!(
            "Signer key fingerprint: {}\n",
            grouped(fingerprint)
        ));
    }
    if let Some(fingerprint) = &result.recorder_fingerprint {
        text.push_str(&format!(
            "This recorder's fingerprint: {}\n",
            grouped(fingerprint)
        ));
    }
    if let Some(manifest) = result.manifest.as_ref().filter(|_| result.kind.is_some()) {
        text.push_str(&describe_pack(manifest));
    } else if let Some(manifest) = &result.manifest {
        let text_of = |value: &Value| value.as_str().unwrap_or("?").to_owned();
        text.push_str(&format!(
            "Camera: {} ({})\nRecorded: {} to {} (UTC)\nExported: {} (recorder clock) by {} {}\n",
            text_of(field(manifest, "/camera/name")),
            text_of(field(manifest, "/camera/id")),
            text_of(field(manifest, "/range/first")),
            text_of(field(manifest, "/range/last")),
            text_of(field(manifest, "/exported_at")),
            text_of(field(manifest, "/app/name")),
            text_of(field(manifest, "/app/version")),
        ));
        if let Some(user) = field(manifest, "/watermark/user").as_str() {
            text.push_str(&format!(
                "Watermark: drawn into the pictures, naming {user}\n"
            ));
        }
    }
    for file in &result.files {
        // An evidence pack's unlisted file is an extra one.
        let state = if file.state == "added" && result.kind.is_some() {
            "extra"
        } else {
            file.state
        };
        text.push_str(&format!("  {state:<8} {}\n", file.name));
    }
    text
}

/// What an evidence pack's manifest says, for people.
fn describe_pack(manifest: &Value) -> String {
    let text_of = |pointer: &str| field(manifest, pointer).as_str().unwrap_or("?").to_owned();
    let title = field(manifest, "/incident/title")
        .as_str()
        .filter(|title| !title.trim().is_empty())
        .unwrap_or("(no title)");
    let mut text = format!(
        "Evidence pack: {title}\nRange: {} to {} (UTC; recorder time zone {})\n",
        text_of("/range/requested_start"),
        text_of("/range/requested_end"),
        text_of("/range/time_zone"),
    );
    let cameras: Vec<String> = field(manifest, "/cameras")
        .as_array()
        .into_iter()
        .flatten()
        .map(|camera| {
            let name = camera["name"].as_str().unwrap_or("?");
            let id = camera["id"].as_str().unwrap_or("?");
            match camera["clip"].as_str() {
                Some(_) => format!("{name} ({id})"),
                None => format!("{name} ({id}, no clip)"),
            }
        })
        .collect();
    text.push_str(&format!("Cameras: {}\n", cameras.join(", ")));
    text.push_str(&format!(
        "Exported: {} (recorder clock) by {} {}\n",
        text_of("/exported_at"),
        text_of("/app/name"),
        text_of("/app/version"),
    ));
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "nw-signing-{name}-{}",
            uuid::Uuid::new_v4().simple()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn facts() -> ExportFacts {
        ExportFacts {
            camera_id: "cam-1".into(),
            camera_name: "Front Door".into(),
            recorder_name: "Shop".into(),
            timelapse: None,
            requested_start_ms: 1_700_000_000_000,
            requested_end_ms: 1_700_000_060_000,
            first_ms: 1_699_999_999_500,
            last_ms: 1_700_000_059_960,
            exported_at_ms: 1_700_000_100_123,
            watermark: None,
        }
    }

    /// An export of `clip.mp4` and `clip.analytics.jsonl`, signed by `key`.
    fn signed_export(key: &SigningKey) -> (PathBuf, PathBuf) {
        let dir = temp_dir("export");
        let clip = dir.join("clip.mp4");
        std::fs::write(&clip, b"\0\0\0\x18ftypisom some video bytes").unwrap();
        let drawings = dir.join("clip.analytics.jsonl");
        std::fs::write(&drawings, b"{\"box\":1}\n").unwrap();
        let status = sign_export(key, &facts(), &[clip.clone(), drawings]).unwrap();
        assert!(matches!(status, SignatureStatus::Signed { .. }));
        (dir, clip)
    }

    fn key(seed: u8) -> SigningKey {
        SigningKey::from_bytes(&[seed; 32])
    }

    #[test]
    fn canonical_json_sorts_keys_and_drops_whitespace() {
        let value = json!({"b": 1, "a": {"z": [1, "x"], "B": null}, "é": "ü\n\"", "A": true});
        assert_eq!(
            String::from_utf8(canonical_json(&value)).unwrap(),
            r#"{"A":true,"a":{"B":null,"z":[1,"x"]},"b":1,"é":"ü\n\""}"#
        );
        // Whatever order the keys came in.
        let reordered: Value =
            serde_json::from_str(r#"{"A":true,"é":"ü\n\"","b":1,"a":{"z":[1,"x"],"B":null}}"#)
                .unwrap();
        assert_eq!(canonical_json(&reordered), canonical_json(&value));
    }

    #[test]
    fn the_manifest_is_canonical_and_names_everything_asked_for() {
        let key = key(1);
        let (dir, clip) = signed_export(&key);
        let bytes = std::fs::read(manifest_path(&clip)).unwrap();
        let manifest: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(canonical_json(&manifest), bytes, "stored canonical");
        assert_eq!(manifest["format"], FORMAT);
        assert_eq!(manifest["version"], 1);
        assert_eq!(
            manifest["camera"],
            json!({"id": "cam-1", "name": "Front Door"})
        );
        assert_eq!(manifest["recorder"]["name"], "Shop");
        assert_eq!(manifest["app"]["version"], env!("CARGO_PKG_VERSION"));
        assert_eq!(manifest["kind"], "clip");
        assert_eq!(manifest["range"]["first"], "2023-11-14T22:13:19.500Z");
        assert_eq!(
            manifest["range"]["requested_start_ms"],
            1_700_000_000_000_i64
        );
        assert_eq!(manifest["exported_at"], "2023-11-14T22:15:00.123Z");
        let public_key = hex(key.verifying_key().as_bytes());
        assert_eq!(manifest["signer"]["public_key"], public_key);
        assert_eq!(
            manifest["signer"]["fingerprint"],
            hex(&Sha256::digest(key.verifying_key().as_bytes()))
        );
        let files = manifest["files"].as_array().unwrap();
        assert_eq!(files.len(), 2);
        assert_eq!(files[0]["name"], "clip.mp4");
        assert_eq!(
            files[0]["sha256"],
            hex(&Sha256::digest(std::fs::read(&clip).unwrap()))
        );
        assert_eq!(files[1]["name"], "clip.analytics.jsonl");
        assert_eq!(files[1]["size"], 10);
        // The signature is over the file's bytes, nothing else.
        let signature = std::fs::read(signature_path(&clip)).unwrap();
        assert_eq!(signature.len(), 64);
        key.verifying_key()
            .verify_strict(
                &bytes,
                &Signature::from_bytes(&signature.try_into().unwrap()),
            )
            .unwrap();
        assert!(!dir.join("clip.manifest.json.part").exists());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_timelapse_says_so() {
        let dir = temp_dir("timelapse");
        let clip = dir.join("t.mp4");
        std::fs::write(&clip, b"x").unwrap();
        let mut facts = facts();
        facts.timelapse = Some(TimelapseOptions {
            interval_sec: 10,
            fps: 25,
        });
        let manifest = manifest(&key(1).verifying_key(), &facts, &[clip]).unwrap();
        assert_eq!(manifest["kind"], "timelapse");
        assert_eq!(
            manifest["timelapse"],
            json!({"interval_sec": 10, "fps": 25})
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn an_untouched_export_verifies_from_any_of_its_files() {
        let key = key(2);
        let (dir, clip) = signed_export(&key);
        for path in [
            clip.clone(),
            dir.join("clip.analytics.jsonl"),
            manifest_path(&clip),
            signature_path(&clip),
        ] {
            let result = verify(&path, Some(&key.verifying_key()));
            assert_eq!(result.status, Verdict::Valid, "{path:?}: {}", result.detail);
            assert!(result.intact());
            assert_eq!(
                result.files.iter().map(|f| f.state).collect::<Vec<_>>(),
                ["ok", "ok"]
            );
            assert_eq!(result.fingerprint, result.recorder_fingerprint);
            assert_eq!(result.manifest.as_ref().unwrap()["camera"]["id"], "cam-1");
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn one_changed_byte_is_found_and_named() {
        let key = key(3);
        let (dir, clip) = signed_export(&key);
        let mut bytes = std::fs::read(&clip).unwrap();
        bytes[10] ^= 0x01;
        std::fs::write(&clip, bytes).unwrap();
        let result = verify(&clip, Some(&key.verifying_key()));
        assert_eq!(result.status, Verdict::Modified);
        assert!(!result.intact());
        assert_eq!(
            result.files,
            [
                FileCheck {
                    name: "clip.mp4".into(),
                    state: "changed"
                },
                FileCheck {
                    name: "clip.analytics.jsonl".into(),
                    state: "ok"
                }
            ]
        );
        assert!(
            result.detail.contains("clip.mp4 changed"),
            "{}",
            result.detail
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_removed_or_an_added_file_is_found() {
        let key = key(4);
        let (dir, clip) = signed_export(&key);
        std::fs::remove_file(dir.join("clip.analytics.jsonl")).unwrap();
        let result = verify(&clip, Some(&key.verifying_key()));
        assert_eq!(result.status, Verdict::Modified);
        assert!(result.detail.contains("clip.analytics.jsonl missing"));
        std::fs::remove_dir_all(dir).unwrap();

        // A drawings file put beside a clip exported without one.
        let dir = temp_dir("added");
        let clip = dir.join("clip.mp4");
        std::fs::write(&clip, b"video").unwrap();
        sign_export(&key, &facts(), std::slice::from_ref(&clip)).unwrap();
        // Other files in the folder are not the export's business.
        std::fs::write(dir.join("clip notes.txt"), b"mine").unwrap();
        std::fs::write(dir.join("clip.txt"), b"mine").unwrap();
        std::fs::write(dir.join("clip2.mp4"), b"another clip").unwrap();
        assert_eq!(
            verify(&clip, Some(&key.verifying_key())).status,
            Verdict::Valid
        );
        std::fs::write(dir.join("clip.analytics.jsonl"), b"{\"forged\":1}\n").unwrap();
        let result = verify(&clip, Some(&key.verifying_key()));
        assert_eq!(result.status, Verdict::Modified);
        assert_eq!(
            result.files.last(),
            Some(&FileCheck {
                name: "clip.analytics.jsonl".into(),
                state: "added"
            })
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn an_edited_manifest_breaks_the_signature() {
        let key = key(5);
        let (dir, clip) = signed_export(&key);
        let path = manifest_path(&clip);
        let edited = String::from_utf8(std::fs::read(&path).unwrap())
            .unwrap()
            .replace("Front Door", "Back Door");
        std::fs::write(&path, edited).unwrap();
        let result = verify(&clip, Some(&key.verifying_key()));
        assert_eq!(result.status, Verdict::BadSignature, "{}", result.detail);
        assert!(result.manifest.is_none() && result.fingerprint.is_none());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn another_key_is_reported_and_a_swapped_key_fails() {
        let key = key(6);
        let (dir, clip) = signed_export(&key);
        // Intact, but this recorder's key is another one (or it has none).
        let other = SigningKey::from_bytes(&[7; 32]).verifying_key();
        let result = verify(&clip, Some(&other));
        assert_eq!(result.status, Verdict::OtherRecorder);
        assert!(result.intact());
        assert_ne!(result.fingerprint, result.recorder_fingerprint);
        assert_eq!(verify(&clip, None).status, Verdict::OtherRecorder);

        // Someone puts their own key in the manifest but keeps the signature.
        let path = manifest_path(&clip);
        let mut manifest: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        let forged = hex(other.as_bytes());
        manifest["signer"]["fingerprint"] = json!(fingerprint(&forged).unwrap());
        manifest["signer"]["public_key"] = json!(forged);
        std::fs::write(&path, canonical_json(&manifest)).unwrap();
        assert_eq!(verify(&clip, Some(&other)).status, Verdict::BadSignature);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn missing_manifests_and_signatures_and_odd_manifests() {
        let dir = temp_dir("odd");
        let clip = dir.join("clip.mp4");
        std::fs::write(&clip, b"video").unwrap();
        assert_eq!(verify(&clip, None).status, Verdict::Unsigned);

        let key = key(8);
        sign_export(&key, &facts(), std::slice::from_ref(&clip)).unwrap();
        std::fs::remove_file(signature_path(&clip)).unwrap();
        assert_eq!(verify(&clip, None).status, Verdict::Unsigned);
        std::fs::write(signature_path(&clip), [0_u8; 63]).unwrap();
        assert_eq!(verify(&clip, None).status, Verdict::BadSignature);

        // Signed, but not a manifest this version understands.
        let sign_raw = |value: Value| {
            let bytes = canonical_json(&value);
            std::fs::write(manifest_path(&clip), &bytes).unwrap();
            std::fs::write(signature_path(&clip), key.sign(&bytes).to_bytes()).unwrap();
            verify(&clip, None)
        };
        let public_key = hex(key.verifying_key().as_bytes());
        let signer = json!({"algorithm": "ed25519", "public_key": public_key,
            "fingerprint": fingerprint(&public_key).unwrap()});
        let cases = [
            json!({"format": "other", "version": 1}),
            json!({"format": FORMAT, "version": 2, "signer": signer}),
            json!({"format": FORMAT, "version": 1, "signer": signer, "files": []}),
            json!({"format": FORMAT, "version": 1, "signer": signer,
                "files": [{"name": "../clip.mp4", "sha256": "00", "size": 1}]}),
            json!({"format": FORMAT, "version": 1, "signer": signer,
                "files": [{"name": "/etc/passwd", "sha256": "00", "size": 1}]}),
            json!({"format": FORMAT, "version": 1, "signer": signer,
                "files": [{"name": "clip.mp4", "sha256": "00", "size": 1},
                          {"name": "clip.mp4", "sha256": "00", "size": 1}]}),
            json!({"format": FORMAT, "version": 1,
                "signer": {"algorithm": "ed25519", "public_key": public_key, "fingerprint": "00"},
                "files": [{"name": "clip.mp4", "sha256": "00", "size": 1}]}),
        ];
        for case in cases {
            let result = sign_raw(case.clone());
            assert_eq!(result.status, Verdict::Invalid, "{case}: {}", result.detail);
        }
        std::fs::write(manifest_path(&clip), b"not json").unwrap();
        assert_eq!(verify(&clip, None).status, Verdict::Invalid);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_new_export_at_the_same_name_drops_the_old_signature() {
        let key = key(9);
        let (dir, clip) = signed_export(&key);
        remove_signature(&clip);
        assert!(!manifest_path(&clip).exists() && !signature_path(&clip).exists());
        assert_eq!(verify(&clip, None).status, Verdict::Unsigned);
        remove_signature(&clip);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn the_key_is_made_once_and_then_reused() {
        let dir = temp_dir("key");
        let path = key_path(&dir.join("config.json"));
        assert_eq!(path, dir.join(KEY_FILE));
        assert!(load_key(&path).unwrap().is_none(), "checking makes no key");
        assert!(!path.exists());
        let first = load_or_create_key(&path).unwrap();
        let again = load_or_create_key(&path).unwrap();
        assert_eq!(first.to_bytes(), again.to_bytes());
        assert_eq!(
            load_key(&path).unwrap().unwrap().to_bytes(),
            first.to_bytes()
        );
        // Several exports at once still end up with one key.
        std::fs::remove_file(&path).unwrap();
        let keys: Vec<[u8; 32]> = std::thread::scope(|scope| {
            let handles: Vec<_> = (0..4)
                .map(|_| scope.spawn(|| load_or_create_key(&path).unwrap().to_bytes()))
                .collect();
            handles.into_iter().map(|h| h.join().unwrap()).collect()
        });
        assert!(keys.windows(2).all(|pair| pair[0] == pair[1]));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn the_key_file_is_private_and_a_readable_one_is_refused() {
        use std::os::unix::fs::PermissionsExt;
        let dir = temp_dir("key-mode");
        let path = dir.join(KEY_FILE);
        load_or_create_key(&path).unwrap();
        let mode = std::fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600, "{mode:o}");
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert!(load_key(&path).is_err());
        assert!(load_or_create_key(&path).is_err(), "never replaced or used");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_file_the_manifest_does_not_list_is_not_vouched_for() {
        let key = key(10);
        let (dir, clip) = signed_export(&key);
        // Shown as `clip.mp4` where extensions are hidden; `clip.final.mp4`
        // also finds `clip.manifest.json`, which vouches for `clip.mp4` only.
        for forged in ["clip.mp4.mp4", "clip.final.mp4", "clip.analytics.mp4"] {
            std::fs::write(dir.join(forged), b"forged video").unwrap();
            let result = verify(&dir.join(forged), Some(&key.verifying_key()));
            assert_eq!(
                result.status,
                Verdict::Unsigned,
                "{forged}: {}",
                result.detail
            );
            assert!(result.detail.contains("clip.mp4"), "{}", result.detail);
            assert!(result.manifest.is_none() && result.files.is_empty());
        }
        assert_eq!(
            verify(&clip, Some(&key.verifying_key())).status,
            Verdict::Valid
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn names_that_are_plain_on_this_system_verify() {
        // A Linux user may save a clip as `10:55 front\door.mp4`.
        let key = key(11);
        let dir = temp_dir("names");
        let clip = dir.join("10:55 front\\door.mp4");
        std::fs::write(&clip, b"video").unwrap();
        sign_export(&key, &facts(), std::slice::from_ref(&clip)).unwrap();
        let result = verify(&clip, Some(&key.verifying_key()));
        assert_eq!(result.status, Verdict::Valid, "{}", result.detail);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn only_the_canonical_manifest_is_read() {
        let key = key(12);
        let dir = temp_dir("canonical");
        let clip = dir.join("clip.mp4");
        std::fs::write(&clip, b"video").unwrap();
        sign_export(&key, &facts(), std::slice::from_ref(&clip)).unwrap();
        let canonical = std::fs::read(manifest_path(&clip)).unwrap();
        let text = String::from_utf8(canonical.clone()).unwrap();
        let manifest: Value = serde_json::from_slice(&canonical).unwrap();
        // Each signed by the key itself: only the form is wrong. Readers
        // disagree on such files (a repeated key, `1.0` for `1`).
        let cases = [
            serde_json::to_vec_pretty(&manifest).unwrap(),
            format!(
                "{},\"camera\":{{\"id\":\"cam-9\",\"name\":\"Back\"}}}}",
                &text[..text.len() - 1]
            )
            .into_bytes(),
            text.replace("\"version\":1", "\"version\":1.0")
                .into_bytes(),
            [&b"\xef\xbb\xbf"[..], &canonical].concat(),
        ];
        for bytes in cases {
            std::fs::write(manifest_path(&clip), &bytes).unwrap();
            std::fs::write(signature_path(&clip), key.sign(&bytes).to_bytes()).unwrap();
            let result = verify(&clip, Some(&key.verifying_key()));
            assert_eq!(
                result.status,
                Verdict::Invalid,
                "{}: {}",
                String::from_utf8_lossy(&bytes),
                result.detail
            );
        }
        // What the recorder writes for odd names reads back the same (the
        // standalone script's test holds the same bytes).
        let odd = json!({"name": "a\"b\\c/d\u{1}\u{8}\u{c}\n\r\t\u{1f}\u{7f}é\u{2028}😀", "n": -1});
        assert_eq!(
            String::from_utf8(canonical_json(&odd)).unwrap(),
            "{\"n\":-1,\"name\":\"a\\\"b\\\\c/d\\u0001\\b\\f\\n\\r\\t\\u001f\u{7f}é\u{2028}😀\"}"
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn an_expected_fingerprint_decides_validity() {
        let key = key(13);
        let (dir, clip) = signed_export(&key);
        let own = fingerprint(&hex(key.verifying_key().as_bytes())).unwrap();
        // Checked where the recorder's key is not: intact, signer unconfirmed.
        let mut result = verify(&clip, None);
        assert_eq!(result.status, Verdict::OtherRecorder);
        assert!(describe(&result).starts_with("INTACT, SIGNER NOT CONFIRMED: "));
        expect_fingerprint(&mut result, &grouped(&own).to_uppercase());
        assert_eq!(result.status, Verdict::Valid, "{}", result.detail);
        let mut result = verify(&clip, Some(&key.verifying_key()));
        expect_fingerprint(&mut result, &"00".repeat(32));
        assert_eq!(result.status, Verdict::OtherRecorder);
        // Nothing to confirm on a modified export.
        std::fs::write(&clip, b"changed").unwrap();
        let mut result = verify(&clip, None);
        expect_fingerprint(&mut result, &own);
        assert_eq!(result.status, Verdict::Modified);
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// The same edge cases as the standalone script's test: both verifiers
    /// must agree on every one.
    #[test]
    fn ed25519_edge_cases_match_the_standalone_script() {
        let cases: [(&str, &str, &str, bool); 5] = [
            ("03a107bff3ce10be1d70dd18e74bc09967e4d6309ba50d5f1ddc8664125531b8", "6e6575726f7761746368",
             "affc5761f7b0e0ab7b26bfc377297a95e016310cb4b734bd741dbe6b5cba3a114916a46e2cd1341357b6b9aae8036ab9481e88f0dbc96219357750a184d11706", true),
            // S + L: the same signature, not reduced.
            ("03a107bff3ce10be1d70dd18e74bc09967e4d6309ba50d5f1ddc8664125531b8", "6e6575726f7761746368",
             "affc5761f7b0e0ab7b26bfc377297a95e016310cb4b734bd741dbe6b5cba3a1136ea99cb4634476b2d53b14dc7fd48ce481e88f0dbc96219357750a184d11716", false),
            // R is the identity (small order), S = k * a.
            ("03a107bff3ce10be1d70dd18e74bc09967e4d6309ba50d5f1ddc8664125531b8", "6e6575726f7761746368",
             "0100000000000000000000000000000000000000000000000000000000000000a53697efc5633dc1416d1f16b8cce8a75b1918643a5ea7b900b3c454a4b4ee03", false),
            // The identity as the key.
            ("0100000000000000000000000000000000000000000000000000000000000000", "6e6575726f7761746368",
             "01000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000", false),
            // A key with a small-order part, on a message where it cancels out.
            ("b502ff3d92e31d8190b4aa4ea0414005167fad089c4de9dac8a2fc850fed4f58", "6d697865642037",
             "26f3c95afc47f380558d4861218078f09630bde38dc93158e221b8f3012bd3c790b774ec7d4efdb846b791058c7366f659c4926ef81da44e1ccbf68a707de70f", true),
        ];
        for (key, message, signature, valid) in cases {
            let message: Vec<u8> = (0..message.len())
                .step_by(2)
                .map(|at| u8::from_str_radix(&message[at..at + 2], 16).unwrap())
                .collect();
            let checks = unhex::<32>(key)
                .and_then(|key| VerifyingKey::from_bytes(&key).ok())
                .zip(unhex::<64>(signature))
                .is_some_and(|(key, signature)| {
                    key.verify_strict(&message, &Signature::from_bytes(&signature))
                        .is_ok()
                });
            assert_eq!(checks, valid, "{key} {signature}");
        }
    }

    #[test]
    fn a_damaged_key_file_is_kept_and_reported() {
        let dir = temp_dir("key-damaged");
        let path = dir.join(KEY_FILE);
        nw_analytics_sdk::secrets::write(&path, KEY_PURPOSE, &[7; 31], false).unwrap();
        let error = load_or_create_key(&path).unwrap_err();
        assert!(error.to_string().contains("not a key"), "{error}");
        assert_eq!(
            nw_analytics_sdk::secrets::read(&path, KEY_PURPOSE).unwrap(),
            [7; 31],
            "never replaced"
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn fingerprints_are_shown_in_groups_of_four() {
        assert_eq!(grouped("0123456789ab"), "0123 4567 89ab");
        let text = describe(&verify(Path::new("/nonexistent/clip.mp4"), None));
        assert!(text.starts_with("UNSIGNED: "), "{text}");
    }
}
