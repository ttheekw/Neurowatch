//! Local capture devices (USB cameras): which camera addresses name one, and
//! the GStreamer source element that reads it.
//!
//! - Linux (V4L2): the device node itself, `/dev/videoN`.
//! - Windows (Media Foundation): `mfvideo:` followed by the device path the
//!   system gives the camera, verbatim, e.g.
//!   `mfvideo:\\?\usb#vid_046d&pid_0825&mi_00#6&1a2b3c4d&0&0000#{e5323777-f976-4f5b-9b55-b94699c46e44}\global`.
//!
//! Neither form contains `://`, so the credential, host and cloud portal
//! checks treat both as local, not network, addresses.
//!
//! Every place that turns a camera address into a GStreamer source asks
//! [`capture_device`] before it falls back to RTSP or a file.

use super::builder::gst_quote;

/// The prefix of a Windows USB camera address.
pub const MEDIA_FOUNDATION_PREFIX: &str = "mfvideo:";
const V4L2_PREFIX: &str = "/dev/video";

/// Every Media Foundation device path starts with this (a Win32 device
/// namespace path).
const DEVICE_NAMESPACE: &str = r"\\?\";
/// Longer than any device path Windows gives a camera.
const MAX_DEVICE_PATH_BYTES: usize = 1024;

/// What [`CaptureDevice::check`] says for a Windows camera address on any
/// other system.
pub const WINDOWS_ONLY: &str = "This USB camera address (Media Foundation) works only on Windows";

/// A camera address that names a local capture device.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CaptureDevice<'a> {
    /// The whole address (`/dev/video...`), passed to `v4l2src` as it is.
    V4l2(&'a str),
    /// The device path after `mfvideo:`, not yet validated.
    MediaFoundation(&'a str),
}

/// The capture device `url` names, by its prefix only; `None` for any other
/// address (network streams, files).
pub fn capture_device(url: &str) -> Option<CaptureDevice<'_>> {
    if url.starts_with(V4L2_PREFIX) {
        Some(CaptureDevice::V4l2(url))
    } else {
        url.strip_prefix(MEDIA_FOUNDATION_PREFIX)
            .map(CaptureDevice::MediaFoundation)
    }
}

/// The camera address of a Media Foundation device path, or why the path
/// cannot be one.
pub fn media_foundation_address(path: &str) -> Result<String, String> {
    media_foundation_path(path).map(|path| format!("{MEDIA_FOUNDATION_PREFIX}{path}"))
}

/// `path` if it looks like a Media Foundation device path: it starts with
/// `\\?\`, is at most 1024 bytes, and holds no control character and no
/// `"`. Any other character (`#`, `&`, `{`, spaces) is kept, and quoted in
/// the pipeline.
fn media_foundation_path(path: &str) -> Result<&str, String> {
    if !path.starts_with(DEVICE_NAMESPACE) {
        return Err(format!(
            "A USB camera address must be {MEDIA_FOUNDATION_PREFIX} followed by a device path starting with {DEVICE_NAMESPACE}"
        ));
    }
    if path.len() > MAX_DEVICE_PATH_BYTES {
        return Err("The USB camera's device path is too long".to_owned());
    }
    if path.chars().any(|c| c.is_control() || c == '"') {
        return Err("The USB camera's device path holds a character it cannot have".to_owned());
    }
    Ok(path)
}

impl CaptureDevice<'_> {
    /// The source element reading the device: `v4l2src device="..."` or
    /// `mfvideosrc device-path="..."`, the value quoted with
    /// [`gst_quote`].
    pub fn source_element(&self) -> String {
        match self {
            Self::V4l2(device) => format!("v4l2src device=\"{}\"", gst_quote(device)),
            Self::MediaFoundation(path) => {
                format!("mfvideosrc device-path=\"{}\"", gst_quote(path))
            }
        }
    }

    /// Whether the device can be opened here: always for V4L2 (opening it
    /// says), for Media Foundation only on Windows and with a valid path.
    pub fn check(&self) -> Result<(), String> {
        match self {
            Self::V4l2(_) => Ok(()),
            Self::MediaFoundation(path) => {
                media_foundation_path(path)?;
                if cfg!(windows) {
                    Ok(())
                } else {
                    Err(WINDOWS_ONLY.to_owned())
                }
            }
        }
    }

    /// Whether two addresses name the same device. Windows gives the same
    /// device path in either case, so Media Foundation paths compare
    /// ignoring ASCII case.
    pub fn same_device(&self, other: &CaptureDevice<'_>) -> bool {
        match (self, other) {
            (Self::V4l2(a), CaptureDevice::V4l2(b)) => a == b,
            (Self::MediaFoundation(a), CaptureDevice::MediaFoundation(b)) => {
                a.eq_ignore_ascii_case(b)
            }
            _ => false,
        }
    }
}

/// [`CaptureDevice::check`] for `url`; `Ok` for an address that is not a
/// capture device.
pub fn check(url: &str) -> Result<(), String> {
    capture_device(url).map_or(Ok(()), |device| device.check())
}

#[cfg(test)]
pub(crate) mod tests {
    use super::{
        capture_device, check, media_foundation_address, CaptureDevice, MEDIA_FOUNDATION_PREFIX,
        WINDOWS_ONLY,
    };

