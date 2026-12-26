//! The picture-health files, under one root (the recorder's local data
//! folder, next to event pictures):
//!
//! ```text
//! settings.json                  the checks' settings
//! cameras/<key>/reference.jpg    the reference picture (masked, ≤ 320 × 180)
//! cameras/<key>/reference.json   when and how it was taken, under which masks
//! cameras/<key>/latest.jpg       the last picture analysed (the "after")
//! cameras/<key>/latest.mask      the masks it was taken under
//! cameras/<key>/state.json       the tracker's state
//! ```
//!
//! `<key>` is the camera id when it is plainly safe as a folder name, else a
//! hash of it: no id reaches outside the root. Every file is written whole
//! or not at all (a temporary file, then a rename), read with a size cap,
//! and a corrupt one is removed instead of trusted. A picture taken under
//! other privacy masks may show what is masked now: it is removed, never
//! returned. Blocking: call from
//! `spawn_blocking`.

use std::io::{self, Read as _};
use std::path::{Path, PathBuf};

use nw_core::camera::CameraConfig;
use nw_core::picture_health::PictureHealthSettings;
use serde::{Deserialize, Serialize};

use super::analyze::Features;
use super::tracker::TrackerState;

/// Largest picture file read.
pub const MAX_JPEG_BYTES: u64 = 256 * 1024;
/// Largest JSON file read.
pub const MAX_JSON_BYTES: u64 = 16 * 1024;
pub const VERSION: u32 = 1;

/// How a reference picture was taken.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReferenceSource {
    /// By itself, once the camera streamed cleanly.
    #[default]
    Auto,
    /// A user confirmed the view ("This view is correct").
    User,
}

/// `reference.json`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ReferenceMeta {
    pub version: u32,
    pub camera_id: String,
    pub captured_ms: i64,
    pub source: ReferenceSource,
    /// The decoded picture's size (its shape: a changed stream shape makes
    /// the reference stale).
    pub width: u32,
    pub height: u32,
    /// [`mask_hash`] of the masks it was taken under.
    pub mask_hash: String,
    /// The reference's measures, for diagnostics.
    pub features: Features,
}

/// A camera's reference as found on disk.
#[derive(Debug, Clone, PartialEq)]
pub enum LoadedReference {
    /// There is none.
    Missing,
    /// It was taken under other privacy masks.
    Stale(ReferenceMeta),
    /// It was unreadable and has been removed.
    Corrupt,
    Ready {
        meta: ReferenceMeta,
        jpeg: Vec<u8>,
    },
}

/// `settings.json`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct SettingsFile {
    #[serde(default)]
    version: u32,
    #[serde(flatten)]
    settings: PictureHealthSettings,
}

/// 64-bit FNV-1a.
pub fn fnv1a64(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0xcbf2_9ce4_8422_2325, |hash, byte| {
        (hash ^ u64::from(*byte)).wrapping_mul(0x0000_0100_0000_01b3)
    })
}

/// A short fingerprint of `camera`'s privacy masks ("" without masks).
pub fn mask_hash(camera: &CameraConfig) -> String {
    let key = crate::streams::privacy::mask_key(camera);
    if key.is_empty() {
        String::new()
    } else {
        format!("{:016x}", fnv1a64(key.as_bytes()))
    }
}

/// The folder name of camera `id`.
pub fn camera_key(id: &str) -> String {
    let plain = !id.is_empty()
        && id.len() <= 64
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_');
    if plain {
        id.to_owned()
    } else {
        format!("id-{:016x}", fnv1a64(id.as_bytes()))
    }
}

/// The whole of `path`, if it exists and is at most `cap` bytes.
fn read_capped(path: &Path, cap: u64) -> io::Result<Option<Vec<u8>>> {
    let file = match std::fs::File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    if file.metadata()?.len() > cap {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "file too large"));
    }
    let mut bytes = Vec::new();
    file.take(cap.saturating_add(1)).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > cap {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "file too large"));
    }
    Ok(Some(bytes))
}

/// Write `bytes` to `path` whole or not at all.
pub fn write_atomic(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let parent = path
        .parent()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "no folder"))?;
    std::fs::create_dir_all(parent)?;
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(".tmp");
    let tmp = PathBuf::from(tmp);
    let written =
        crate::config::write_private(&tmp, bytes).and_then(|()| std::fs::rename(&tmp, path));
    if written.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    written
}

fn is_jpeg(bytes: &[u8]) -> bool {
    bytes.starts_with(&[0xff, 0xd8])
}

#[derive(Debug, Clone, PartialEq)]
pub struct ReferenceStore {
    root: PathBuf,
}

