//! Video frame types and shared memory layout constants.

use serde::{Deserialize, Serialize};

/// Identity assigned once by a shared camera stream, before fan-out.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct FrameIdentity {
    pub seq: u64,
    pub time_us: i64,
    /// Node receipt clock for live alignment across independently clocked streams.
    /// Zero for playback/legacy frames, whose presentation timeline remains authoritative.
    #[serde(default)]
    pub observed_us: i64,
}

/// Pixel format of a VideoFrame.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[repr(u8)]
pub enum PixelFormat {
    I420 = 0,   // YUV420 planar (most common decode output)
    Nv12 = 1,   // YUV420 semi-planar (NVIDIA NVDEC output)
    Rgb24 = 2,  // RGB packed (for annotated V3 frames)
    Rgba32 = 3, // RGBA packed (for overlay-composited frames)
    BGRx32 = 4, // BGRx packed — GStreamer BGRx; maps to Qt Format_RGB32 (little-endian)
}

/// A single decoded video frame.
#[derive(Debug, Clone)]
pub struct VideoFrame {
    pub width: u32,
    pub height: u32,
    pub format: PixelFormat,
    pub timestamp_us: i64,
    pub data: Vec<u8>,
}

/// Shared memory ring buffer layout constants.
pub mod shm {
    /// Number of frame slots per camera ring buffer.
    pub const SLOT_COUNT: usize = 8;

    /// Maximum raw frame payload size: 4K RGB24 (3840×2160×3 bytes).
    pub const MAX_FRAME_BYTES: usize = 3840 * 2160 * 3;

    /// Per-slot header: width(4) + height(4) + data_len(4) = 12 bytes.
    pub const SLOT_HEADER_BYTES: usize = 12;

    /// Total bytes per ring buffer slot (header + max payload).
    pub const SLOT_SIZE: usize = SLOT_HEADER_BYTES + MAX_FRAME_BYTES;

    /// Optional UI preview limit in milli-FPS (u32 LE); zero means unlimited.
    /// Lives in formerly reserved header space, preserving older readers/writers.
    pub const PREVIEW_RATE_OFFSET: usize = 4;
    /// Optional reader capability in reserved space; zero retains RGB.
    pub const PREVIEW_FORMAT_OFFSET: usize = 8;
    pub const NV12_CAPABILITY: u32 = 0x3156_5559; // YUV1
    /// NV12 payload has a four-byte colour descriptor. Legacy readers skip it.
    pub const NV12_SLOT_FLAG: u32 = 1 << 31;

    /// Global ring buffer header size (aligned to 64 bytes).
    pub const HEADER_BYTES: usize = 64;

    /// Optional picture identity trailer. Slot/payload offsets stay compatible
    /// with older desktop readers; each slot adds seq(u64) + UTC time(i64).
    pub const FRAME_IDENTITIES_OFFSET: usize = HEADER_BYTES + SLOT_COUNT * SLOT_SIZE;
    pub const FRAME_IDENTITY_BYTES: usize = 16;

    /// Separate optional observation trailer preserves existing identity offsets.
    pub const FRAME_OBSERVED_OFFSET: usize =
        FRAME_IDENTITIES_OFFSET + SLOT_COUNT * FRAME_IDENTITY_BYTES;

    /// Total shared memory size per camera, including both trailers.
    pub const TOTAL_BYTES: usize = FRAME_OBSERVED_OFFSET + SLOT_COUNT * 8;

    /// Shared memory name prefix. Windows section names (`Local\neurowatch_<key>`)
    /// always use it; Unix ring files use [`shm_name_prefix`].
    pub const SHM_PREFIX: &str = "/neurowatch_";

    /// Unix ring file name prefix outside a snap: `/dev/shm/neurowatch_<key>`.
    pub const SHM_NAME_PREFIX: &str = "neurowatch_";

