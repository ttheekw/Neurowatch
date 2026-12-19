//! Floor plans: images of a site with cameras placed on them.
//!
//! Plans live in their own folder beside the configuration file, not in it:
//! `<config dir>/floor-plans/plans.json` lists them and each plan's image is
//! `<plan id>.png` or `<plan id>.jpg` there. A recorder without floor plans
//! never reads or writes that folder, so plans survive a downgrade and the
//! configuration file (and what the web portal reads and writes of it) stays
//! as it was.
//!
//! Every name in the folder is made here from an id the recorder generated;
//! nothing a client sends is used as a path. Images are checked by content
//! (PNG or JPEG, size in bytes and pixels) before anything is written.
//! Fields a newer recorder wrote are kept when this one saves.
//!
//! IPC: [`crate::ipc::floor_plans_handler`].

use std::collections::HashSet;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

/// The folder, beside the configuration file.
pub const DIR_NAME: &str = "floor-plans";
const LIST_FILE: &str = "plans.json";
/// Largest image file accepted.
pub const MAX_IMAGE_BYTES: usize = 5 * 1024 * 1024;
/// Smallest and largest image width or height, in pixels.
pub const MIN_SIDE: u32 = 16;
pub const MAX_SIDE: u32 = 8192;
pub const MAX_PLANS: usize = 50;
pub const MAX_MARKERS: usize = 256;
pub const MAX_NAME_CHARS: usize = 80;
/// How large a plan's cameras are drawn, in percent of the normal size.
pub const CAMERA_SIZES: std::ops::RangeInclusive<u16> = 40..=300;

/// Serialises every read-modify-write of the folder (one recorder process).
static STORE_LOCK: Mutex<()> = Mutex::new(());

#[derive(Debug, thiserror::Error)]
pub enum FloorPlanError {
    /// A request that cannot be stored as it is (shown to the user).
    #[error("{0}")]
    Invalid(String),
    #[error("there is no such floor plan")]
    NotFound,
    #[error("the floor plans file could not be read: {0}")]
    Corrupt(String),
    #[error("floor plans could not be stored: {0}")]
    Io(#[from] io::Error),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ImageFormat {
    Png,
    Jpeg,
}

impl ImageFormat {
    fn extension(self) -> &'static str {
        match self {
            Self::Png => "png",
            Self::Jpeg => "jpg",
        }
    }
}

/// What the recorder knows of a plan's image (the file is read separately).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlanImage {
    pub format: ImageFormat,
    pub width: u32,
    pub height: u32,
    pub bytes: u64,
}

/// A camera on a plan, at a fraction of the image's width (`x`) and height
/// (`y`), optionally facing `angle` degrees (0 = up, clockwise).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Marker {
    pub camera_id: String,
    pub x: f64,
    pub y: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub angle: Option<u16>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

/// A marker as a client sends it (fields it does not know are ignored).
#[derive(Debug, Clone, Deserialize)]
pub struct MarkerInput {
    pub camera_id: String,
    pub x: f64,
    pub y: f64,
    #[serde(default)]
    pub angle: Option<u16>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FloorPlan {
    pub id: String,
    pub name: String,
    pub image: PlanImage,
    #[serde(default)]
    pub markers: Vec<Marker>,
    /// How large this plan's cameras are drawn ([`CAMERA_SIZES`]); none: 100.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub camera_size: Option<u16>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PlansFile {
    pub version: u32,
    #[serde(default)]
    pub plans: Vec<FloorPlan>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

impl Default for PlansFile {
    fn default() -> Self {
        Self {
            version: 1,
            plans: Vec::new(),
            extra: Map::new(),
        }
    }
}

/// A plan id as the recorder makes them: a lowercase hyphenated UUID.
pub fn valid_plan_id(id: &str) -> bool {
    id.len() == 36
        && id
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b) || b == b'-')
        && uuid::Uuid::parse_str(id).is_ok()
}

