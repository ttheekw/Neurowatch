//! Trust in `rtsps://` cameras' TLS certificates.
//!
//! GStreamer's `rtspsrc` checks a camera's certificate against the system's
//! certificate authorities. Almost every IP camera presents a self-signed one,
//! which failed that check on every connection. Now:
//!
//! - A certificate the system's authorities vouch for is accepted as before
//!   (`rtspsrc` asks nothing then), pinned or not.
//! - Any other certificate is trusted on first use: the first connection to a
//!   camera with no pin accepts it and pins the SHA-256 of its DER encoding
//!   ([`fingerprint`]), saved with the camera (`CameraConfig::tls`).
//! - Later connections accept only that certificate. Another one is refused
//!   before anything is sent over the connection (no username or password),
//!   the pin is kept, and the connection fails with [`CERTIFICATE_CHANGED`];
//!   the refused fingerprint is kept for the camera's settings to show
//!   ([`status`]) and accept ([`accept_rejected`]).
//! - A camera set to skip the check accepts any certificate and pins none.
//!
//! Every `rtspsrc` connecting over TLS (recording, live view, sub streams, the
//! talk back channel, probes and connection tests) is guarded by [`guard`],
//! which `pipeline::builder::build` calls for every pipeline it parses; plain
//! `rtsp://` sources are left as they were. The decision is made when the
//! certificate arrives, on a GStreamer thread, from one process-wide table of
//! cameras ([`sync`]) under one lock: two connections of a camera with no pin
//! cannot pin different certificates (the first pins, the second is checked
//! against that pin). A connection is matched to cameras by address: the
//! cameras whose stream URL it is, else the cameras at the same host and port
//! (one TLS server, one certificate). When several match, the strictest
//! setting wins: the check is skipped only if every one of them skips it, and
//! the certificate must be the one each of them pinned. An address no camera
//! uses (a connection test before the camera is added) is accepted as a first
//! use, pinning nothing; but a source that belonged to a camera when it was
//! made (a camera's own pipeline) is refused once no camera uses its address
//! any more (the camera was removed or moved, or the server redirected it).
//!
//! New pins reach the config file through `AppState::save_certificate_pins`,
//! the recorder's usual atomic config save, within a second.

use std::collections::HashMap;
use std::sync::{Mutex, MutexGuard, OnceLock};

use gstreamer::glib;
use gstreamer::prelude::*;
use nw_core::camera::{CameraConfig, CameraId};
use sha2::{Digest, Sha256};

/// The error a connection fails with when the camera presented a certificate
/// other than the one pinned. Its start, [`CERTIFICATE_CHANGED`], is what
/// [`certificate_changed`] looks for in a failure's reason.
pub const CERTIFICATE_CHANGED_MESSAGE: &str = "The camera's certificate changed since it was \
first trusted. This can mean the camera was reset or replaced, or that someone is intercepting \
the connection. Review and accept the new certificate in camera settings if you expect this \
change.";

/// The first sentence of [`CERTIFICATE_CHANGED_MESSAGE`], without its period.
pub const CERTIFICATE_CHANGED: &str = "The camera's certificate changed since it was first trusted";

/// Whether a connection failed because the camera's certificate is not the
/// one pinned (the error [`guard`] posts).
pub fn certificate_changed(reason: &str) -> bool {
    reason.contains(CERTIFICATE_CHANGED)
}

/// SHA-256 of a certificate's DER encoding, as colon-separated uppercase hex
/// (`AB:CD:…`, 95 characters): the form saved and shown.
pub fn fingerprint(der: &[u8]) -> String {
    format_hex(&Sha256::digest(der))
}

fn format_hex(bytes: &[u8]) -> String {
    bytes
        .iter()
        .map(|byte| format!("{byte:02X}"))
        .collect::<Vec<_>>()
        .join(":")
}

/// A SHA-256 fingerprint typed or sent in any usual form (any case, with or
/// without colons or spaces) in the form [`fingerprint`] gives; `None` if it is
/// not 32 bytes of hex.
pub fn normalize_fingerprint(text: &str) -> Option<String> {
    let digits: String = text
        .chars()
        .filter(|c| !matches!(c, ':' | ' ' | '-'))
        .collect();
    if digits.len() != 64 || !digits.chars().all(|c| c.is_ascii_hexdigit()) {
        return None;
    }
    let bytes: Option<Vec<u8>> = (0..32)
        .map(|i| u8::from_str_radix(digits.get(i * 2..i * 2 + 2)?, 16).ok())
        .collect();
    bytes.map(|bytes| format_hex(&bytes))
}