    /// A Media Foundation device path as Windows gives it.
    pub(crate) const MF_PATH: &str = r"\\?\usb#vid_046d&pid_0825&mi_00#6&1a2b3c4d&0&0000#{e5323777-f976-4f5b-9b55-b94699c46e44}\global";

    pub(crate) fn mf_address() -> String {
        format!("{MEDIA_FOUNDATION_PREFIX}{MF_PATH}")
    }

    #[test]
    fn addresses_are_classified_by_prefix() {
        assert_eq!(
            capture_device("/dev/video0"),
            Some(CaptureDevice::V4l2("/dev/video0"))
        );
        assert_eq!(
            capture_device("/dev/video-x"),
            Some(CaptureDevice::V4l2("/dev/video-x"))
        );
        assert_eq!(
            capture_device(&mf_address()),
            Some(CaptureDevice::MediaFoundation(MF_PATH))
        );
        for other in [
            "rtsp://cam/main",
            "rtmp://cam/live",
            "http://cam/mjpeg",
            r"C:\clips\a.mp4",
            "/tmp/clip.mp4",
            "mfvideo",
            "MFVIDEO:\\\\?\\usb#x",
            " mfvideo:\\\\?\\usb#x",
            "",
        ] {
            assert_eq!(capture_device(other), None, "{other}");
        }
    }

    #[test]
    fn a_device_path_is_validated() {
        assert_eq!(media_foundation_address(MF_PATH), Ok(mf_address()));
        assert_eq!(
            media_foundation_address(r"\\?\usb#with space\global"),
            Ok(r"mfvideo:\\?\usb#with space\global".to_owned())
        );
        let too_long = format!(r"\\?\{}", "a".repeat(1021));
        assert_eq!(too_long.len(), 1025);
        for bad in [
            "",
            r"usb#vid_046d\global",
            r"C:\clips\a.mp4",
            r#"\\?\usb#x" ! filesink location="/tmp/nw"#,
            "\\\\?\\usb#x\n",
            "\\\\?\\usb#x\u{7}",
            too_long.as_str(),
        ] {
            assert!(media_foundation_address(bad).is_err(), "{bad:?}");
        }
        assert!(media_foundation_address(&too_long[..1024]).is_ok());
    }

    #[test]
    fn a_device_path_round_trips_through_its_address() {
        let address = media_foundation_address(MF_PATH).unwrap();
        assert_eq!(address.strip_prefix(MEDIA_FOUNDATION_PREFIX), Some(MF_PATH));
        assert_eq!(
            capture_device(&address),
            Some(CaptureDevice::MediaFoundation(MF_PATH))
        );
    }

    #[test]
    fn source_elements_quote_the_device() {
        assert_eq!(
            CaptureDevice::V4l2("/dev/video0").source_element(),
            "v4l2src device=\"/dev/video0\""
        );
        assert_eq!(
            CaptureDevice::V4l2("/dev/video0\"x").source_element(),
            "v4l2src device=\"/dev/video0\\\"x\""
        );
        assert_eq!(
            CaptureDevice::MediaFoundation(MF_PATH).source_element(),
            r#"mfvideosrc device-path="\\\\?\\usb#vid_046d&pid_0825&mi_00#6&1a2b3c4d&0&0000#{e5323777-f976-4f5b-9b55-b94699c46e44}\\global""#
        );
        assert_eq!(
            CaptureDevice::MediaFoundation(r#"\\?\a" ! b"#).source_element(),
            r#"mfvideosrc device-path="\\\\?\\a\" ! b""#
        );
    }

    #[test]
    fn the_same_device_ignores_case_only_for_media_foundation() {
        let upper = MF_PATH.to_ascii_uppercase();
        assert!(CaptureDevice::MediaFoundation(MF_PATH)
            .same_device(&CaptureDevice::MediaFoundation(&upper)));
        assert!(!CaptureDevice::MediaFoundation(MF_PATH)
            .same_device(&CaptureDevice::MediaFoundation(r"\\?\usb#other\global")));
        assert!(CaptureDevice::V4l2("/dev/video0").same_device(&CaptureDevice::V4l2("/dev/video0")));
        assert!(
            !CaptureDevice::V4l2("/dev/video0").same_device(&CaptureDevice::V4l2("/dev/VIDEO0"))
        );
        assert!(!CaptureDevice::V4l2("/dev/video0")
            .same_device(&CaptureDevice::MediaFoundation("/dev/video0")));
    }

    #[test]
    fn a_windows_camera_works_only_on_windows() {
        assert_eq!(check("/dev/video0"), Ok(()));
        assert_eq!(check("rtsp://cam/main"), Ok(()));
        assert_eq!(check("/tmp/clip.mp4"), Ok(()));
        assert!(check("mfvideo:not-a-device-path").is_err());
        assert!(check(r#"mfvideo:\\?\usb#x"y"#).is_err());
        if cfg!(windows) {
            assert_eq!(check(&mf_address()), Ok(()));
        } else {
            assert_eq!(check(&mf_address()), Err(WINDOWS_ONLY.to_owned()));
        }
    }
}