/// A plan's name, trimmed.
pub fn validate_name(name: &str) -> Result<String, FloorPlanError> {
    let name = name.trim();
    if name.is_empty() {
        return Err(FloorPlanError::Invalid("Give the floor plan a name".into()));
    }
    if name.chars().count() > MAX_NAME_CHARS {
        return Err(FloorPlanError::Invalid(format!(
            "A floor plan's name is at most {MAX_NAME_CHARS} characters"
        )));
    }
    if name.chars().any(char::is_control) {
        return Err(FloorPlanError::Invalid(
            "A floor plan's name cannot contain control characters".into(),
        ));
    }
    Ok(name.to_owned())
}

/// A plan's camera size, in percent.
pub fn validate_camera_size(percent: u16) -> Result<u16, FloorPlanError> {
    if !CAMERA_SIZES.contains(&percent) {
        return Err(FloorPlanError::Invalid(format!(
            "A floor plan's camera size is {} to {} percent",
            CAMERA_SIZES.start(),
            CAMERA_SIZES.end()
        )));
    }
    Ok(percent)
}

/// The format and size of an image, or why it is not accepted.
pub fn inspect_image(data: &[u8]) -> Result<PlanImage, FloorPlanError> {
    if data.len() > MAX_IMAGE_BYTES {
        return Err(FloorPlanError::Invalid(format!(
            "The image is larger than {} MB",
            MAX_IMAGE_BYTES / (1024 * 1024)
        )));
    }
    let (format, width, height) = if let Some(size) = png_size(data) {
        (ImageFormat::Png, size.0, size.1)
    } else if let Some(size) = jpeg_size(data) {
        (ImageFormat::Jpeg, size.0, size.1)
    } else {
        return Err(FloorPlanError::Invalid(
            "The image must be a PNG or JPEG file".into(),
        ));
    };
    for side in [width, height] {
        if !(MIN_SIDE..=MAX_SIDE).contains(&side) {
            return Err(FloorPlanError::Invalid(format!(
                "The image must be {MIN_SIDE} to {MAX_SIDE} pixels wide and high (this one is {width} × {height})"
            )));
        }
    }
    Ok(PlanImage {
        format,
        width,
        height,
        bytes: data.len() as u64,
    })
}

fn be_u16(data: &[u8], at: usize) -> Option<u16> {
    Some(u16::from_be_bytes([*data.get(at)?, *data.get(at + 1)?]))
}

fn be_u32(data: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_be_bytes(data.get(at..at + 4)?.try_into().ok()?))
}

/// Width and height from a PNG's IHDR chunk.
fn png_size(data: &[u8]) -> Option<(u32, u32)> {
    const SIGNATURE: &[u8] = b"\x89PNG\r\n\x1a\n";
    if !data.starts_with(SIGNATURE) || data.get(12..16)? != b"IHDR" {
        return None;
    }
    Some((be_u32(data, 16)?, be_u32(data, 20)?))
}

/// Width and height from a JPEG's first start-of-frame segment.
fn jpeg_size(data: &[u8]) -> Option<(u32, u32)> {
    if !data.starts_with(&[0xFF, 0xD8]) {
        return None;
    }
    let mut at = 2;
    loop {
        if *data.get(at)? != 0xFF {
            return None;
        }
        // Fill bytes before a marker.
        while *data.get(at)? == 0xFF {
            at += 1;
        }
        let marker = *data.get(at)?;
        at += 1;
        match marker {
            // Markers without a length.
            0x01 | 0xD0..=0xD7 => continue,
            // End of image or start of scan before any frame header.
            0xD9 | 0xDA => return None,
            _ => {}
        }
        let length = usize::from(be_u16(data, at)?);
        if length < 2 {
            return None;
        }
        // Start of frame: every 0xC0..=0xCF except DHT, JPG and DAC.
        if (0xC0..=0xCF).contains(&marker) && !matches!(marker, 0xC4 | 0xC8 | 0xCC) {
            let height = be_u16(data, at + 3)?;
            let width = be_u16(data, at + 5)?;
            return Some((u32::from(width), u32::from(height)));
        }
        at += length;
    }
}

