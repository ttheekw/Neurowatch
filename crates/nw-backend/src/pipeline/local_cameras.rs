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
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError};
use std::time::Duration;

use gstreamer::prelude::*;
use tokio::sync::watch;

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
    static LISTING: OnceLock<Listing> = OnceLock::new();
    let Some(api) = platform_api() else {
        return Ok(Vec::new());
    };
    let probe = move || {
        let entries = monitor_entries()?;
        Ok(local_cameras(
            &entries,
            api,
            &super::hwaccel::v4l2_decoders(),
        ))
    };
    LISTING
        .get_or_init(Listing::default)
        .list(probe, LIST_TIMEOUT)
        .await
}

/// What a finished probe found, shared by every call that waited for it.
type Outcome = Result<Vec<LocalCamera>, String>;

/// The running probe's result to come; `None` when no probe runs.
type Running = Arc<Mutex<Option<watch::Receiver<Option<Outcome>>>>>;

/// At most one listing at a time. A device monitor can hang (a camera driver
/// that does not answer) and a running thread cannot be stopped, so a call
/// that comes while one runs waits for that one instead of starting another;
/// once it ends, however late, the next call starts a fresh one.
///
/// The probe runs on a thread of its own, not on Tokio's blocking pool: the
/// runtime waits for its blocking threads when it shuts down, and a hung
/// probe would hold up the exit. A plain thread ends with the process.
#[derive(Default)]
struct Listing {
    running: Running,
}

impl Listing {
    /// The running probe's result, or a new probe's, if it comes within
    /// `timeout`. `probe` runs only if no probe is running.
    async fn list<F>(&self, probe: F, timeout: Duration) -> anyhow::Result<Vec<LocalCamera>>
    where
        F: FnOnce() -> anyhow::Result<Vec<LocalCamera>> + Send + 'static,
    {
        let mut result = {
            let mut running = lock(&self.running);
            match running.as_ref() {
                Some(result) => result.clone(),
                None => {
                    let result = start(probe, Arc::clone(&self.running))?;
                    *running = Some(result.clone());
                    result
                }
            }
        };
        let outcome = match tokio::time::timeout(timeout, result.wait_for(Option::is_some)).await {
            Ok(Ok(outcome)) => outcome.clone(),
            // The probe ended without a result (it panicked).
            Ok(Err(_)) => None,
            Err(_) => return Err(anyhow::anyhow!("Looking for USB cameras took too long")),
        };
        match outcome {
            Some(Ok(cameras)) => Ok(cameras),
            Some(Err(problem)) => Err(anyhow::anyhow!("{problem}")),
            None => Err(anyhow::anyhow!("Could not look for USB cameras")),
        }
    }

    #[cfg(test)]
    fn is_running(&self) -> bool {
        lock(&self.running).is_some()
    }
}

/// Start `probe` on its own thread; its result arrives on the receiver.
/// `running` is the caller's slot, locked by the caller now: the probe
/// clears it when it ends.
fn start<F>(probe: F, running: Running) -> anyhow::Result<watch::Receiver<Option<Outcome>>>
where
    F: FnOnce() -> anyhow::Result<Vec<LocalCamera>> + Send + 'static,
{
    let (sender, result) = watch::channel(None);
    std::thread::Builder::new()
        .name("usb-camera-list".into())
        .spawn(move || {
            // Made on the thread: if the thread cannot start, nothing here
            // touches the slot the caller holds locked.
            let mut finished = Finished {
                running,
                sender,
                outcome: None,
            };
            finished.outcome = Some(probe().map_err(|error| error.to_string()));
        })
        .map_err(|_| anyhow::anyhow!("Could not look for USB cameras"))?;
    Ok(result)
}

/// Ends a probe, also when it panicked: no probe runs any more, and the
/// calls waiting for it get its result (none after a panic).
struct Finished {
    running: Running,
    sender: watch::Sender<Option<Outcome>>,
    outcome: Option<Outcome>,
}