fn same_fingerprint(a: &str, b: &str) -> bool {
    match (normalize_fingerprint(a), normalize_fingerprint(b)) {
        (Some(a), Some(b)) => a == b,
        _ => false,
    }
}

/// What to do with a certificate a camera presented.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Decision {
    /// Accept it; nothing changes.
    Accept,
    /// Accept it and pin this fingerprint (first use).
    Pin(String),
    /// Refuse the connection; the pin stays.
    Reject { pinned: String, presented: String },
}

/// The decision for a certificate with fingerprint `presented`. `ca_valid`:
/// the system's certificate authorities vouch for it (then it is accepted, as
/// it always was, and nothing is pinned).
pub fn decide(ca_valid: bool, skip_check: bool, pinned: Option<&str>, presented: &str) -> Decision {
    if ca_valid || skip_check {
        return Decision::Accept;
    }
    match pinned {
        None => Decision::Pin(presented.to_owned()),
        Some(pinned) if same_fingerprint(pinned, presented) => Decision::Accept,
        Some(pinned) => Decision::Reject {
            pinned: pinned.to_owned(),
            presented: presented.to_owned(),
        },
    }
}

/// A camera's certificate trust as the recorder holds it now.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize)]
pub struct CertificateStatus {
    /// The pinned fingerprint, including one pinned and not yet saved.
    pub pinned_sha256: Option<String>,
    /// The fingerprint of the certificate last refused because it is not the
    /// pinned one; cleared when a connection is accepted, or the pin reset or
    /// replaced.
    pub rejected_sha256: Option<String>,
    pub skip_check: bool,
}

#[derive(Debug, Default)]
struct Entry {
    /// Stream URLs without credentials ([`normalized`]).
    urls: Vec<String>,
    endpoints: Vec<(String, u16)>,
    skip_check: bool,
    pinned: Option<String>,
    /// Pinned on first use, not yet in the config file.
    unsaved: bool,
    rejected: Option<String>,
}

#[derive(Default)]
struct Registry {
    cameras: HashMap<CameraId, Entry>,
}

impl Registry {
    /// The cameras a connection to `location` belongs to: those with this
    /// stream URL, else those at this host and port; sorted by id.
    fn matching(&self, location: &str) -> Vec<CameraId> {
        let (Some(url), Some(endpoint)) = (normalized(location), endpoint(location)) else {
            return Vec::new();
        };
        let pick = |matches: &dyn Fn(&Entry) -> bool| {
            let mut ids: Vec<CameraId> = self
                .cameras
                .iter()
                .filter(|(_, entry)| matches(entry))
                .map(|(id, _)| id.clone())
                .collect();
            ids.sort();
            ids
        };
        let by_url = pick(&|entry| entry.urls.contains(&url));
        if by_url.is_empty() {
            pick(&|entry| entry.endpoints.contains(&endpoint))
        } else {
            by_url
        }
    }
}

fn registry() -> MutexGuard<'static, Registry> {
    static REGISTRY: OnceLock<Mutex<Registry>> = OnceLock::new();
    REGISTRY
        .get_or_init(Mutex::default)
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Host and port of a camera URL, the port defaulting by scheme. A host name
/// is lowercase and an IP address in its usual form, so one address written
/// two ways is one endpoint. `rtspsrc`'s TLS variants of the scheme
/// (`rtspsu`, `rtspst`, `rtspsh`) count as `rtsps`.
pub fn endpoint(url: &str) -> Option<(String, u16)> {
    let (scheme, rest) = url.split_once("://")?;
    let url = if scheme.to_ascii_lowercase().starts_with("rtsps") {
        format!("rtsps://{rest}")
    } else {
        url.to_owned()
    };
    crate::pipeline::supervisor::source_endpoint(&url).map(|(host, port)| {
        let host = host.to_ascii_lowercase();
        let host = host
            .parse::<std::net::IpAddr>()
            .map_or(host, |ip| ip.to_string());
        (host, port)
    })
}

/// Whether `location` connects over TLS (`rtsps://` and its variants).
pub(crate) fn uses_tls(location: &str) -> bool {
    location
        .trim_start()
        .split_once("://")
        .is_some_and(|(scheme, _)| scheme.to_ascii_lowercase().starts_with("rtsps"))
}

