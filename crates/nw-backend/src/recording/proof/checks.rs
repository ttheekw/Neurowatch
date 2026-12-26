//! The proof's checks beyond schedules and recordings: the recording drives,
//! recent alert deliveries, camera clocks and whether a recording opens.
//!
//! Each one is bounded: a drive or file that does not answer within
//! [`FILE_TIMEOUT`] counts as not answering (its thread finishes on its own;
//! the same path is not asked again meanwhile), a camera clock within
//! [`CLOCK_TIMEOUT`], at most [`CLOCK_CONCURRENCY`] cameras at once. Nothing
//! is written; recording files are opened read-only, their first bytes read.

use std::collections::{BTreeSet, HashMap};
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::Duration;

use super::{
    AlertDeliveryProof, AlertHealth, ClockCheck, DriveProof, DriveState, PlaybackCheck,
    PlaybackStatus, StorageProof, CLOCK_DRIFT_WARN_SECS,
};
use crate::alerts::{AlertChannel, Delivery};

/// Below this much free space a drive is low (as the recorder's own
/// "Recording drive almost full" event says it).
pub const LOW_SPACE_BYTES: u64 = 2 * 1024 * 1024 * 1024;
/// At or above this share used, a drive is low.
pub const LOW_USED_PERCENT: u64 = 98;
/// The longest a drive's free space or a file's first bytes are waited for.
pub const FILE_TIMEOUT: Duration = Duration::from_secs(3);
/// The longest one camera's clock is waited for.
pub const CLOCK_TIMEOUT: Duration = Duration::from_secs(2);
/// Cameras asked for their clock at once.
pub const CLOCK_CONCURRENCY: usize = 4;
const EBML_HEADER: [u8; 4] = [0x1A, 0x45, 0xDF, 0xA3];

/// A recording location as the recorder last saw it: its path, why it is
/// missing (the storage guard's cached reason), its space at the last check.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DriveSnapshot {
    pub path: PathBuf,
    pub missing: Option<String>,
    pub space: Option<(u64, u64)>,
    /// How full the recorder keeps its drives (percent): cleaning up at 98%
    /// is not a drive running low.
    pub kept_at_percent: u64,
}

/// Paths whose bounded work is still running (never asked twice at once).
static WAITING: Mutex<BTreeSet<String>> = Mutex::new(BTreeSet::new());

/// `work` on its own thread, waited for at most `timeout`; `None` when it
/// did not finish in time (or the same `key` is still being worked on).
pub fn bounded<T: Send + 'static>(
    key: &str,
    timeout: Duration,
    work: impl FnOnce() -> T + Send + 'static,
) -> Option<T> {
    let lock = || WAITING.lock().unwrap_or_else(|p| p.into_inner());
    if !lock().insert(key.to_owned()) {
        return None;
    }
    let (done, answer) = std::sync::mpsc::channel();
    let owned = key.to_owned();
    let spawned = std::thread::Builder::new()
        .name("proof-check".into())
        .spawn(move || {
            let result = work();
            WAITING
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .remove(&owned);
            let _ = done.send(result);
        });
    if spawned.is_err() {
        lock().remove(key);
        return None;
    }
    answer.recv_timeout(timeout).ok()
}

/// A drive's free space, read off-thread within [`FILE_TIMEOUT`].
pub fn read_space(path: &Path) -> Option<(u64, u64)> {
    let text = path.to_string_lossy().into_owned();
    let key = format!("space:{text}");
    bounded(&key, FILE_TIMEOUT, move || {
        crate::storage_drives::space(&text)
    })
    .flatten()
}

fn is_low(total: u64, free: u64, kept_at_percent: u64) -> bool {
    let used_percent = total.saturating_sub(free).saturating_mul(100) / total.max(1);
    free < LOW_SPACE_BYTES || used_percent >= LOW_USED_PERCENT.max(kept_at_percent + 1)
}