impl ReferenceStore {
    pub fn new(root: PathBuf) -> Self {
        Self { root }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    fn cameras_dir(&self) -> PathBuf {
        self.root.join("cameras")
    }

    pub fn camera_dir(&self, id: &str) -> PathBuf {
        self.cameras_dir().join(camera_key(id))
    }

    pub fn load_settings(&self) -> PictureHealthSettings {
        let path = self.root.join("settings.json");
        match read_capped(&path, MAX_JSON_BYTES) {
            Ok(Some(bytes)) => match serde_json::from_slice::<SettingsFile>(&bytes) {
                Ok(file) => file.settings.clamped(),
                Err(error) => {
                    tracing::warn!(%error, "Picture health settings unreadable; using defaults");
                    PictureHealthSettings::default()
                }
            },
            Ok(None) => PictureHealthSettings::default(),
            Err(error) => {
                tracing::warn!(%error, "Picture health settings unreadable; using defaults");
                PictureHealthSettings::default()
            }
        }
    }

    pub fn save_settings(&self, settings: &PictureHealthSettings) -> io::Result<()> {
        let file = SettingsFile {
            version: VERSION,
            settings: settings.clone(),
        };
        let bytes = serde_json::to_vec_pretty(&file).map_err(io::Error::other)?;
        write_atomic(&self.root.join("settings.json"), &bytes)
    }

    /// Camera `id`'s reference, judged against its masks now.
    pub fn load_reference(&self, id: &str, mask_hash: &str) -> LoadedReference {
        let dir = self.camera_dir(id);
        let meta = match read_capped(&dir.join("reference.json"), MAX_JSON_BYTES) {
            Ok(None) => return LoadedReference::Missing,
            Ok(Some(bytes)) => serde_json::from_slice::<ReferenceMeta>(&bytes).ok(),
            Err(_) => None,
        };
        let meta = meta.filter(|meta| meta.version == VERSION && meta.camera_id == id);
        if let Some(meta) = meta.as_ref().filter(|meta| meta.mask_hash != mask_hash) {
            // What it was stays known (the user confirms the view again);
            // the picture itself goes.
            let _ = std::fs::remove_file(dir.join("reference.jpg"));
            return LoadedReference::Stale(meta.clone());
        }
        let jpeg = read_capped(&dir.join("reference.jpg"), MAX_JPEG_BYTES)
            .ok()
            .flatten()
            .filter(|jpeg| is_jpeg(jpeg));
        let (Some(meta), Some(jpeg)) = (meta, jpeg) else {
            tracing::warn!(camera = %id, "Picture health reference unreadable; removed");
            self.remove_reference(id);
            return LoadedReference::Corrupt;
        };
        LoadedReference::Ready { meta, jpeg }
    }

    /// Save a reference: the picture first, then what describes it.
    pub fn save_reference(&self, meta: &ReferenceMeta, jpeg: &[u8]) -> io::Result<()> {
        let dir = self.camera_dir(&meta.camera_id);
        write_atomic(&dir.join("reference.jpg"), jpeg)?;
        let bytes = serde_json::to_vec_pretty(meta).map_err(io::Error::other)?;
        write_atomic(&dir.join("reference.json"), &bytes)
    }

    pub fn remove_reference(&self, id: &str) {
        let dir = self.camera_dir(id);
        let _ = std::fs::remove_file(dir.join("reference.json"));
        let _ = std::fs::remove_file(dir.join("reference.jpg"));
    }

    /// The reference picture as it is, for showing.
    pub fn reference_jpeg(&self, id: &str, mask_hash: &str) -> Option<Vec<u8>> {
        match self.load_reference(id, mask_hash) {
            LoadedReference::Ready { jpeg, .. } => Some(jpeg),
            _ => None,
        }
    }

    /// Save the last picture analysed, then the masks it was taken under: a
    /// write cut off in between leaves a picture nobody is shown.
    pub fn save_latest(&self, id: &str, mask_hash: &str, jpeg: &[u8]) -> io::Result<()> {
        let dir = self.camera_dir(id);
        let masks = dir.join("latest.mask");
        let same = std::fs::read_to_string(&masks).is_ok_and(|kept| kept == mask_hash);
        if !same {
            let _ = std::fs::remove_file(&masks);
        }
        write_atomic(&dir.join("latest.jpg"), jpeg)?;
        if same {
            return Ok(());
        }
        write_atomic(&masks, mask_hash.as_bytes())
    }

    /// The last picture analysed, and how old it is.
    pub fn load_latest(&self, id: &str, mask_hash: &str) -> Option<(Vec<u8>, std::time::Duration)> {
        let dir = self.camera_dir(id);
        let path = dir.join("latest.jpg");
        let modified = std::fs::metadata(&path)
            .and_then(|meta| meta.modified())
            .ok()?;
        let same =
            std::fs::read_to_string(dir.join("latest.mask")).is_ok_and(|kept| kept == mask_hash);
        if !same {
            let _ = std::fs::remove_file(&path);
            return None;
        }
        let age = modified.elapsed().unwrap_or(std::time::Duration::MAX);
        let jpeg = read_capped(&path, MAX_JPEG_BYTES)
            .ok()
            .flatten()
            .filter(|jpeg| is_jpeg(jpeg))?;
        Some((jpeg, age))
    }

    pub fn load_state(&self, id: &str) -> Option<TrackerState> {
        let path = self.camera_dir(id).join("state.json");
        let bytes = match read_capped(&path, MAX_JSON_BYTES) {
            Ok(Some(bytes)) => bytes,
            Ok(None) => return None,
            Err(_) => {
                let _ = std::fs::remove_file(&path);
                return None;
            }
        };
        match serde_json::from_slice::<TrackerState>(&bytes) {
            Ok(state) if state.version == super::tracker::STATE_VERSION => Some(state),
            _ => {
                tracing::warn!(camera = %id, "Picture health state unreadable; removed");
                let _ = std::fs::remove_file(&path);
                None
            }
        }
    }

    pub fn save_state(&self, id: &str, state: &TrackerState) -> io::Result<()> {
        let bytes = serde_json::to_vec(state).map_err(io::Error::other)?;
        write_atomic(&self.camera_dir(id).join("state.json"), &bytes)
    }

    /// Remove everything kept for camera `id` (it was removed). Only its own
    /// folder, made from its key, inside the root.
    pub fn forget(&self, id: &str) -> io::Result<()> {
        let dir = self.camera_dir(id);
        if dir.parent() != Some(self.cameras_dir().as_path()) {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "outside root"));
        }
        match std::fs::remove_dir_all(&dir) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
            other => other,
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// A fresh folder of its own for one test.
    pub(crate) fn temp_root(name: &str) -> PathBuf {
        let root = std::env::temp_dir().join(format!(
            "nw-picture-health-{name}-{}-{}",
            std::process::id(),
            fnv1a64(format!("{:?}", std::time::Instant::now()).as_bytes())
        ));
        let _ = std::fs::remove_dir_all(&root);
        root
    }