    /// Prefix of the Unix ring file names in `/dev/shm` for this process.
    ///
    /// Strict snap confinement only allows shared memory named
    /// `snap.<SNAP_INSTANCE_NAME>.*`, so inside a snap the rings are
    /// `snap.<instance>.neurowatch_<key>`. The desktop app's reader applies the
    /// same rule (`ui/neurowatch/ipc/frame_reader.py`), and both are checked
    /// against `tests/fixtures/shm_ring_names.json`.
    pub fn shm_name_prefix() -> String {
        shm_name_prefix_for(std::env::var("SNAP_INSTANCE_NAME").ok().as_deref())
    }

    /// [`shm_name_prefix`] for a given `SNAP_INSTANCE_NAME`. Unset, empty or
    /// not a valid snap instance name: the usual `neurowatch_`.
    pub fn shm_name_prefix_for(snap_instance_name: Option<&str>) -> String {
        match snap_instance_name {
            Some(name) if is_snap_instance_name(name) => {
                format!("snap.{name}.{SHM_NAME_PREFIX}")
            }
            _ => SHM_NAME_PREFIX.to_string(),
        }
    }

    /// A snap name (2 to 40 of `a-z`, `0-9` and `-`, at least one letter, no
    /// hyphen at either end or twice in a row), optionally followed by `_` and
    /// an instance key (1 to 10 of `a-z` and `0-9`).
    pub fn is_snap_instance_name(value: &str) -> bool {
        let (name, key) = match value.split_once('_') {
            Some((name, key)) => (name, Some(key)),
            None => (value, None),
        };
        let name_ok = (2..=40).contains(&name.len())
            && name
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
            && name.bytes().any(|b| b.is_ascii_lowercase())
            && !name.starts_with('-')
            && !name.ends_with('-')
            && !name.contains("--");
        let key_ok = key.is_none_or(|key| {
            (1..=10).contains(&key.len())
                && key
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
        });
        name_ok && key_ok
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn ring_names_outside_a_snap_are_unchanged() {
            assert_eq!(shm_name_prefix_for(None), "neurowatch_");
            assert_eq!(shm_name_prefix_for(Some("")), "neurowatch_");
        }

        #[test]
        fn ring_names_in_a_snap_use_the_snap_namespace() {
            assert_eq!(
                shm_name_prefix_for(Some("neurowatch")),
                "snap.neurowatch.neurowatch_"
            );
            assert_eq!(
                shm_name_prefix_for(Some("neurowatch_test1")),
                "snap.neurowatch_test1.neurowatch_"
            );
        }

        #[test]
        fn a_malformed_snap_instance_name_falls_back_to_the_usual_names() {
            for bad in [
                "NeuroWatch",
                "../x",
                "a/b",
                "n",
                "-nw",
                "nw-",
                "nw--x",
                "123",
                "nw_",
                "nw_a_b",
                "nw_abcdefghijk",
                "nw.x",
                "nw x",
            ] {
                assert_eq!(shm_name_prefix_for(Some(bad)), "neurowatch_", "{bad}");
            }
            assert_eq!(shm_name_prefix_for(Some(&"a".repeat(41))), "neurowatch_");
            assert!(is_snap_instance_name(&"a".repeat(40)));
        }

        /// The desktop app's reader checks the same cases
        /// (`tests/ui/test_shm_ring_names.py`).
        #[test]
        fn ring_names_match_the_shared_fixture() {
            let fixture: serde_json::Value = serde_json::from_str(include_str!(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/../../tests/fixtures/shm_ring_names.json"
            )))
            .expect("fixture");
            let cases = fixture["cases"].as_array().expect("cases");
            assert!(cases.len() >= 5);
            for case in cases {
                let input = case["snap_instance_name"].as_str();
                let prefix = case["prefix"].as_str().expect("prefix");
                assert_eq!(shm_name_prefix_for(input), prefix, "{case}");
            }
        }
    }
}