/// `url` without credentials, scheme and host lowercase, port explicit.
fn normalized(url: &str) -> Option<String> {
    let (scheme, rest) = url.split_once("://")?;
    let (host, port) = endpoint(url)?;
    let path_at = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let tail = rest.get(path_at..).unwrap_or_default();
    let host = if host.contains(':') {
        format!("[{host}]")
    } else {
        host
    };
    Some(format!(
        "{}://{host}:{port}{tail}",
        scheme.to_ascii_lowercase()
    ))
}

/// Take a camera's settings into the table (added, or its config changed). A
/// pin the camera's config does not carry yet is kept until it is saved,
/// unless the camera moved to another address since it was pinned.
pub fn sync(camera: &CameraConfig) {
    let urls: Vec<String> = std::iter::once(camera.url.as_str())
        .chain(camera.sub_url.as_deref())
        .chain(camera.streams.iter().map(|stream| stream.url.as_str()))
        .filter(|url| !url.is_empty())
        .map(String::from)
        .collect();
    let mut endpoints: Vec<(String, u16)> = urls.iter().filter_map(|url| endpoint(url)).collect();
    endpoints.sort();
    endpoints.dedup();
    let mut table = registry();
    let entry = table.cameras.entry(camera.id.clone()).or_default();
    if entry.unsaved && entry.endpoints != endpoints {
        // Pinned at the old address: not this camera's certificate now.
        entry.pinned = None;
        entry.unsaved = false;
    }
    entry.endpoints = endpoints;
    entry.urls = urls.iter().filter_map(|url| normalized(url)).collect();
    entry.skip_check = camera.tls.skip_check;
    match &camera.tls.pinned_sha256 {
        Some(pinned) => {
            entry.pinned = Some(pinned.clone());
            entry.unsaved = false;
        }
        None if !entry.unsaved => entry.pinned = None,
        None => {}
    }
    if entry.skip_check {
        entry.rejected = None;
    }
}

/// [`sync`] every camera.
pub fn sync_all<'a>(cameras: impl IntoIterator<Item = &'a CameraConfig>) {
    for camera in cameras {
        sync(camera);
    }
}

/// Drop a removed camera.
pub fn forget(camera_id: &str) {
    registry().cameras.remove(camera_id);
}

pub fn status(camera_id: &str) -> CertificateStatus {
    registry()
        .cameras
        .get(camera_id)
        .map(|entry| CertificateStatus {
            pinned_sha256: entry.pinned.clone(),
            rejected_sha256: entry.rejected.clone(),
            skip_check: entry.skip_check,
        })
        .unwrap_or_default()
}

/// Forget the camera's pin: its next connection pins the certificate it
/// presents. The caller clears the pin in the config too.
pub fn reset(camera_id: &str) {
    if let Some(entry) = registry().cameras.get_mut(camera_id) {
        entry.pinned = None;
        entry.unsaved = false;
        entry.rejected = None;
    }
}

/// Pin `sha256` (normalized) for the camera if it is the certificate the
/// camera was last refused for ([`CertificateStatus::rejected_sha256`]), in
/// one step with that check; `false` (nothing changed) otherwise. The caller
/// saves it.
pub fn accept_rejected(camera_id: &str, sha256: &str) -> bool {
    let mut table = registry();
    let Some(entry) = table.cameras.get_mut(camera_id) else {
        return false;
    };
    if entry.rejected.as_deref() != Some(sha256) {
        return false;
    }
    entry.pinned = Some(sha256.to_owned());
    entry.unsaved = false;
    entry.rejected = None;
    true
}

/// Pins made on first use and not yet saved, by camera.
pub fn unsaved_pins() -> Vec<(CameraId, String)> {
    registry()
        .cameras
        .iter()
        .filter(|(_, entry)| entry.unsaved)
        .filter_map(|(id, entry)| Some((id.clone(), entry.pinned.clone()?)))
        .collect()
}

/// These pins are in the config file now (unless one was reset or replaced
/// since [`unsaved_pins`] read it).
pub fn mark_saved(pins: &[(CameraId, String)]) {
    let mut table = registry();
    for (id, pinned) in pins {
        if let Some(entry) = table.cameras.get_mut(id) {
            if entry.pinned.as_deref() == Some(pinned.as_str()) {
                entry.unsaved = false;
            }
        }
    }
}

/// The outcome for one presented certificate.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Verdict {
    Accept,
    /// Not the certificate a camera pinned: the camera shows the change.
    Reject {
        camera_id: CameraId,
        pinned: String,
        presented: String,
    },
    /// No camera to decide for, and the connection is not a test: a camera's
    /// source whose address no camera uses any more, or one not understood.
    Refuse,
}

