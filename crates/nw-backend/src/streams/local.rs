//! USB cameras (local capture devices) on their shared connection.
//!
//! A USB camera gives raw pictures (or MJPEG), nothing a recording can keep
//! as it is. While the camera is recorded (given a recording folder, see
//! `StreamHubs::set_capture_recorded`) and this computer has a hardware
//! H.264 encoder, the camera's shared connection ([`super::source`]) encodes
//! its pictures once, as H.264, and every local reader of the camera reads
//! it there: the recorder, the desktop view (which decodes it again), native
//! overlays and snapshots. A USB camera can be read by one reader at a time,
//! so a second one opening the device itself would fail. A USB camera that
//! is not recorded is read from its device by its view, as before: no
//! encoder runs for it.
//!
//! The encoders are the privacy masks' ([`super::privacy::next_encoder`]):
//! hardware ones only, never a software H.264 encoder. Without one, the
//! camera is shown live on a pipeline of its own, as before, and its
//! recording fails with [`NO_ENCODER`]. When every installed encoder failed
//! on a camera, its device is given up until the recorder restarts: its
//! shared connection closes with [`NO_ENCODER`], the recording says so, and
//! the desktop view reads the device itself again.

use std::collections::HashSet;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use gstreamer::prelude::*;
use nw_core::camera::CameraConfig;

use crate::pipeline::capture::capture_device;

/// Why a USB camera is not recorded on a computer without a usable encoder.
pub const NO_ENCODER: &str = "Recording a USB camera needs a hardware H.264 encoder (VA-API, \
     NVENC, Quick Sync, Media Foundation or V4L2) and none works on this computer: \
     the camera is shown live but not recorded";

/// The element right before the encoder; the pictures leaving it are counted.
pub(super) const ENCODE_POINT: &str = "hub_encode_in";

/// Devices whose every encoder failed, by camera address.
fn given_up_devices() -> &'static Mutex<HashSet<String>> {
    static DEVICES: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();
    DEVICES.get_or_init(Mutex::default)
}

/// Whether `camera` is a USB camera whose video its shared connection would
/// encode. A camera with privacy masks is not (masks are refused on such a
/// source; its connection gives nothing).
pub fn is_device(camera: &CameraConfig) -> bool {
    !camera.is_masked() && capture_device(&camera.url).is_some()
}

/// Whether every encoder failed on the USB camera at `url`.
pub fn given_up(url: &str) -> bool {
    super::lock(given_up_devices()).contains(url)
}

/// Read the USB camera at `url` on a pipeline of its own from now on.
pub(crate) fn give_up(url: &str) {
    super::lock(given_up_devices()).insert(url.to_owned());
}

/// Whether a hardware H.264 encoder is installed here.
pub fn hardware_encoder_installed() -> bool {
    gstreamer::init().is_ok()
        && super::privacy::next_encoder(|name| gstreamer::ElementFactory::find(name).is_some(), &[])
            .is_some()
}

/// [`encodes`], with whether an encoder is installed asked of `installed`.
pub(super) fn encodes_with(camera: &CameraConfig, installed: impl FnOnce() -> bool) -> bool {
    is_device(camera)
        && crate::pipeline::capture::check(&camera.url).is_ok()
        && !given_up(&camera.url)
        && installed()
}

/// Whether `camera` is a USB camera its shared connection encodes: the
/// device can be read on this system, was not given up, and a hardware
/// encoder is installed.
pub fn encodes(camera: &CameraConfig) -> bool {
    encodes_with(camera, hardware_encoder_installed)
}

/// Why a USB camera's recording cannot run: the device cannot be read on
/// this system, else [`NO_ENCODER`]. `None` for any other camera.
pub fn unrecordable(camera: &CameraConfig) -> Option<String> {
    let device = capture_device(&camera.url)?;
    Some(
        device
            .check()
            .err()
            .unwrap_or_else(|| NO_ENCODER.to_owned()),
    )
}