impl Drop for Finished {
    fn drop(&mut self) {
        // Cleared and sent under the lock: a call that saw this result and
        // asks again starts a new probe.
        let mut running = lock(&self.running);
        *running = None;
        if let Some(outcome) = self.outcome.take() {
            self.sender.send_replace(Some(outcome));
        }
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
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

    mod single_probe {
        use super::super::{Listing, LocalCamera};
        use super::camera;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::{mpsc, Arc};
        use std::time::{Duration, Instant};

        /// A call's limit in these tests.
        const SHORT: Duration = Duration::from_millis(100);
        /// Long enough for any probe here that is not held.
        const LONG: Duration = Duration::from_secs(10);
        const TOO_LONG: &str = "Looking for USB cameras took too long";

        type Probe = Box<dyn FnOnce() -> anyhow::Result<Vec<LocalCamera>> + Send>;

        fn found() -> Vec<LocalCamera> {
            vec![camera("HD Webcam", "/dev/video0", "v4l2")]
        }

        /// `then`, counted in `starts` when it runs.
        fn counted(
            starts: &Arc<AtomicUsize>,
            then: impl FnOnce() -> anyhow::Result<Vec<LocalCamera>> + Send + 'static,
        ) -> Probe {
            let starts = Arc::clone(starts);
            Box::new(move || {
                starts.fetch_add(1, Ordering::SeqCst);
                then()
            })
        }

        /// A probe that hangs until the returned sender sends or is dropped,
        /// then lists `found()`.
        fn held(starts: &Arc<AtomicUsize>) -> (mpsc::Sender<()>, Probe) {
            let (release, gate) = mpsc::channel::<()>();
            let probe = counted(starts, move || {
                let _ = gate.recv();
                Ok(found())
            });
            (release, probe)
        }

        /// A probe that must never run.
        fn unused(starts: &Arc<AtomicUsize>) -> Probe {
            counted(starts, || {
                Ok(vec![camera("Second probe", "/dev/video7", "v4l2")])
            })
        }

        async fn until_ended(listing: &Listing) {
            let deadline = Instant::now() + LONG;
            while listing.is_running() {
                assert!(Instant::now() < deadline, "the probe did not end");
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        }

        fn problem(result: anyhow::Result<Vec<LocalCamera>>) -> String {
            match result {
                Ok(cameras) => panic!("expected an error, got {cameras:?}"),
                Err(error) => error.to_string(),
            }
        }

        #[tokio::test]
        async fn a_hung_probe_takes_too_long() {
            let listing = Listing::default();
            let starts = Arc::new(AtomicUsize::new(0));
            let (release, probe) = held(&starts);
            let began = Instant::now();
            assert_eq!(problem(listing.list(probe, SHORT).await), TOO_LONG);
            assert!(began.elapsed() >= SHORT);
            assert!(listing.is_running());
            drop(release);
            until_ended(&listing).await;
        }

        #[tokio::test]
        async fn calls_while_a_probe_hangs_start_no_other_probe() {
            let listing = Listing::default();
            let starts = Arc::new(AtomicUsize::new(0));
            let (release, probe) = held(&starts);
            assert_eq!(problem(listing.list(probe, SHORT).await), TOO_LONG);
            // One after the other, each after the last one gave up.
            for _ in 0..3 {
                assert_eq!(
                    problem(listing.list(unused(&starts), SHORT).await),
                    TOO_LONG
                );
            }
            // At the same time.
            let (a, b, c) = tokio::join!(
                listing.list(unused(&starts), SHORT),
                listing.list(unused(&starts), SHORT),
                listing.list(unused(&starts), SHORT),
            );
            for result in [a, b, c] {
                assert_eq!(problem(result), TOO_LONG);
            }
            assert_eq!(starts.load(Ordering::SeqCst), 1);
            assert!(listing.is_running());

            // Once it ends, the next call probes again.
            drop(release);
            until_ended(&listing).await;
            let fresh = counted(&starts, || {
                Ok(vec![camera("Plugged in", "/dev/video2", "v4l2")])
            });
            assert_eq!(
                listing.list(fresh, SHORT).await.unwrap(),
                [camera("Plugged in", "/dev/video2", "v4l2")]
            );
            assert_eq!(starts.load(Ordering::SeqCst), 2);
            assert!(!listing.is_running());
        }

        #[tokio::test]
        async fn a_call_while_a_late_probe_runs_gets_its_result() {
            let listing = Listing::default();
            let starts = Arc::new(AtomicUsize::new(0));
            let (release, probe) = held(&starts);
            assert_eq!(problem(listing.list(probe, SHORT).await), TOO_LONG);
            let (late, ()) = tokio::join!(listing.list(unused(&starts), LONG), async {
                tokio::time::sleep(SHORT).await;
                release.send(()).unwrap();
            });
            assert_eq!(late.unwrap(), found());
            assert_eq!(starts.load(Ordering::SeqCst), 1);
        }

        #[tokio::test]
        async fn calls_at_the_same_time_share_one_probe() {
            let listing = Listing::default();
            let starts = Arc::new(AtomicUsize::new(0));
            let (release, probe) = held(&starts);
            let (a, b, c, ()) = tokio::join!(
                listing.list(probe, LONG),
                listing.list(unused(&starts), LONG),
                listing.list(unused(&starts), LONG),
                async {
                    tokio::time::sleep(SHORT).await;
                    release.send(()).unwrap();
                },
            );
            for result in [a, b, c] {
                assert_eq!(result.unwrap(), found());
            }
            assert_eq!(starts.load(Ordering::SeqCst), 1);
            assert!(!listing.is_running());
        }

        #[tokio::test]
        async fn a_probe_lists_and_a_failed_one_is_tried_again() {
            let listing = Listing::default();
            let starts = Arc::new(AtomicUsize::new(0));
            let ok = counted(&starts, || Ok(found()));
            assert_eq!(listing.list(ok, LONG).await.unwrap(), found());

            let failing = counted(&starts, || {
                Err(anyhow::anyhow!("Could not look for USB cameras"))
            });
            assert_eq!(
                problem(listing.list(failing, LONG).await),
                "Could not look for USB cameras"
            );

            let again = counted(&starts, || Ok(found()));
            assert_eq!(listing.list(again, LONG).await.unwrap(), found());
            assert_eq!(starts.load(Ordering::SeqCst), 3);
        }

        #[tokio::test]
        async fn a_probe_that_panics_is_an_error_and_is_tried_again() {
            let listing = Listing::default();
            let starts = Arc::new(AtomicUsize::new(0));
            let panics = counted(&starts, || panic!("the device monitor panicked"));
            assert_eq!(
                problem(listing.list(panics, LONG).await),
                "Could not look for USB cameras"
            );
            until_ended(&listing).await;
            let again = counted(&starts, || Ok(found()));
            assert_eq!(listing.list(again, LONG).await.unwrap(), found());
            assert_eq!(starts.load(Ordering::SeqCst), 2);
        }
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