/// Decide on the certificate (`der`) a connection to `location` presented,
/// which the system's authorities did not vouch for, and record what changes:
/// a first pin, or the refused fingerprint. `camera_source`: the source
/// belonged to a camera when it was made (not a connection test).
pub fn verdict(location: &str, der: &[u8], camera_source: bool) -> Verdict {
    let presented = fingerprint(der);
    if endpoint(location).is_none() {
        tracing::warn!(sha256 = %presented, "Camera certificate refused: the address is not understood");
        return Verdict::Refuse;
    }
    let mut table = registry();
    let ids = table.matching(location);
    if ids.is_empty() {
        if camera_source {
            tracing::warn!(
                sha256 = %presented,
                "Camera certificate refused: no camera uses this address any more"
            );
            return Verdict::Refuse;
        }
        tracing::info!(
            sha256 = %presented,
            "Camera certificate accepted: no camera uses this address yet (connection test)"
        );
        return Verdict::Accept;
    }
    // Every camera at this address that checks certificates must accept it.
    let checked: Vec<CameraId> = ids
        .into_iter()
        .filter(|id| table.cameras.get(id).is_some_and(|entry| !entry.skip_check))
        .collect();
    let mut refused = None;
    for id in &checked {
        let Some(entry) = table.cameras.get_mut(id) else {
            continue;
        };
        if let Decision::Reject { pinned, presented } =
            decide(false, false, entry.pinned.as_deref(), &presented)
        {
            entry.rejected = Some(presented.clone());
            refused.get_or_insert(Verdict::Reject {
                camera_id: id.clone(),
                pinned,
                presented,
            });
        }
    }
    if let Some(refused) = refused {
        if let Verdict::Reject {
            camera_id,
            pinned,
            presented,
        } = &refused
        {
            tracing::warn!(
                cam_id = %camera_id,
                pinned = %pinned,
                presented = %presented,
                "Camera certificate refused: it is not the one pinned"
            );
        }
        return refused;
    }
    for id in &checked {
        let Some(entry) = table.cameras.get_mut(id) else {
            continue;
        };
        entry.rejected = None;
        if entry.pinned.is_none() {
            tracing::info!(cam_id = %id, sha256 = %presented, "Camera certificate trusted on first use and pinned");
            entry.pinned = Some(presented.clone());
            entry.unsaved = true;
        }
    }
    Verdict::Accept
}

/// Guard every `rtspsrc` in `bin` that connects over TLS, including ones
/// added later (the source a `uridecodebin` makes).
pub fn guard(bin: &gstreamer::Bin) {
    for element in bin.iterate_recurse().into_iter().flatten() {
        guard_source(&element);
    }
    bin.connect_deep_element_added(|_, _, element| guard_source(element));
}

/// Make an `rtspsrc` with a TLS location ask [`verdict`] about a certificate
/// the system's authorities do not vouch for (its `accept-certificate`
/// signal, GStreamer 1.14 and later). Anything else, plain `rtsp://` sources
/// included, is left alone. The location must be set already (it is when a
/// pipeline is parsed, and when `uridecodebin` adds its source); a TLS source
/// left unguarded accepts only certificates the system's authorities vouch
/// for, as before.
pub fn guard_source(element: &gstreamer::Element) {
    let is_rtspsrc = element
        .factory()
        .is_some_and(|factory| factory.name() == "rtspsrc");
    if !is_rtspsrc {
        return;
    }
    let location = element
        .property::<Option<String>>("location")
        .unwrap_or_default();
    if !uses_tls(&location) {
        return;
    }
    let camera_source = !registry().matching(&location).is_empty();
    element.connect("accept-certificate", false, move |args| {
        Some(on_accept_certificate(args, camera_source).to_value())
    });
}