/// The pipeline after a USB camera's source, up to the hub's video appsink:
/// raw pictures pass `decodebin` as they are (MJPEG or H.264 from the device
/// is decoded), a leaky queue keeps a slow encoder from holding up the
/// device, then `encoder` ([`super::privacy::encoder_chain`]).
pub(super) fn video_tail(encoder: &str, video_sink: &str) -> String {
    format!(
        "decodebin ! queue max-size-buffers=3 max-size-bytes=0 max-size-time=0 leaky=downstream ! \
         videoconvert name={ENCODE_POINT} ! {encoder} ! appsink name={video_sink}"
    )
}

/// Count every picture that leaves `pad` (into the encoder).
pub(super) fn count_pictures(pad: &gstreamer::Pad, pictures: Arc<AtomicU64>) {
    pad.add_probe(gstreamer::PadProbeType::BUFFER, move |_, _| {
        pictures.fetch_add(1, Ordering::Relaxed);
        gstreamer::PadProbeReturn::Ok
    });
}

/// Stand-ins for a USB camera and an encoder, for tests on a computer that
/// has neither.
#[cfg(test)]
pub(crate) mod testing {
    use nw_core::camera::CameraConfig;

    fn installed(name: &str) -> bool {
        gstreamer::init().is_ok() && gstreamer::ElementFactory::find(name).is_some()
    }

    /// A USB camera with a device address of its own (no device is there:
    /// its connection reads a stand-in, see [`stand_ins`]).
    pub(crate) fn camera() -> CameraConfig {
        CameraConfig::new(
            "USB",
            format!("/dev/video-nw-test-{}", uuid::Uuid::new_v4().simple()),
        )
    }