/// The drives' states, their space from the last check or else from
/// `read_space` (drives that are there only), with the storage problem
/// events counted (`errors`).
pub fn storage(
    drives: &[DriveSnapshot],
    errors: Option<u64>,
    read_space: impl Fn(&Path) -> Option<(u64, u64)>,
) -> StorageProof {
    let proofs: Vec<DriveProof> = drives
        .iter()
        .map(|drive| {
            let path = drive.path.to_string_lossy().into_owned();
            if let Some(reason) = &drive.missing {
                return DriveProof {
                    path,
                    state: DriveState::Missing,
                    total_bytes: None,
                    free_bytes: None,
                    reason: Some(reason.clone()),
                };
            }
            let space = drive.space.or_else(|| read_space(&drive.path));
            let state = match space {
                Some((total, free)) if is_low(total, free, drive.kept_at_percent) => {
                    DriveState::Low
                }
                Some(_) => DriveState::Ok,
                None => DriveState::Unknown,
            };
            DriveProof {
                path,
                state,
                total_bytes: space.map(|(total, _)| total),
                free_bytes: space.map(|(_, free)| free),
                reason: None,
            }
        })
        .collect();
    let rank = |state: DriveState| match state {
        DriveState::Ok => 0,
        DriveState::Unknown => 1,
        DriveState::Low => 2,
        DriveState::Missing => 3,
    };
    let state = proofs
        .iter()
        .map(|drive| drive.state)
        .max_by_key(|state| rank(*state))
        .unwrap_or(DriveState::Unknown);
    // The drive that runs out first: the least free space.
    let tightest = proofs
        .iter()
        .filter_map(|drive| Some((drive.free_bytes?, drive.total_bytes?)))
        .min_by_key(|(free, _)| *free);
    StorageProof {
        state,
        drives: proofs,
        free_bytes: tightest.map(|(free, _)| free),
        total_bytes: tightest.map(|(_, total)| total),
        error_events_24h: errors,
    }
}

/// How alert delivery went since `since_ms`: `history` newest first (as
/// `alerts.history` keeps it), `channels` as configured.
pub fn alert_delivery(
    channels: &[AlertChannel],
    history: &[Delivery],
    since_ms: i64,
) -> AlertDeliveryProof {
    let enabled: Vec<&AlertChannel> = channels.iter().filter(|c| c.enabled).collect();
    let recent: Vec<&Delivery> = history.iter().filter(|d| d.at_ms >= since_ms).collect();
    let recent_ok = recent.iter().filter(|d| d.ok).count();
    let recent_failed = recent.len() - recent_ok;
    // A channel whose latest delivery failed is failing until one goes out.
    let failing = enabled.iter().any(|channel| {
        history
            .iter()
            .find(|d| d.channel_id == channel.id)
            .is_some_and(|latest| !latest.ok && latest.at_ms >= since_ms)
    });
    let last_error = recent.iter().find(|d| !d.ok).map(|d| {
        format!(
            "{}: {}",
            d.channel_name,
            d.error.as_deref().unwrap_or("not delivered")
        )
    });
    let state = if enabled.is_empty() {
        AlertHealth::NoChannels
    } else if failing {
        AlertHealth::Failing
    } else if recent_ok > 0 {
        AlertHealth::Healthy
    } else {
        AlertHealth::Quiet
    };
    AlertDeliveryProof {
        state,
        channels: enabled.len(),
        recent_ok,
        recent_failed,
        last_error,
    }
}

/// A camera clock check: `offset_secs` from the camera's answer.
pub fn clock_check(offset_secs: Option<i64>, note: Option<&str>) -> ClockCheck {
    ClockCheck {
        offset_secs,
        note: note.map(str::to_owned),
        drifting: offset_secs.is_some_and(|offset| offset.abs() > CLOCK_DRIFT_WARN_SECS),
    }
}

/// Camera UTC minus recorder UTC, in whole seconds: the camera said
/// `device` between `sent` and `received` (taken as the middle of the two).
pub fn clock_offset(
    device: time::OffsetDateTime,
    sent: time::OffsetDateTime,
    received: time::OffsetDateTime,
) -> i64 {
    let middle = sent + (received - sent) / 2_i32;
    ((device - middle).whole_milliseconds() as f64 / 1000.0).round() as i64
}