    fn jpeg() -> Vec<u8> {
        let image = image::RgbImage::from_pixel(32, 18, image::Rgb([10, 200, 30]));
        let mut bytes = Vec::new();
        image::codecs::jpeg::JpegEncoder::new_with_quality(&mut bytes, 85)
            .encode_image(&image)
            .unwrap();
        bytes
    }

    fn meta(id: &str) -> ReferenceMeta {
        ReferenceMeta {
            version: VERSION,
            camera_id: id.into(),
            captured_ms: 123,
            source: ReferenceSource::User,
            width: 32,
            height: 18,
            mask_hash: String::new(),
            features: Features::default(),
        }
    }

    #[test]
    fn a_reference_survives_a_new_store() {
        let root = temp_root("restart");
        let store = ReferenceStore::new(root.clone());
        store.save_reference(&meta("cam-1"), &jpeg()).unwrap();
        let again = ReferenceStore::new(root.clone());
        match again.load_reference("cam-1", "") {
            LoadedReference::Ready {
                meta: loaded,
                jpeg: bytes,
            } => {
                assert_eq!(loaded, meta("cam-1"));
                assert_eq!(bytes, jpeg());
            }
            other => panic!("{other:?}"),
        }
        assert_eq!(again.reference_jpeg("cam-1", ""), Some(jpeg()));
        assert_eq!(again.load_reference("cam-2", ""), LoadedReference::Missing);
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn corrupt_files_are_removed() {
        let root = temp_root("corrupt");
        let store = ReferenceStore::new(root.clone());
        store.save_reference(&meta("cam-1"), &jpeg()).unwrap();
        let dir = store.camera_dir("cam-1");
        std::fs::write(dir.join("reference.json"), b"{not json").unwrap();
        assert_eq!(store.load_reference("cam-1", ""), LoadedReference::Corrupt);
        assert!(!dir.join("reference.jpg").exists());
        assert_eq!(store.load_reference("cam-1", ""), LoadedReference::Missing);
        // A picture that is no JPEG.
        store.save_reference(&meta("cam-1"), &jpeg()).unwrap();
        std::fs::write(dir.join("reference.jpg"), b"GIF89a").unwrap();
        assert_eq!(store.load_reference("cam-1", ""), LoadedReference::Corrupt);
        // Another camera's description.
        store.save_reference(&meta("cam-1"), &jpeg()).unwrap();
        let bytes = serde_json::to_vec(&meta("cam-9")).unwrap();
        std::fs::write(dir.join("reference.json"), bytes).unwrap();
        assert_eq!(store.load_reference("cam-1", ""), LoadedReference::Corrupt);
        // A corrupt state is dropped.
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("state.json"), b"[1,2").unwrap();
        assert_eq!(store.load_state("cam-1"), None);
        assert!(!dir.join("state.json").exists());
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn unsafe_ids_get_a_hashed_folder() {
        assert_eq!(camera_key("cam_1-A"), "cam_1-A");
        for id in ["../etc", "a/b", "", "c:\\x", &"x".repeat(65)] {
            let key = camera_key(id);
            assert!(key.starts_with("id-") && key.len() == 19, "{id} → {key}");
        }
        let store = ReferenceStore::new(PathBuf::from("/root-x"));
        assert_eq!(
            store.camera_dir("../../evil").parent().unwrap(),
            Path::new("/root-x/cameras")
        );
    }

    #[test]
    fn oversize_files_are_rejected() {
        let root = temp_root("oversize");
        let store = ReferenceStore::new(root.clone());
        store.save_reference(&meta("cam-1"), &jpeg()).unwrap();
        let mut big = vec![0xff, 0xd8];
        big.resize(MAX_JPEG_BYTES as usize + 1, 0);
        std::fs::write(store.camera_dir("cam-1").join("reference.jpg"), &big).unwrap();
        assert_eq!(store.load_reference("cam-1", ""), LoadedReference::Corrupt);
        store.save_latest("cam-1", "", &big).unwrap();
        assert!(store.load_latest("cam-1", "").is_none());
        store.save_latest("cam-1", "", &jpeg()).unwrap();
        let (latest, age) = store.load_latest("cam-1", "").unwrap();
        assert_eq!(latest, jpeg());
        assert!(age < std::time::Duration::from_secs(60));
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn a_changed_mask_makes_the_reference_stale() {
        let root = temp_root("stale");
        let store = ReferenceStore::new(root.clone());
        let mut camera = CameraConfig::new("Cam", "rtsp://cam.invalid/a");
        camera.id = "cam-1".into();
        assert_eq!(mask_hash(&camera), "");
        camera.privacy_masks = vec![nw_core::privacy::PrivacyMask::rect(0.0, 0.0, 0.5, 0.5)];
        let masked = mask_hash(&camera);
        assert_eq!(masked.len(), 16);
        let mut m = meta("cam-1");
        m.mask_hash = masked.clone();
        store.save_reference(&m, &jpeg()).unwrap();
        assert!(matches!(
            store.load_reference("cam-1", &masked),
            LoadedReference::Ready { .. }
        ));
        camera.privacy_masks = vec![nw_core::privacy::PrivacyMask::rect(0.0, 0.0, 0.6, 0.5)];
        assert!(matches!(
            store.load_reference("cam-1", &mask_hash(&camera)),
            LoadedReference::Stale(_)
        ));
        // The picture taken under the old masks is gone; that there was one
        // stays known.
        assert!(!store.camera_dir("cam-1").join("reference.jpg").exists());
        assert!(matches!(
            store.load_reference("cam-1", &mask_hash(&camera)),
            LoadedReference::Stale(_)
        ));
        store.save_latest("cam-1", &masked, &jpeg()).unwrap();
        assert!(store.load_latest("cam-1", &masked).is_some());
        assert!(store.load_latest("cam-1", &mask_hash(&camera)).is_none());
        assert!(!store.camera_dir("cam-1").join("latest.jpg").exists());
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn forget_removes_only_that_camera() {
        let root = temp_root("forget");
        let store = ReferenceStore::new(root.clone());
        store.save_reference(&meta("cam-1"), &jpeg()).unwrap();
        store.save_reference(&meta("cam-2"), &jpeg()).unwrap();
        store
            .save_settings(&PictureHealthSettings::default())
            .unwrap();
        store.forget("cam-1").unwrap();
        assert!(!store.camera_dir("cam-1").exists());
        assert!(store.camera_dir("cam-2").exists());
        assert!(root.join("settings.json").exists());
        store.forget("cam-1").unwrap();
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn settings_and_state_round_trip() {
        let root = temp_root("settings");
        let store = ReferenceStore::new(root.clone());
        assert_eq!(store.load_settings(), PictureHealthSettings::default());
        let settings = PictureHealthSettings {
            enabled: false,
            interval_minutes: 45,
            disabled_cameras: vec!["cam-3".into()],
            ..Default::default()
        };
        store.save_settings(&settings).unwrap();
        assert_eq!(ReferenceStore::new(root.clone()).load_settings(), settings);
        std::fs::write(root.join("settings.json"), b"garbage").unwrap();
        assert_eq!(store.load_settings(), PictureHealthSettings::default());
        let state = TrackerState {
            version: super::super::tracker::STATE_VERSION,
            color_capable: true,
            ..TrackerState::default()
        };
        store.save_state("cam-1", &state).unwrap();
        assert_eq!(store.load_state("cam-1"), Some(state));
        let _ = std::fs::remove_dir_all(root);
    }
}