/// `input` checked as a plan's markers: each on a camera of `cameras`, once,
/// inside the image. `existing` gives back fields a newer recorder stored.
pub fn validate_markers(
    input: Vec<MarkerInput>,
    cameras: &HashSet<String>,
    existing: &[Marker],
) -> Result<Vec<Marker>, FloorPlanError> {
    if input.len() > MAX_MARKERS {
        return Err(FloorPlanError::Invalid(format!(
            "A floor plan holds at most {MAX_MARKERS} cameras"
        )));
    }
    let mut seen = HashSet::new();
    let mut markers = Vec::with_capacity(input.len());
    for marker in input {
        if !cameras.contains(&marker.camera_id) {
            return Err(FloorPlanError::Invalid(format!(
                "There is no camera '{}' to place",
                marker.camera_id
            )));
        }
        if !seen.insert(marker.camera_id.clone()) {
            return Err(FloorPlanError::Invalid(
                "A camera is on a floor plan only once".into(),
            ));
        }
        let inside = |v: f64| v.is_finite() && (0.0..=1.0).contains(&v);
        if !inside(marker.x) || !inside(marker.y) {
            return Err(FloorPlanError::Invalid(
                "A camera must be placed inside the floor plan".into(),
            ));
        }
        if marker.angle.is_some_and(|angle| angle >= 360) {
            return Err(FloorPlanError::Invalid(
                "A camera's direction is 0 to 359 degrees".into(),
            ));
        }
        let extra = existing
            .iter()
            .find(|old| old.camera_id == marker.camera_id)
            .map(|old| old.extra.clone())
            .unwrap_or_default();
        markers.push(Marker {
            camera_id: marker.camera_id,
            x: marker.x,
            y: marker.y,
            angle: marker.angle,
            extra,
        });
    }
    Ok(markers)
}

/// The floor plans folder of a recorder whose configuration is at `config_path`.
pub fn dir_for(config_path: &Path) -> PathBuf {
    config_path
        .parent()
        .unwrap_or_else(|| Path::new("."))
        .join(DIR_NAME)
}

/// The plans and images in one folder.
pub struct Store {
    dir: PathBuf,
}

impl Store {
    pub fn new(dir: PathBuf) -> Self {
        Self { dir }
    }

    /// Run `f` with the folder to itself (no other floor plan change meanwhile).
    pub fn locked<T>(&self, f: impl FnOnce(&Self) -> T) -> T {
        let _guard = STORE_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        f(self)
    }

    fn list_path(&self) -> PathBuf {
        self.dir.join(LIST_FILE)
    }