/// Ask the ONVIF device service at `device_url` for its clock (no password:
/// `GetSystemDateAndTime` is open to all, so a camera's login is never
/// tried), within [`CLOCK_TIMEOUT`].
pub async fn camera_clock(device_url: &str) -> ClockCheck {
    use crate::discovery::onvif::{parse_device_time, CallOptions, SoapClient};
    let Ok(client) = SoapClient::new() else {
        return clock_check(None, Some("could not ask"));
    };
    let options = CallOptions {
        timeout: Some(CLOCK_TIMEOUT),
        ..CallOptions::default()
    };
    let sent = time::OffsetDateTime::now_utc();
    let reply = tokio::time::timeout(
        CLOCK_TIMEOUT,
        client.call_with(device_url, "<tds:GetSystemDateAndTime/>", None, &options),
    )
    .await;
    let received = time::OffsetDateTime::now_utc();
    match reply {
        Ok(Ok(reply)) => match parse_device_time(&reply) {
            Some(device) => clock_check(Some(clock_offset(device, sent, received)), None),
            None => clock_check(None, Some("the camera did not say its time")),
        },
        Ok(Err(crate::discovery::onvif::OnvifError::Unauthorized)) => {
            clock_check(None, Some("the camera keeps its time private"))
        }
        Ok(Err(_)) | Err(_) => clock_check(None, Some("no answer")),
    }
}

/// Every camera's clock (`cameras`: id and ONVIF device service, if any),
/// [`CLOCK_CONCURRENCY`] at a time.
pub async fn camera_clocks(cameras: Vec<(String, Option<String>)>) -> HashMap<String, ClockCheck> {
    use futures_util::StreamExt as _;
    futures_util::stream::iter(cameras)
        .map(|(id, url)| async move {
            let check = match url {
                Some(url) => camera_clock(&url).await,
                None => clock_check(None, Some("no ONVIF service")),
            };
            (id, check)
        })
        .buffer_unordered(CLOCK_CONCURRENCY)
        .collect()
        .await
}

/// Whether the recording at `path` opens: there, not empty, a Matroska file
/// whose header and timing read (`recording::mkv_timing`). Read-only; only
/// its first bytes are read.
pub fn verify_file(path: &Path) -> PlaybackStatus {
    let metadata = match std::fs::metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return PlaybackStatus::Missing
        }
        Err(_) => return PlaybackStatus::Unreadable,
    };
    if metadata.len() == 0 {
        return PlaybackStatus::Empty;
    }
    let mut header = [0_u8; 4];
    let read = std::fs::File::open(path).and_then(|mut file| file.read_exact(&mut header));
    if read.is_err() || header != EBML_HEADER {
        return PlaybackStatus::Unreadable;
    }
    match crate::recording::mkv_timing::read(path) {
        Some(_) => PlaybackStatus::Verified,
        None => PlaybackStatus::Unreadable,
    }
}

/// [`verify_file`] on its own thread within [`FILE_TIMEOUT`].
pub fn verify_bounded(path: &str) -> PlaybackStatus {
    let owned = PathBuf::from(path);
    bounded(&format!("file:{path}"), FILE_TIMEOUT, move || {
        verify_file(&owned)
    })
    .unwrap_or(PlaybackStatus::TimedOut)
}

/// Every camera's latest recording checked, one after another. A drive that
/// did not answer once is not asked again (`drives`: the recording
/// locations): each further file would wait as long and leave a thread behind.
pub fn playback_checks(
    latest: Vec<(String, Option<super::index::LatestSegment>)>,
    drives: &[PathBuf],
    cancelled: impl Fn() -> bool,
    verify: impl Fn(&str) -> PlaybackStatus,
) -> HashMap<String, PlaybackCheck> {
    let mut silent: Vec<&PathBuf> = Vec::new();
    let mut checks = HashMap::new();
    for (id, segment) in latest {
        if cancelled() {
            break;
        }
        let drive = segment.as_ref().and_then(|segment| {
            drives
                .iter()
                .filter(|drive| Path::new(&segment.path).starts_with(drive))
                .max_by_key(|drive| drive.as_os_str().len())
        });
        let skip = drive.is_some_and(|drive| silent.contains(&drive));
        let check = playback_check(segment.as_ref(), |path| {
            if skip {
                PlaybackStatus::TimedOut
            } else {
                verify(path)
            }
        });
        if let (PlaybackStatus::TimedOut, Some(drive), false) = (check.status, drive, skip) {
            silent.push(drive);
        }
        checks.insert(id, check);
    }
    checks
}

