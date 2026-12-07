//! The USB cameras plugged into this computer, for the Camera dialog to
//! offer: GStreamer's device monitor lists them, and each becomes the
//! address the backend reads it by ([`super::capture`]).
//!
//! - Linux: V4L2 devices, as `/dev/videoN`. Hardware video decoders, which
//!   are also `/dev/videoN`, are left out.
//! - Windows: Media Foundation devices, as `mfvideo:<device path>`. The same
//!   camera listed by another provider (Kernel Streaming, DirectShow) is left
//!   out, so each camera appears once.
//! - Anywhere else: none.

use std::path::PathBuf;
use std::time::Duration;

use gstreamer::prelude::*;

use super::capture::{capture_device, media_foundation_address};

/// How long a listing may take before it is given up.
const LIST_TIMEOUT: Duration = Duration::from_secs(5);
/// The name of a device the system gives none.
const UNNAMED: &str = "USB camera";

/// The capture API whose devices this system's cameras are read with.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CaptureApi {
    V4l2,
    MediaFoundation,
}

impl CaptureApi {
    /// The device monitor's `device.api` for this API.
    fn id(self) -> &'static str {
        match self {
            Self::V4l2 => "v4l2",
            Self::MediaFoundation => "mediafoundation",
        }
    }
}

/// The capture API of this system, if it has one NeuroWatch reads.
pub fn platform_api() -> Option<CaptureApi> {
    if cfg!(target_os = "linux") {
        Some(CaptureApi::V4l2)
    } else if cfg!(windows) {
        Some(CaptureApi::MediaFoundation)
    } else {
        None
    }
}

/// One device as the monitor lists it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeviceEntry {
    pub name: String,
    /// `device.api`: `v4l2`, `mediafoundation`, `ksvideo`, `pipewire`, ...
    pub api: Option<String>,
    /// The device's path (`device.path`, or `api.v4l2.path`).
    pub path: Option<String>,
}

/// A USB camera that can be added.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct LocalCamera {
    pub name: String,
    /// The camera address to save.
    pub url: String,
    pub api: &'static str,
}

/// The cameras among `entries` that `api` reads, each once, named so no
/// two read the same. `decoder_nodes`: V4L2 devices that are video
/// decoders, not cameras.
pub fn local_cameras(
    entries: &[DeviceEntry],
    api: CaptureApi,
    decoder_nodes: &[PathBuf],
) -> Vec<LocalCamera> {
    let mut cameras: Vec<LocalCamera> = Vec::new();
    for entry in entries {
        if entry.api.as_deref() != Some(api.id()) {
            continue;
        }
        let Some(path) = entry.path.as_deref() else {
            continue;
        };
        let url = match api {
            CaptureApi::V4l2 => {
                if !path.starts_with("/dev/video")
                    || decoder_nodes.iter().any(|node| node.as_os_str() == path)
                {
                    continue;
                }
                path.to_owned()
            }
            CaptureApi::MediaFoundation => match media_foundation_address(path) {
                Ok(url) => url,
                Err(_) => continue,
            },
        };
        let Some(device) = capture_device(&url) else {
            continue;
        };
        let listed = cameras.iter().any(|camera| {
            capture_device(&camera.url).is_some_and(|other| other.same_device(&device))
        });
        if listed {
            continue;
        }
        let base = match entry.name.trim() {
            "" => UNNAMED,
            name => name,
        };
        let mut name = base.to_owned();
        let mut n = 1;
        while cameras.iter().any(|camera| camera.name == name) {
            n += 1;
            name = format!("{base} ({n})");
        }
        cameras.push(LocalCamera {
            name,
            url,
            api: api.id(),
        });
    }
    cameras
}

/// Every video source the device monitor lists, from every provider.
fn monitor_entries() -> anyhow::Result<Vec<DeviceEntry>> {
    gstreamer::init()?;
    let monitor = gstreamer::DeviceMonitor::new();
    monitor.add_filter(Some("Video/Source"), None);
    // Otherwise a provider that wraps another (PipeWire over V4L2) hides
    // the devices it wraps.
    monitor.set_show_all_devices(true);
    monitor
        .start()
        .map_err(|_| anyhow::anyhow!("Could not look for USB cameras"))?;
    let entries = monitor
        .devices()
        .iter()
        .map(|device| {
            let properties = device.properties();
            let text = |key: &str| {
                properties
                    .as_ref()
                    .and_then(|p| p.get::<String>(key).ok())
                    .filter(|value| !value.is_empty())
            };
            DeviceEntry {
                name: device.display_name().to_string(),
                api: text("device.api"),
                path: text("device.path").or_else(|| text("api.v4l2.path")),
            }
        })
        .collect();
    monitor.stop();
    Ok(entries)
}