    /// The stored plans; none when the folder or its list does not exist.
    pub fn load(&self) -> Result<PlansFile, FloorPlanError> {
        let text = match std::fs::read_to_string(self.list_path()) {
            Ok(text) => text,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                return Ok(PlansFile::default())
            }
            Err(error) => return Err(error.into()),
        };
        serde_json::from_str(&text).map_err(|error| FloorPlanError::Corrupt(error.to_string()))
    }

    /// Replace the list (written to a temporary file, then renamed).
    pub fn save(&self, file: &PlansFile) -> Result<(), FloorPlanError> {
        std::fs::create_dir_all(&self.dir)?;
        let text = serde_json::to_string_pretty(file)
            .map_err(|error| FloorPlanError::Corrupt(error.to_string()))?;
        let tmp = self.dir.join(format!("{LIST_FILE}.tmp"));
        let written = crate::config::write_private(&tmp, text.as_bytes())
            .and_then(|()| std::fs::rename(&tmp, self.list_path()));
        if let Err(error) = written {
            let _ = std::fs::remove_file(&tmp);
            return Err(error.into());
        }
        Ok(())
    }

    /// Where a plan's image is: made from its id and format only.
    pub fn image_path(&self, id: &str, format: ImageFormat) -> Result<PathBuf, FloorPlanError> {
        if !valid_plan_id(id) {
            return Err(FloorPlanError::NotFound);
        }
        Ok(self.dir.join(format!("{id}.{}", format.extension())))
    }

    pub fn write_image(
        &self,
        id: &str,
        format: ImageFormat,
        data: &[u8],
    ) -> Result<(), FloorPlanError> {
        let path = self.image_path(id, format)?;
        std::fs::create_dir_all(&self.dir)?;
        // Written whole or not at all: a full disk leaves no half image.
        let tmp = self.dir.join(format!("{id}.{}.tmp", format.extension()));
        let written =
            crate::config::write_private(&tmp, data).and_then(|()| std::fs::rename(&tmp, &path));
        if let Err(error) = written {
            let _ = std::fs::remove_file(&tmp);
            return Err(error.into());
        }
        Ok(())
    }

    pub fn read_image(&self, plan: &FloorPlan) -> Result<Vec<u8>, FloorPlanError> {
        let path = self.image_path(&plan.id, plan.image.format)?;
        match std::fs::read(path) {
            Ok(data) => Ok(data),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Err(FloorPlanError::Invalid(
                "This floor plan's image is missing; remove the plan and add it again".into(),
            )),
            Err(error) => Err(error.into()),
        }
    }

    /// Delete image files no stored plan uses (a plan removed, or an add
    /// that stopped half way). Only files named like a plan's image.
    pub fn remove_unused_images(&self, file: &PlansFile) {
        let Ok(entries) = std::fs::read_dir(&self.dir) else {
            return;
        };
        let used: HashSet<String> = file
            .plans
            .iter()
            .map(|plan| format!("{}.{}", plan.id, plan.image.format.extension()))
            .collect();
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            let Some((stem, extension)) = name.rsplit_once('.') else {
                continue;
            };
            if !matches!(extension, "png" | "jpg") || !valid_plan_id(stem) || used.contains(&name) {
                continue;
            }
            if let Err(error) = std::fs::remove_file(entry.path()) {
                tracing::warn!(file = %name, %error, "Could not delete an unused floor plan image");
            }
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// A PNG header of `width` × `height` (enough for [`inspect_image`]).
    pub(crate) fn png(width: u32, height: u32) -> Vec<u8> {
        let mut data = b"\x89PNG\r\n\x1a\n\0\0\0\x0dIHDR".to_vec();
        data.extend_from_slice(&width.to_be_bytes());
        data.extend_from_slice(&height.to_be_bytes());
        data.extend_from_slice(&[8, 2, 0, 0, 0, 0, 0, 0, 0]);
        data
    }

    /// A JPEG with an APP0 segment before its baseline frame header.
    pub(crate) fn jpeg(width: u16, height: u16) -> Vec<u8> {
        let mut data = vec![0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x10];
        data.extend_from_slice(b"JFIF\0\x01\x01\0\0\x01\0\x01\0\0");
        data.extend_from_slice(&[0xFF, 0xFF, 0xC2, 0x00, 0x11, 0x08]);
        data.extend_from_slice(&height.to_be_bytes());
        data.extend_from_slice(&width.to_be_bytes());
        data.extend_from_slice(&[3, 1, 0x22, 0, 2, 0x11, 1, 3, 0x11, 1]);
        data.extend_from_slice(&[0xFF, 0xD9]);
        data
    }

    fn temp_dir() -> PathBuf {
        std::env::temp_dir().join(format!("nw-floor-plans-{}", uuid::Uuid::new_v4()))
    }

    #[test]
    fn png_and_jpeg_sizes_are_read_from_their_headers() {
        let image = inspect_image(&png(1600, 900)).unwrap();
        assert_eq!(
            (image.format, image.width, image.height),
            (ImageFormat::Png, 1600, 900)
        );
        let image = inspect_image(&jpeg(640, 480)).unwrap();
        assert_eq!(
            (image.format, image.width, image.height),
            (ImageFormat::Jpeg, 640, 480)
        );
        assert_eq!(image.bytes, jpeg(640, 480).len() as u64);
    }

    #[test]
    fn other_files_and_sizes_out_of_bounds_are_refused() {
        for bad in [
            b"GIF89a\x10\0\x10\0".to_vec(),
            b"<svg xmlns='http://www.w3.org/2000/svg'/>".to_vec(),
            Vec::new(),
            png(100, 100)[..20].to_vec(),
            vec![0xFF, 0xD8, 0xFF, 0xDA, 0, 2],
            vec![0xFF, 0xD8, 0xFF, 0xE0, 0, 1],
            vec![0xFF, 0xD8, 0xFF, 0xE0, 0xFF, 0xFF],
            png(8, 100),
            png(100, MAX_SIDE + 1),
            jpeg(9000, 100),
        ] {
            assert!(
                matches!(inspect_image(&bad), Err(FloorPlanError::Invalid(_))),
                "{bad:?}"
            );
        }
        let mut huge = png(100, 100);
        huge.resize(MAX_IMAGE_BYTES + 1, 0);
        let message = inspect_image(&huge).unwrap_err().to_string();
        assert!(message.contains("larger than 5 MB"), "{message}");
        let mut largest = png(MAX_SIDE, MIN_SIDE);
        largest.resize(MAX_IMAGE_BYTES, 0);
        assert!(inspect_image(&largest).is_ok());
    }

    #[test]
    fn names_are_trimmed_short_and_printable() {
        assert_eq!(validate_name("  Ground floor ").unwrap(), "Ground floor");
        assert!(validate_name("   ").is_err());
        assert!(validate_name("a\nb").is_err());
        assert!(validate_name(&"x".repeat(MAX_NAME_CHARS + 1)).is_err());
        assert!(validate_name(&"é".repeat(MAX_NAME_CHARS)).is_ok());
    }

    #[test]
    fn plan_ids_are_the_recorders_own_uuids_only() {
        assert!(valid_plan_id(&uuid::Uuid::new_v4().to_string()));
        for bad in [
            "",
            "../plans",
            "..\\..\\x",
            "plans.json",
            "AAAAAAAA-AAAA-AAAA-AAAA-AAAAAAAAAAAA",
            "------------------------------------",
            "0123456789abcdef0123456789abcdef0123/",
        ] {
            assert!(!valid_plan_id(bad), "{bad}");
        }
        let store = Store::new(temp_dir());
        assert!(store.image_path("../config", ImageFormat::Png).is_err());
    }

    #[test]
    fn markers_must_be_inside_once_and_on_a_known_camera() {
        let cameras: HashSet<String> = ["a".to_owned(), "b".to_owned()].into();
        let marker = |id: &str, x: f64, y: f64, angle: Option<u16>| MarkerInput {
            camera_id: id.into(),
            x,
            y,
            angle,
        };
        let ok = validate_markers(
            vec![
                marker("a", 0.0, 1.0, Some(359)),
                marker("b", 0.5, 0.5, None),
            ],
            &cameras,
            &[],
        )
        .unwrap();
        assert_eq!(ok.len(), 2);
        for bad in [
            vec![marker("c", 0.5, 0.5, None)],
            vec![marker("a", 0.5, 0.5, None), marker("a", 0.1, 0.1, None)],
            vec![marker("a", -0.01, 0.5, None)],
            vec![marker("a", 0.5, 1.01, None)],
            vec![marker("a", f64::NAN, 0.5, None)],
            vec![marker("a", 0.5, f64::INFINITY, None)],
            vec![marker("a", 0.5, 0.5, Some(360))],
        ] {
            assert!(validate_markers(bad, &cameras, &[]).is_err());
        }
        let many: HashSet<String> = (0..=MAX_MARKERS).map(|i| format!("c{i}")).collect();
        let input = many.iter().map(|id| marker(id, 0.5, 0.5, None)).collect();
        assert!(validate_markers(input, &many, &[]).is_err());
    }

    #[test]
    fn the_list_round_trips_with_fields_a_newer_recorder_wrote() {
        let dir = temp_dir();
        let store = Store::new(dir.clone());
        assert_eq!(store.load().unwrap(), PlansFile::default());
        let id = uuid::Uuid::new_v4().to_string();
        let text = serde_json::json!({
            "version": 2,
            "levels": ["ground"],
            "plans": [{
                "id": id, "name": "Ground", "level": "ground",
                "image": {"format": "png", "width": 100, "height": 50, "bytes": 10},
                "markers": [{"camera_id": "a", "x": 0.5, "y": 0.25, "fov": 70}]
            }]
        });
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join(LIST_FILE), text.to_string()).unwrap();
        let loaded = store.load().unwrap();
        store.save(&loaded).unwrap();
        let again: Value =
            serde_json::from_str(&std::fs::read_to_string(dir.join(LIST_FILE)).unwrap()).unwrap();
        assert_eq!(again, text);
        // A marker sent again keeps what this recorder does not know.
        let markers = validate_markers(
            vec![MarkerInput {
                camera_id: "a".into(),
                x: 0.1,
                y: 0.1,
                angle: Some(90),
            }],
            &["a".to_owned()].into(),
            &loaded.plans[0].markers,
        )
        .unwrap();
        assert_eq!(markers[0].extra["fov"], 70);
        std::fs::write(dir.join(LIST_FILE), "{ not json").unwrap();
        assert!(matches!(store.load(), Err(FloorPlanError::Corrupt(_))));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn unused_images_are_deleted_and_other_files_are_left_alone() {
        let dir = temp_dir();
        let store = Store::new(dir.clone());
        let kept = uuid::Uuid::new_v4().to_string();
        let unused = uuid::Uuid::new_v4().to_string();
        store.write_image(&kept, ImageFormat::Png, b"a").unwrap();
        store.write_image(&unused, ImageFormat::Jpeg, b"b").unwrap();
        std::fs::write(dir.join("notes.png"), b"c").unwrap();
        let file = PlansFile {
            plans: vec![FloorPlan {
                id: kept.clone(),
                name: "Kept".into(),
                image: PlanImage {
                    format: ImageFormat::Png,
                    width: 16,
                    height: 16,
                    bytes: 1,
                },
                markers: Vec::new(),
                camera_size: None,
                extra: Map::new(),
            }],
            ..PlansFile::default()
        };
        store.remove_unused_images(&file);
        assert!(dir.join(format!("{kept}.png")).exists());
        assert!(!dir.join(format!("{unused}.jpg")).exists());
        assert!(dir.join("notes.png").exists());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_write_that_fails_leaves_no_partial_file() {
        let dir = temp_dir();
        let store = Store::new(dir.clone());
        let id = uuid::Uuid::new_v4().to_string();
        // The final name is taken by a folder: the rename fails.
        std::fs::create_dir_all(dir.join(format!("{id}.png"))).unwrap();
        assert!(store.write_image(&id, ImageFormat::Png, b"data").is_err());
        assert!(!dir.join(format!("{id}.png.tmp")).exists());
        std::fs::create_dir_all(dir.join(LIST_FILE)).unwrap();
        assert!(store.save(&PlansFile::default()).is_err());
        assert!(!dir.join(format!("{LIST_FILE}.tmp")).exists());
        let names: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .flatten()
            .map(|entry| entry.file_name())
            .collect();
        assert_eq!(names.len(), 2, "{names:?}");
        let _ = std::fs::remove_dir_all(dir);
    }
}