/// `accept-certificate(rtspsrc, GTlsConnection, GTlsCertificate,
/// GTlsCertificateFlags) -> gboolean`, emitted on the connection's thread
/// only when the certificate failed the system check.
fn on_accept_certificate(args: &[glib::Value], camera_source: bool) -> bool {
    let Some(element) = args
        .first()
        .and_then(|value| value.get::<gstreamer::Element>().ok())
    else {
        return false;
    };
    let der = args
        .get(2)
        .and_then(|value| value.get::<glib::Object>().ok())
        .and_then(|certificate| certificate.property::<Option<glib::ByteArray>>("certificate"));
    let Some(der) = der else {
        tracing::warn!("Camera certificate refused: it could not be read");
        return false;
    };
    let location = element
        .property::<Option<String>>("location")
        .unwrap_or_default();
    match verdict(&location, &der, camera_source) {
        Verdict::Accept => true,
        Verdict::Refuse => false,
        Verdict::Reject {
            camera_id,
            pinned,
            presented,
        } => {
            // Posted before `rtspsrc` reports the failed handshake, so it is
            // the error the connection fails with.
            gstreamer::element_error!(
                element,
                gstreamer::ResourceError::OpenRead,
                ("{CERTIFICATE_CHANGED_MESSAGE}"),
                ["camera {camera_id}: presented certificate SHA-256 {presented}, pinned {pinned}"]
            );
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const A: &str = "3D:46:49:0B:BF:E0:50:A0:3C:45:11:4D:65:EC:0B:53:BE:97:27:91:A2:17:B6:45:E0:8D:64:54:A8:D1:B7:1D";

    #[test]
    fn a_fingerprint_is_the_sha256_of_the_der_as_colon_separated_hex() {
        // SHA-256 of the empty input and of "abc" (FIPS 180-2 test vectors).
        assert_eq!(
            fingerprint(b""),
            "E3:B0:C4:42:98:FC:1C:14:9A:FB:F4:C8:99:6F:B9:24:27:AE:41:E4:64:9B:93:4C:A4:95:99:1B:78:52:B8:55"
        );
        assert_eq!(
            fingerprint(b"abc"),
            "BA:78:16:BF:8F:01:CF:EA:41:41:40:DE:5D:AE:22:23:B0:03:61:A3:96:17:7A:9C:B4:10:FF:61:F2:00:15:AD"
        );
        assert_eq!(fingerprint(b"abc").len(), 95);
    }

    #[test]
    fn a_fingerprint_matches_whatever_way_it_was_written() {
        let plain = A.replace(':', "").to_lowercase();
        assert_eq!(normalize_fingerprint(&plain).as_deref(), Some(A));
        assert_eq!(
            normalize_fingerprint(&A.replace(':', " ")).as_deref(),
            Some(A)
        );
        assert_eq!(normalize_fingerprint(A).as_deref(), Some(A));
        assert!(same_fingerprint(&plain, A));
        for bad in ["", "AB:CD", &A.replace("3D", "ZZ"), &format!("{A}:00")] {
            assert_eq!(normalize_fingerprint(bad), None, "{bad}");
        }
    }

    #[test]
    fn the_decision_follows_the_authorities_the_pin_and_the_skip_option() {
        let b = fingerprint(b"another certificate");
        // Vouched for by the system's authorities: accepted, pinned or not, nothing pinned.
        assert_eq!(decide(true, false, None, A), Decision::Accept);
        assert_eq!(decide(true, false, Some(&b), A), Decision::Accept);
        // No pin yet: trusted on first use.
        assert_eq!(decide(false, false, None, A), Decision::Pin(A.to_owned()));
        // The pinned certificate, however it was written.
        assert_eq!(
            decide(false, false, Some(&A.to_lowercase()), A),
            Decision::Accept
        );
        // Another certificate: refused, the pin kept.
        assert_eq!(
            decide(false, false, Some(A), &b),
            Decision::Reject {
                pinned: A.to_owned(),
                presented: b.clone()
            }
        );
        // Skipping the check: anything goes, nothing is pinned.
        assert_eq!(decide(false, true, None, A), Decision::Accept);
        assert_eq!(decide(false, true, Some(A), &b), Decision::Accept);
    }

    fn camera(id: &str, url: &str) -> CameraConfig {
        let mut camera = CameraConfig::new("Cam", url);
        camera.id = id.to_owned();
        camera
    }

    #[test]
    fn the_first_certificate_is_pinned_and_another_refused_without_replacing_it() {
        let cam = camera("tls-first-use", "rtsps://admin:pw@10.99.0.1/main");
        sync(&cam);
        let first = b"certificate one";
        let second = b"certificate two";
        // Two connections race on a camera with no pin: the first pins.
        assert_eq!(
            verdict("rtsps://admin:pw@10.99.0.1/main", first, true),
            Verdict::Accept
        );
        assert_eq!(
            verdict("rtsps://10.99.0.1:322/main", second, true),
            Verdict::Reject {
                camera_id: cam.id.clone(),
                pinned: fingerprint(first),
                presented: fingerprint(second),
            }
        );
        let now = status(&cam.id);
        assert_eq!(now.pinned_sha256, Some(fingerprint(first)));
        assert_eq!(now.rejected_sha256, Some(fingerprint(second)));
        // The pinned one still connects, and that clears the refusal.
        assert_eq!(
            verdict("rtsps://10.99.0.1/main", first, true),
            Verdict::Accept
        );
        assert_eq!(status(&cam.id).rejected_sha256, None);
        // The pin waits to be saved, and a config without it does not drop it.
        assert_eq!(
            unsaved_pins()
                .iter()
                .filter(|(id, _)| *id == cam.id)
                .count(),
            1
        );
        sync(&cam);
        assert_eq!(status(&cam.id).pinned_sha256, Some(fingerprint(first)));
        mark_saved(&[(cam.id.clone(), fingerprint(first))]);
        assert!(!unsaved_pins().iter().any(|(id, _)| *id == cam.id));
        forget(&cam.id);
    }

    #[test]
    fn every_stream_and_the_same_endpoint_share_the_cameras_decision() {
        let mut cam = camera("tls-shared", "rtsps://10.99.0.2:8322/main");
        cam.sub_url = Some("rtsps://10.99.0.2:8322/sub".into());
        cam.tls.pinned_sha256 = Some(fingerprint(b"pinned"));
        sync(&cam);
        // The sub stream, and the talk back channel's own path on the same server.
        for location in [
            "rtsps://10.99.0.2:8322/sub",
            "rtsps://user:secret@10.99.0.2:8322/backchannel",
        ] {
            assert!(
                matches!(verdict(location, b"other", true), Verdict::Reject { .. }),
                "{location}"
            );
            assert_eq!(
                verdict(location, b"pinned", true),
                Verdict::Accept,
                "{location}"
            );
        }
        // Another port is another server: no camera; accepted for a connection test.
        assert_eq!(
            verdict("rtsps://10.99.0.2:9322/main", b"other", false),
            Verdict::Accept
        );
        forget(&cam.id);
    }

    #[test]
    fn skipping_the_check_accepts_anything_and_pins_nothing() {
        let mut cam = camera("tls-skip", "rtsps://10.99.0.3/main");
        cam.tls.skip_check = true;
        sync(&cam);
        assert_eq!(
            verdict("rtsps://10.99.0.3/main", b"one", true),
            Verdict::Accept
        );
        assert_eq!(
            verdict("rtsps://10.99.0.3/main", b"two", true),
            Verdict::Accept
        );
        assert_eq!(status(&cam.id).pinned_sha256, None);
        assert!(!unsaved_pins().iter().any(|(id, _)| *id == cam.id));
        // A pin from before is kept, not used, and not replaced.
        cam.tls.pinned_sha256 = Some(fingerprint(b"one"));
        sync(&cam);
        assert_eq!(
            verdict("rtsps://10.99.0.3/main", b"two", true),
            Verdict::Accept
        );
        assert_eq!(status(&cam.id).pinned_sha256, Some(fingerprint(b"one")));
        forget(&cam.id);
    }

    #[test]
    fn reset_and_accept_change_the_pin_and_clear_the_refusal() {
        let mut cam = camera("tls-reset", "rtsps://10.99.0.4/main");
        cam.tls.pinned_sha256 = Some(fingerprint(b"old"));
        sync(&cam);
        assert!(matches!(
            verdict("rtsps://10.99.0.4/main", b"new", true),
            Verdict::Reject { .. }
        ));
        // Only the certificate refused can be accepted.
        assert!(!accept_rejected(&cam.id, &fingerprint(b"other")));
        assert!(accept_rejected(&cam.id, &fingerprint(b"new")));
        assert!(
            !accept_rejected(&cam.id, &fingerprint(b"new")),
            "no longer refused"
        );
        assert_eq!(
            status(&cam.id),
            CertificateStatus {
                pinned_sha256: Some(fingerprint(b"new")),
                rejected_sha256: None,
                skip_check: false
            }
        );
        assert_eq!(
            verdict("rtsps://10.99.0.4/main", b"new", true),
            Verdict::Accept
        );
        reset(&cam.id);
        assert_eq!(status(&cam.id).pinned_sha256, None);
        // Reset after a first use that was not saved yet: nothing left to save.
        assert_eq!(
            verdict("rtsps://10.99.0.4/main", b"newer", true),
            Verdict::Accept
        );
        reset(&cam.id);
        assert!(!unsaved_pins().iter().any(|(id, _)| *id == cam.id));
        forget(&cam.id);
    }

    #[test]
    fn the_changed_certificate_error_is_recognised_in_a_failure() {
        let reason = format!(
            "{CERTIFICATE_CHANGED_MESSAGE}: camera c: presented certificate SHA-256 {A}, pinned {A}"
        );
        assert!(certificate_changed(&reason));
        assert!(CERTIFICATE_CHANGED_MESSAGE.starts_with(CERTIFICATE_CHANGED));
        assert!(!certificate_changed(
            "Could not open resource for reading and writing.: Failed to connect. (Generic error)"
        ));
    }

    #[test]
    fn urls_are_compared_without_credentials_and_with_their_default_port() {
        assert_eq!(
            normalized("RTSPS://admin:pw@Cam.Example/main?x=1").as_deref(),
            Some("rtsps://cam.example:322/main?x=1")
        );
        assert_eq!(
            normalized("rtsps://[fe80::1]:8322/a").as_deref(),
            Some("rtsps://[fe80::1]:8322/a")
        );
        assert_eq!(normalized("/dev/video0"), None);
    }

    #[test]
    fn a_cameras_source_is_refused_once_no_camera_uses_its_address() {
        let mut cam = camera("tls-gone", "rtsps://10.99.0.6/main");
        cam.tls.pinned_sha256 = Some(fingerprint(b"pinned"));
        sync(&cam);
        // Moved to another address: its old pipeline reconnecting to the old
        // one is not a connection test, and pins nothing.
        let mut moved = cam.clone();
        moved.url = "rtsps://10.99.0.7/main".into();
        moved.tls.pinned_sha256 = None;
        sync(&moved);
        assert_eq!(
            verdict("rtsps://admin:pw@10.99.0.6/main", b"intercepted", true),
            Verdict::Refuse
        );
        assert_eq!(status(&cam.id).pinned_sha256, None);
        // Removed: the same.
        forget(&cam.id);
        assert_eq!(
            verdict("rtsps://10.99.0.7/main", b"intercepted", true),
            Verdict::Refuse
        );
        // A connection test of an address no camera uses is a first use.
        assert_eq!(
            verdict("rtsps://10.99.0.7/main", b"intercepted", false),
            Verdict::Accept
        );
        // An address not understood is never accepted.
        assert_eq!(verdict("rtsps://", b"any", false), Verdict::Refuse);
        assert!(!unsaved_pins().iter().any(|(id, _)| *id == cam.id));
    }

    #[test]
    fn a_skip_option_or_pin_of_another_camera_at_the_address_never_loosens_the_check() {
        // The camera that skips the check sorts first.
        let mut skips = camera("tls-dup-a", "rtsps://10.99.0.8/main");
        skips.tls.skip_check = true;
        let mut checks = camera("tls-dup-b", "rtsps://10.99.0.8/main");
        checks.tls.pinned_sha256 = Some(fingerprint(b"pinned"));
        sync(&skips);
        sync(&checks);
        // The same stream added twice, and another path on the same server.
        for location in ["rtsps://10.99.0.8/main", "rtsps://10.99.0.8/backchannel"] {
            assert_eq!(
                verdict(location, b"intercepted", true),
                Verdict::Reject {
                    camera_id: checks.id.clone(),
                    pinned: fingerprint(b"pinned"),
                    presented: fingerprint(b"intercepted"),
                },
                "{location}"
            );
            assert_eq!(verdict(location, b"pinned", true), Verdict::Accept);
        }
        assert_eq!(status(&skips.id).pinned_sha256, None, "skips: pins nothing");
        // Two cameras checking with no pin: both pin the first certificate.
        let one = camera("tls-dup-c", "rtsps://10.99.0.9/main");
        let two = camera("tls-dup-d", "rtsps://10.99.0.9/main");
        sync(&one);
        sync(&two);
        assert_eq!(
            verdict("rtsps://10.99.0.9/main", b"first", true),
            Verdict::Accept
        );
        assert_eq!(status(&one.id).pinned_sha256, Some(fingerprint(b"first")));
        assert_eq!(status(&two.id).pinned_sha256, Some(fingerprint(b"first")));
        for id in [&skips.id, &checks.id, &one.id, &two.id] {
            forget(id);
        }
    }

    #[test]
    fn one_address_written_another_way_is_still_the_cameras() {
        let mut cam = camera("tls-forms", "rtsps://[2001:db8::1]/main");
        cam.sub_url = Some("rtsps://192.0.2.9/sub".into());
        cam.tls.pinned_sha256 = Some(fingerprint(b"pinned"));
        sync(&cam);
        for location in [
            // IPv6 written in full, uppercase, explicit default port.
            "rtsps://[2001:DB8:0:0::1]:322/main",
            // `rtspsrc`'s TLS variants of the scheme.
            "rtspst://[2001:db8::1]/main",
            "RTSPSU://user:pw@192.0.2.9:322/sub",
        ] {
            assert!(
                matches!(
                    verdict(location, b"intercepted", false),
                    Verdict::Reject { .. }
                ),
                "{location}"
            );
        }
        assert!(uses_tls("rtspsh://cam/a") && uses_tls("RTSPS://cam/a"));
        assert!(!uses_tls("rtsp://cam/a") && !uses_tls("rtsph://cam/a"));
        forget(&cam.id);
    }

    #[test]
    fn a_first_use_pin_not_saved_yet_does_not_follow_the_camera_to_another_address() {
        let cam = camera("tls-move", "rtsps://10.99.0.10/main");
        sync(&cam);
        assert_eq!(
            verdict("rtsps://10.99.0.10/main", b"old address", true),
            Verdict::Accept
        );
        // Moved before the pin was saved: the new address pins its own.
        let mut moved = cam.clone();
        moved.url = "rtsps://10.99.0.11/main".into();
        sync(&moved);
        assert_eq!(status(&cam.id).pinned_sha256, None);
        assert!(!unsaved_pins().iter().any(|(id, _)| *id == cam.id));
        assert_eq!(
            verdict("rtsps://10.99.0.11/main", b"new address", true),
            Verdict::Accept
        );
        assert_eq!(
            status(&cam.id).pinned_sha256,
            Some(fingerprint(b"new address"))
        );
        // Unmoved, a config without the pin yet keeps it.
        sync(&moved);
        assert_eq!(
            status(&cam.id).pinned_sha256,
            Some(fingerprint(b"new address"))
        );
        forget(&cam.id);
    }

    fn has_certificate_handler(source: &gstreamer::Element) -> bool {
        let signal =
            glib::subclass::signal::SignalId::lookup("accept-certificate", source.type_()).unwrap();
        glib::signal::signal_has_handler_pending(source, signal, None, false)
    }

    /// The `rtspsrc` of every pipeline the recorder parses answers
    /// `accept-certificate` when it connects over TLS; plain `rtsp://`
    /// sources and other elements are left alone.
    #[test]
    fn parsed_pipelines_guard_their_rtsps_sources_only() {
        if gstreamer::init().is_err() || gstreamer::ElementFactory::find("rtspsrc").is_none() {
            eprintln!("skipped: no rtspsrc");
            return;
        }
        let pipeline = crate::pipeline::builder::build(
            "rtspsrc name=tls location=\"rtsps://10.99.0.5/main\" ! fakesink \
             rtspsrc name=plain location=\"rtsp://10.99.0.5/main\" ! fakesink",
        )
        .unwrap();
        assert!(has_certificate_handler(&pipeline.by_name("tls").unwrap()));
        assert!(!has_certificate_handler(
            &pipeline.by_name("plain").unwrap()
        ));
    }

    /// The source `uridecodebin` makes when it starts is guarded too.
    #[test]
    fn the_source_a_uridecodebin_makes_is_guarded() {
        if gstreamer::init().is_err()
            || gstreamer::ElementFactory::find("rtspsrc").is_none()
            || gstreamer::ElementFactory::find("uridecodebin").is_none()
        {
            eprintln!("skipped: no rtspsrc or uridecodebin");
            return;
        }
        for (uri, guarded) in [
            ("rtsps://127.0.0.1:9/main", true),
            ("rtsp://127.0.0.1:9/main", false),
        ] {
            let pipeline =
                crate::pipeline::builder::build(&format!("uridecodebin uri=\"{uri}\" ! fakesink"))
                    .unwrap();
            let _ = pipeline.set_state(gstreamer::State::Paused);
            let source = pipeline
                .iterate_recurse()
                .into_iter()
                .flatten()
                .find(|element| {
                    element
                        .factory()
                        .is_some_and(|factory| factory.name() == "rtspsrc")
                });
            let _ = pipeline.set_state(gstreamer::State::Null);
            let source = source.expect("uridecodebin made an rtspsrc");
            assert_eq!(has_certificate_handler(&source), guarded, "{uri}");
        }
    }
}