    /// An encoder for the connection in place of a hardware one: `x264enc`
    /// where installed, else `vp8enc` (tests only: the product never uses a
    /// software encoder). `None` without either.
    pub(crate) fn encoder_chain() -> Option<&'static str> {
        if installed("x264enc") && installed("h264parse") {
            Some(
                "x264enc speed-preset=ultrafast tune=zerolatency key-int-max=25 name=hub_mask_enc \
                 ! h264parse config-interval=-1",
            )
        } else if installed("vp8enc") {
            Some("vp8enc deadline=1 keyframe-max-dist=25 name=hub_mask_enc")
        } else {
            None
        }
    }

    /// Live white pictures, 320 x 240 at 25 a second, in the forms USB
    /// cameras send: raw YUY2 and NV12, MJPEG, and H.264 (each where this
    /// computer can make it).
    pub(crate) fn stand_ins() -> Vec<(&'static str, String)> {
        let pictures = |format: &str| {
            format!(
                "videotestsrc is-live=true pattern=white ! \
                 video/x-raw,{format}width=320,height=240,framerate=25/1"
            )
        };
        let mut found = vec![
            ("YUY2", pictures("format=YUY2,")),
            ("NV12", pictures("format=NV12,")),
        ];
        if installed("jpegenc") && installed("jpegdec") {
            found.push(("MJPEG", format!("{} ! jpegenc", pictures(""))));
        }
        if installed("x264enc") && installed("h264parse") {
            found.push((
                "H.264",
                format!(
                    "{} ! x264enc speed-preset=ultrafast tune=zerolatency key-int-max=25 ! \
                     video/x-h264,stream-format=byte-stream",
                    pictures("format=I420,")
                ),
            ));
        }
        found
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn device(url: &str) -> CameraConfig {
        CameraConfig::new("USB", url)
    }

    #[test]
    fn only_unmasked_usb_cameras_are_encoded_here() {
        assert!(is_device(&device("/dev/video0")));
        assert!(is_device(&device(
            &crate::pipeline::capture::tests::mf_address()
        )));
        for other in [
            "rtsp://cam/main",
            "rtsps://cam/main",
            "http://cam/mjpeg",
            "/videos/a.mkv",
        ] {
            assert!(!is_device(&device(other)), "{other}");
        }
        let mut masked = device("/dev/video0");
        masked.privacy_masks = vec![nw_core::privacy::PrivacyMask::rect(0.0, 0.0, 0.5, 0.5)];
        assert!(!is_device(&masked));
    }

    #[test]
    fn a_usb_camera_is_encoded_only_with_an_encoder_and_until_given_up() {
        let url = format!("/dev/video-nw-test-{}", uuid::Uuid::new_v4().simple());
        let camera = device(&url);
        assert!(encodes_with(&camera, || true));
        assert!(!encodes_with(&camera, || false), "no hardware encoder");
        assert!(!encodes_with(&device("rtsp://cam/main"), || true));
        // A Windows camera elsewhere cannot be read at all.
        let windows = device(&crate::pipeline::capture::tests::mf_address());
        assert_eq!(encodes_with(&windows, || true), cfg!(windows));
        give_up(&url);
        assert!(given_up(&url));
        assert!(!encodes_with(&camera, || true), "given up");
        assert!(!given_up("/dev/video-nw-test-other"));
    }

    #[test]
    fn a_usb_camera_says_why_it_is_not_recorded() {
        assert_eq!(
            unrecordable(&device("/dev/video0")).as_deref(),
            Some(NO_ENCODER)
        );
        let windows = unrecordable(&device(&crate::pipeline::capture::tests::mf_address()));
        if cfg!(windows) {
            assert_eq!(windows.as_deref(), Some(NO_ENCODER));
        } else {
            assert_eq!(
                windows.as_deref(),
                Some(crate::pipeline::capture::WINDOWS_ONLY)
            );
        }
        assert_eq!(unrecordable(&device("rtsp://cam/main")), None);
    }

    /// Without an encoder that works, a USB camera's connection gives
    /// nothing, closes saying why, and the camera is not encoded here again:
    /// its readers go back to reading the device themselves.
    #[test]
    fn a_usb_camera_without_a_working_encoder_is_given_up() {
        use crate::streams::{Delivery, Phase, StreamHubs, SubscriberPolicy};
        use std::time::{Duration, Instant};
        gstreamer::init().unwrap();
        if hardware_encoder_installed() {
            eprintln!("skipping: this computer has a hardware H.264 encoder");
            return;
        }
        let camera = testing::camera();
        let (_, stand_in) = testing::stand_ins().remove(0);
        let hubs = StreamHubs::default().with_capture_source(&stand_in);
        assert!(!hubs.encodes_capture(&camera), "no encoder: not encoded");
        // A reader that subscribes anyway (it asked just before) is told.
        let subscription = hubs
            .subscribe(&camera, SubscriberPolicy::recorder(), None)
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        while subscription.state().phase != Phase::Closed {
            assert!(Instant::now() < deadline, "the connection closes");
            std::thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(subscription.state().reason.as_deref(), Some(NO_ENCODER));
        let mut units = 0;
        while let Some(delivery) = subscription.recv(Duration::from_millis(200)) {
            units += usize::from(matches!(delivery, Delivery::Unit { .. }));
        }
        assert_eq!(units, 0, "nothing of the camera is shared");
        assert!(given_up(&camera.url));
        assert_eq!(hubs.open_count(), 0);
        hubs.shutdown();
    }

    #[test]
    fn the_usb_tail_decodes_what_it_must_and_encodes_to_the_hub_sink() {
        let tail = video_tail(
            &super::super::privacy::encoder_chain("mfh264enc"),
            "hub_video",
        );
        assert_eq!(
            tail,
            "decodebin ! queue max-size-buffers=3 max-size-bytes=0 max-size-time=0 leaky=downstream ! \
             videoconvert name=hub_encode_in ! mfh264enc name=hub_mask_enc ! \
             h264parse config-interval=-1 ! appsink name=hub_video"
        );
    }
}