/// The USB cameras plugged into this computer; none on a system without a
/// capture API NeuroWatch reads.
pub async fn list_local_cameras() -> anyhow::Result<Vec<LocalCamera>> {
    let Some(api) = platform_api() else {
        return Ok(Vec::new());
    };
    let listing = tokio::task::spawn_blocking(move || {
        let entries = monitor_entries()?;
        Ok(local_cameras(
            &entries,
            api,
            &super::hwaccel::v4l2_decoders(),
        ))
    });
    match tokio::time::timeout(LIST_TIMEOUT, listing).await {
        Ok(joined) => joined.map_err(|_| anyhow::anyhow!("Could not look for USB cameras"))?,
        Err(_) => Err(anyhow::anyhow!("Looking for USB cameras took too long")),
    }
}

#[cfg(test)]
mod tests {
    use super::{local_cameras, CaptureApi, DeviceEntry, LocalCamera};
    use crate::pipeline::capture::tests::{mf_address, MF_PATH};
    use std::path::PathBuf;

    fn entry(name: &str, api: &str, path: &str) -> DeviceEntry {
        DeviceEntry {
            name: name.to_owned(),
            api: Some(api.to_owned()),
            path: Some(path.to_owned()),
        }
    }

    fn camera(name: &str, url: &str, api: &'static str) -> LocalCamera {
        LocalCamera {
            name: name.to_owned(),
            url: url.to_owned(),
            api,
        }
    }

    #[test]
    fn linux_lists_v4l2_cameras_and_not_decoders_or_wrappers() {
        let entries = [
            entry("HD Webcam", "v4l2", "/dev/video0"),
            entry("bcm2835-codec-decode", "v4l2", "/dev/video10"),
            entry("Not a device node", "v4l2", "/dev/media0"),
            // The same camera again, through PipeWire and libcamera.
            entry("HD Webcam", "pipewire", "/dev/video0"),
            entry("HD Webcam", "libcamera", "/dev/video0"),
            entry("HD Webcam", "v4l2", "/dev/video0"),
            DeviceEntry {
                name: "No path".to_owned(),
                api: Some("v4l2".to_owned()),
                path: None,
            },
            entry("HD Webcam", "v4l2", "/dev/video2"),
        ];
        assert_eq!(
            local_cameras(&entries, CaptureApi::V4l2, &[PathBuf::from("/dev/video10")]),
            [
                camera("HD Webcam", "/dev/video0", "v4l2"),
                camera("HD Webcam (2)", "/dev/video2", "v4l2"),
            ]
        );
    }

    #[test]
    fn windows_lists_each_media_foundation_camera_once() {
        let upper = MF_PATH.to_ascii_uppercase();
        let entries = [
            entry("Logitech Webcam", "mediafoundation", MF_PATH),
            // The same camera from the other providers, and in other case.
            entry("Logitech Webcam", "ksvideo", MF_PATH),
            entry("Logitech Webcam", "directshow", MF_PATH),
            entry("Logitech Webcam", "mediafoundation", &upper),
            // Not a device path.
            entry("Odd", "mediafoundation", "usb#x"),
            entry("Odd", "mediafoundation", "\\\\?\\usb#x\"y"),
            entry("  ", "mediafoundation", r"\\?\usb#second\global"),
            entry("", "mediafoundation", r"\\?\usb#third\global"),
        ];
        assert_eq!(
            local_cameras(&entries, CaptureApi::MediaFoundation, &[]),
            [
                camera("Logitech Webcam", &mf_address(), "mediafoundation"),
                camera(
                    "USB camera",
                    r"mfvideo:\\?\usb#second\global",
                    "mediafoundation"
                ),
                camera(
                    "USB camera (2)",
                    r"mfvideo:\\?\usb#third\global",
                    "mediafoundation"
                ),
            ]
        );
    }

    #[test]
    fn another_systems_devices_are_not_listed() {
        let entries = [
            entry("Logitech Webcam", "mediafoundation", MF_PATH),
            entry("HD Webcam", "v4l2", "/dev/video0"),
        ];
        assert_eq!(
            local_cameras(&entries[..1], CaptureApi::V4l2, &[]),
            Vec::<LocalCamera>::new()
        );
        assert_eq!(
            local_cameras(&entries[1..], CaptureApi::MediaFoundation, &[]),
            Vec::<LocalCamera>::new()
        );
    }

    /// The real monitor, on whatever this machine has: a list (often empty
    /// on a server or in a container), never a hang.
    #[tokio::test]
    async fn the_listing_answers() {
        let cameras = super::list_local_cameras().await;
        if let Ok(cameras) = cameras {
            for camera in cameras {
                assert!(
                    crate::pipeline::capture::capture_device(&camera.url).is_some(),
                    "{camera:?}"
                );
            }
        }
    }
}