/// The playback check of a camera's latest recording, if it has one.
pub fn playback_check(
    latest: Option<&super::index::LatestSegment>,
    verify: impl Fn(&str) -> PlaybackStatus,
) -> PlaybackCheck {
    match latest {
        None => PlaybackCheck {
            status: PlaybackStatus::NoRecentFile,
            path: None,
            start_ts: None,
            end_ts: None,
            size_bytes: None,
        },
        Some(segment) => PlaybackCheck {
            status: verify(&segment.path),
            path: Some(segment.path.clone()),
            start_ts: Some(segment.start_ts),
            end_ts: Some(segment.end_ts),
            size_bytes: segment.size_bytes,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::alerts::ChannelTarget;

    const GIB: u64 = 1024 * 1024 * 1024;

    #[test]
    fn a_drive_that_does_not_answer_is_asked_once() {
        let segment = |path: &str| {
            Some(crate::recording::proof::index::LatestSegment {
                path: path.into(),
                start_ts: 1,
                end_ts: 2,
                size_bytes: None,
            })
        };
        let latest = vec![
            ("a".to_owned(), segment("/slow/a.mkv")),
            ("b".to_owned(), segment("/slow/b.mkv")),
            ("c".to_owned(), segment("/fast/c.mkv")),
        ];
        let asked = std::cell::RefCell::new(Vec::new());
        let checks = playback_checks(
            latest.clone(),
            &["/slow".into(), "/fast".into()],
            || false,
            |path| {
                asked.borrow_mut().push(path.to_owned());
                if path.starts_with("/slow") {
                    PlaybackStatus::TimedOut
                } else {
                    PlaybackStatus::Verified
                }
            },
        );
        assert_eq!(*asked.borrow(), ["/slow/a.mkv", "/fast/c.mkv"]);
        assert_eq!(checks["b"].status, PlaybackStatus::TimedOut);
        assert_eq!(checks["c"].status, PlaybackStatus::Verified);
        let stopped = playback_checks(latest, &[], || true, |_| PlaybackStatus::Verified);
        assert!(stopped.is_empty());
    }

    #[test]
    fn a_drive_kept_nearly_full_on_purpose_is_not_low() {
        assert!(is_low(1000 * GIB, 15 * GIB, 90));
        assert!(!is_low(1000 * GIB, 15 * GIB, 98));
        assert!(is_low(1000 * GIB, GIB, 98), "hardly any room is low anyway");
    }

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("nw-proof-{name}-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn a_finished_recording_opens_and_broken_ones_do_not() {
        let dir = scratch("playback");
        let good = dir.join("good.mkv");
        std::fs::write(
            &good,
            crate::recording::mkv_timing::testing::recorded_segment(&[0, 1000, 2000], Some(40)),
        )
        .unwrap();
        assert_eq!(verify_file(&good), PlaybackStatus::Verified);
        assert_eq!(
            verify_bounded(&good.to_string_lossy()),
            PlaybackStatus::Verified
        );
        assert_eq!(verify_file(&dir.join("gone.mkv")), PlaybackStatus::Missing);
        let empty = dir.join("empty.mkv");
        std::fs::write(&empty, b"").unwrap();
        assert_eq!(verify_file(&empty), PlaybackStatus::Empty);
        let corrupt = dir.join("corrupt.mkv");
        std::fs::write(&corrupt, b"this is not a video file at all").unwrap();
        assert_eq!(verify_file(&corrupt), PlaybackStatus::Unreadable);
        // A Matroska header with nothing after it.
        let cut = dir.join("cut.mkv");
        std::fs::write(&cut, [0x1A, 0x45, 0xDF, 0xA3, 0x80]).unwrap();
        assert_eq!(verify_file(&cut), PlaybackStatus::Unreadable);
        // The check reports what it opened.
        let segment = crate::recording::proof::index::LatestSegment {
            path: good.to_string_lossy().into_owned(),
            start_ts: 1_000,
            end_ts: 61_000,
            size_bytes: Some(10),
        };
        let check = playback_check(Some(&segment), verify_bounded);
        assert_eq!(check.status, PlaybackStatus::Verified);
        assert_eq!((check.start_ts, check.end_ts), (Some(1_000), Some(61_000)));
        assert_eq!(
            playback_check(None, verify_bounded).status,
            PlaybackStatus::NoRecentFile
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn work_that_does_not_finish_in_time_is_not_waited_for() {
        let (release, wait) = std::sync::mpsc::channel::<()>();
        let key = format!("slow:{}", uuid::Uuid::new_v4());
        let slow = bounded(&key, Duration::from_millis(50), move || {
            let _ = wait.recv();
            1
        });
        assert_eq!(slow, None);
        // Still running: not started again.
        assert_eq!(bounded(&key, Duration::from_millis(50), || 2), None);
        release.send(()).unwrap();
        let mut answered = None;
        for _ in 0..100 {
            answered = bounded(&key, Duration::from_millis(200), || 3);
            if answered.is_some() {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(answered, Some(3));
    }

    fn drive(path: &str, missing: Option<&str>, space: Option<(u64, u64)>) -> DriveSnapshot {
        DriveSnapshot {
            path: PathBuf::from(path),
            missing: missing.map(str::to_owned),
            space,
            kept_at_percent: 90,
        }
    }

    #[test]
    fn drives_are_ok_low_missing_or_unknown() {
        let ok = storage(
            &[drive("/rec", None, Some((1000 * GIB, 400 * GIB)))],
            Some(0),
            |_| None,
        );
        assert_eq!(ok.state, DriveState::Ok);
        assert_eq!(ok.free_bytes, Some(400 * GIB));
        assert_eq!(ok.error_events_24h, Some(0));
        // Space not known from the last check: read now.
        let read = storage(&[drive("/rec", None, None)], None, |_| {
            Some((100 * GIB, GIB))
        });
        assert_eq!(read.state, DriveState::Low);
        assert_eq!(read.drives[0].free_bytes, Some(GIB));
        // 98 % full on a big drive is low too.
        let full = storage(
            &[drive("/rec", None, Some((10_000 * GIB, 150 * GIB)))],
            None,
            |_| None,
        );
        assert_eq!(full.state, DriveState::Low);
        // The worst drive decides; the one with least room is reported.
        let mixed = storage(
            &[
                drive("/a", None, Some((1000 * GIB, 500 * GIB))),
                drive("/b", None, Some((1000 * GIB, 200 * GIB))),
                drive("/nas", Some("/nas is not mounted"), None),
            ],
            Some(3),
            |_| None,
        );
        assert_eq!(mixed.state, DriveState::Missing);
        assert_eq!(mixed.free_bytes, Some(200 * GIB));
        assert_eq!(
            mixed.drives[2].reason.as_deref(),
            Some("/nas is not mounted")
        );
        let unknown = storage(&[drive("/rec", None, None)], None, |_| None);
        assert_eq!(unknown.state, DriveState::Unknown);
        assert_eq!(storage(&[], None, |_| None).state, DriveState::Unknown);
    }

    fn channel(id: &str, enabled: bool) -> AlertChannel {
        AlertChannel {
            id: id.into(),
            name: id.to_uppercase(),
            enabled,
            attach_picture: false,
            attach_clip: false,
            target: ChannelTarget::Desktop,
        }
    }

    fn delivery(channel: &str, at_ms: i64, ok: bool) -> Delivery {
        Delivery {
            at_ms,
            channel_id: channel.into(),
            channel_name: channel.to_uppercase(),
            kind: "ntfy",
            rule: None,
            title: "Motion".into(),
            ok,
            error: (!ok).then(|| "HTTP 500".to_owned()),
            test: false,
        }
    }

    #[test]
    fn alert_delivery_is_summed_up() {
        let since = 1_000;
        assert_eq!(
            alert_delivery(&[], &[], since).state,
            AlertHealth::NoChannels
        );
        assert_eq!(
            alert_delivery(&[channel("off", false)], &[], since).state,
            AlertHealth::NoChannels
        );
        let channels = [channel("phone", true), channel("desk", true)];
        assert_eq!(
            alert_delivery(&channels, &[], since).state,
            AlertHealth::Quiet
        );
        // Newest first: the phone failed once, then worked again.
        let history = [
            delivery("phone", 5_000, true),
            delivery("phone", 4_000, false),
            delivery("desk", 3_000, true),
            delivery("desk", 500, false),
        ];
        let healthy = alert_delivery(&channels, &history, since);
        assert_eq!(healthy.state, AlertHealth::Healthy);
        assert_eq!((healthy.recent_ok, healthy.recent_failed), (2, 1));
        assert_eq!(healthy.channels, 2);
        assert_eq!(healthy.last_error.as_deref(), Some("PHONE: HTTP 500"));
        // The latest delivery on a channel failed: failing.
        let history = [
            delivery("desk", 6_000, false),
            delivery("phone", 5_000, true),
        ];
        let failing = alert_delivery(&channels, &history, since);
        assert_eq!(failing.state, AlertHealth::Failing);
        assert_eq!(failing.recent_failed, 1);
    }

    #[test]
    fn clock_offsets_are_whole_seconds_from_the_middle_of_the_request() {
        let at = |s: i64| time::OffsetDateTime::from_unix_timestamp(s).unwrap();
        let sent = at(1_000);
        let received = sent + time::Duration::milliseconds(800);
        assert_eq!(clock_offset(at(1_192), sent, received), 192);
        assert_eq!(clock_offset(at(1_000), sent, received), 0);
        assert_eq!(clock_offset(at(955), sent, received), -45);
        assert!(clock_check(Some(192), None).drifting);
        assert!(!clock_check(Some(-60), None).drifting);
        assert!(clock_check(Some(-61), None).drifting);
        let unknown = clock_check(None, Some("no answer"));
        assert!(!unknown.drifting && unknown.note.as_deref() == Some("no answer"));
    }

    /// A camera's ONVIF service answering with its clock three minutes
    /// ahead; one that does not answer; one without ONVIF.
    #[tokio::test]
    async fn camera_clocks_are_asked_without_a_password() {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let ahead = time::OffsetDateTime::now_utc() + time::Duration::seconds(180);
        let server = tokio::spawn(async move {
            for _ in 0..2 {
                let Ok((mut socket, _)) = listener.accept().await else {
                    return;
                };
                let mut request = vec![0_u8; 16 * 1024];
                let read = socket.read(&mut request).await.unwrap_or(0);
                let text = String::from_utf8_lossy(&request[..read]).to_string();
                assert!(text.contains("GetSystemDateAndTime"), "{text}");
                assert!(!text.contains("UsernameToken"), "no password is sent");
                let body = format!(
                    "<?xml version=\"1.0\"?><s:Envelope xmlns:s=\"http://www.w3.org/2003/05/soap-envelope\"><s:Body>\
                     <GetSystemDateAndTimeResponse><SystemDateAndTime><UTCDateTime>\
                     <Time><Hour>{}</Hour><Minute>{}</Minute><Second>{}</Second></Time>\
                     <Date><Year>{}</Year><Month>{}</Month><Day>{}</Day></Date>\
                     </UTCDateTime></SystemDateAndTime></GetSystemDateAndTimeResponse></s:Body></s:Envelope>",
                    ahead.hour(),
                    ahead.minute(),
                    ahead.second(),
                    ahead.year(),
                    u8::from(ahead.month()),
                    ahead.day()
                );
                let reply = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/soap+xml\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = socket.write_all(reply.as_bytes()).await;
            }
        });
        // A port nothing answers on.
        let closed = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let closed_port = closed.local_addr().unwrap().port();
        drop(closed);
        let started = std::time::Instant::now();
        let clocks = camera_clocks(vec![
            (
                "gate".into(),
                Some(format!("http://127.0.0.1:{port}/onvif/device_service")),
            ),
            (
                "dead".into(),
                Some(format!(
                    "http://127.0.0.1:{closed_port}/onvif/device_service"
                )),
            ),
            ("usb".into(), None),
        ])
        .await;
        assert!(started.elapsed() < Duration::from_secs(10));
        let gate = &clocks["gate"];
        let offset = gate.offset_secs.unwrap();
        assert!((178..=182).contains(&offset), "{offset}");
        assert!(gate.drifting);
        assert_eq!(clocks["dead"].offset_secs, None);
        assert_eq!(clocks["dead"].note.as_deref(), Some("no answer"));
        assert_eq!(clocks["usb"].note.as_deref(), Some("no ONVIF service"));
        server.abort();
    }
}
