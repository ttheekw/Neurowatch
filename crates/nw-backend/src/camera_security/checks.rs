//! One pure function per check, and the report they make together.
//!
//! Every input is already in memory (the camera's settings, its certificate
//! status, the firmware log, the cached class of its address): building a
//! report does no I/O. Passwords are read only inside [`password_check`], held
//! in zeroized buffers there, and only a verdict comes out.

use base64::engine::general_purpose::STANDARD;
use base64::Engine as _;
use nw_core::camera::CameraConfig;
use nw_core::camera_security::{
    CameraSecurityReport, CheckKind, FirmwareInfo, SecurityFinding, Severity,
};
use zeroize::Zeroizing;

use super::net::HostClass;
use super::weak_passwords::{password_verdict, PasswordVerdict};
use crate::camera_tls::CertificateStatus;

/// What a report needs besides the camera's settings.
#[derive(Debug, Clone)]
pub(crate) struct Facts {
    pub tls: CertificateStatus,
    pub firmware: FirmwareInfo,
    /// The most exposed of the camera's hosts.
    pub host: HostClass,
}

/// Why a camera has no network checks: it is not reached over a network.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Local {
    Usb,
    /// A local file or another source without a network address.
    NotNetwork,
}

/// Whether `camera` is local, from its main URL.
pub(crate) fn local(camera: &CameraConfig) -> Option<Local> {
    if crate::pipeline::capture::capture_device(&camera.url).is_some() {
        Some(Local::Usb)
    } else if crate::onvif_events::url_host(&camera.url).is_none() {
        Some(Local::NotNetwork)
    } else {
        None
    }
}

/// The camera's stream URLs: main, sub and its listed streams.
fn stream_urls(camera: &CameraConfig) -> impl Iterator<Item = &str> {
    std::iter::once(camera.url.as_str())
        .chain(camera.sub_url.as_deref())
        .chain(camera.streams.iter().map(|stream| stream.url.as_str()))
        .filter(|url| !url.trim().is_empty())
}

/// The camera's ONVIF addresses: its device, event and PTZ services.
fn onvif_urls(camera: &CameraConfig) -> impl Iterator<Item = &str> {
    camera
        .onvif
        .iter()
        .flat_map(|onvif| {
            std::iter::once(onvif.device_url.as_str())
                .chain(onvif.events_url.as_deref())
                .chain(onvif.ptz_url.as_deref())
        })
        .filter(|url| !url.trim().is_empty())
}

/// Every host the camera is reached at: its streams and its ONVIF services.
pub(crate) fn hosts(camera: &CameraConfig) -> Vec<String> {
    let mut hosts: Vec<String> = stream_urls(camera)
        .chain(onvif_urls(camera))
        .filter_map(crate::onvif_events::url_host)
        .map(|host| host.to_ascii_lowercase())
        .collect();
    hosts.sort();
    hosts.dedup();
    hosts
}

/// The whole report for `camera`.
pub(crate) fn build_report(
    camera: &CameraConfig,
    facts: &Facts,
    now_ms: i64,
    refreshing: bool,
) -> CameraSecurityReport {
    let local = local(camera);
    let findings = vec![
        password_finding(camera, local),
        transport_finding(camera, local, facts.host),
        certificate_finding(camera, local, &facts.tls),
        firmware_finding(camera, local, &facts.firmware),
        exposure_finding(local, facts.host),
    ];
    CameraSecurityReport {
        camera_id: camera.id.clone(),
        overall: CameraSecurityReport::overall_of(&findings),
        findings,
        firmware: facts.firmware.clone(),
        checked_at_ms: now_ms,
        refreshing,
    }
}

fn finding(
    check: CheckKind,
    severity: Severity,
    title: &str,
    summary: impl Into<String>,
    fix_steps: &[&str],
) -> SecurityFinding {
    SecurityFinding {
        check,
        severity,
        title: title.to_owned(),
        summary: summary.into(),
        fix_steps: fix_steps.iter().map(|step| (*step).to_owned()).collect(),
    }
}

fn not_applicable(check: CheckKind, title: &str, local: Local) -> SecurityFinding {
    let summary = match local {
        Local::Usb => "Not needed: this is a USB camera connected to this computer.",
        Local::NotNetwork => "Not needed: this camera is not reached over a network.",
    };
    finding(check, Severity::NotApplicable, title, summary, &[])
}

// ---------------------------------------------------------------------------
// Default password
// ---------------------------------------------------------------------------

const PASSWORD_TITLE: &str = "Default password";

/// The user name and password in a URL's user info, decoded. A user name
/// without a `:` carries no password (it is given elsewhere): `None`.
fn url_userinfo(url: &str) -> Option<(Zeroizing<String>, Zeroizing<String>)> {
    let (_, rest) = url.trim().split_once("://")?;
    let authority = rest.split(['/', '?', '#']).next()?;
    let (userinfo, _) = authority.rsplit_once('@')?;
    let (username, password) = userinfo.split_once(':')?;
    Some((
        Zeroizing::new(crate::onvif_events::percent_decode(username)),
        Zeroizing::new(crate::onvif_events::percent_decode(password)),
    ))
}

/// The worst verdict over every saved credential: the camera's username and
/// password, and any user info in its stream URLs. Nothing is logged.
pub(crate) fn password_check(camera: &CameraConfig) -> PasswordVerdict {
    let mut verdict = PasswordVerdict::NoCredentials;
    let mut url_password = false;
    for url in stream_urls(camera) {
        if let Some((username, password)) = url_userinfo(url) {
            url_password = true;
            verdict = verdict.worst(password_verdict(&username, &password));
        }
    }
    let username = camera.username.as_deref().unwrap_or_default();
    let saved = camera
        .password_b64
        .as_deref()
        .filter(|encoded| !encoded.is_empty())
        .and_then(|encoded| STANDARD.decode(encoded).ok())
        .map(Zeroizing::new);
    match saved {
        Some(bytes) => {
            if let Ok(password) = std::str::from_utf8(&bytes) {
                verdict = verdict.worst(password_verdict(username, password));
            }
        }
        // A user name saved alone: its password is in a URL, or empty.
        None if !username.is_empty() && !url_password => {
            verdict = verdict.worst(password_verdict(username, ""));
        }
        None => {}
    }
    verdict
}

fn password_finding(camera: &CameraConfig, local: Option<Local>) -> SecurityFinding {
    const CHANGE: &[&str] = &[
        "Open the camera's own web page and change its password to a long, unique one \
(at least 12 characters, not a word or a run of numbers).",
        "If the camera has other user accounts (such as a separate ONVIF or viewer user), \
change their passwords too.",
        "Then enter the new password in NeuroWatch: Edit Camera → Camera → Password.",
    ];
    if let Some(local) = local {
        return not_applicable(CheckKind::DefaultPassword, PASSWORD_TITLE, local);
    }
    let critical = |summary: &str| {
        finding(
            CheckKind::DefaultPassword,
            Severity::Critical,
            PASSWORD_TITLE,
            summary,
            CHANGE,
        )
    };
    match password_check(camera) {
        PasswordVerdict::NoCredentials => finding(
            CheckKind::DefaultPassword,
            Severity::Info,
            PASSWORD_TITLE,
            "No password is saved for this camera, so NeuroWatch can't tell whether it still \
uses a default one.",
            &[
                "If the camera lets anyone watch without signing in, turn on sign-in in the \
camera's own settings and choose a strong password.",
                "Then enter the username and password in Edit Camera → Camera.",
            ],
        ),
        PasswordVerdict::Empty => {
            critical("The saved password is empty: anyone who can reach the camera can sign in.")
        }
        PasswordVerdict::SameAsUsername => critical(
            "The saved password is the same as the username, which is one of the first things \
attackers try.",
        ),
        PasswordVerdict::KnownDefault => critical(
            "The saved password is a well-known default or very weak password. Automated \
attacks try these first and can take over the camera.",
        ),
        PasswordVerdict::Short => finding(
            CheckKind::DefaultPassword,
            Severity::Warn,
            PASSWORD_TITLE,
            "The saved password is not a well-known default, but it is shorter than 8 \
characters: a program can find it by trying them all.",
            CHANGE,
        ),
        PasswordVerdict::NotListed => finding(
            CheckKind::DefaultPassword,
            Severity::Ok,
            PASSWORD_TITLE,
            "The saved password is not one of the well-known default passwords.",
            &[],
        ),
    }
}

// ---------------------------------------------------------------------------
// Unencrypted streams and control
// ---------------------------------------------------------------------------

const TRANSPORT_TITLE: &str = "Encrypted connection";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Scheme {
    Encrypted,
    Plain,
    Other,
}

fn scheme(url: &str) -> Scheme {
    let Some((scheme, _)) = url.trim().split_once("://") else {
        return Scheme::Other;
    };
    let scheme = scheme.to_ascii_lowercase();
    if scheme.starts_with("rtsps") || scheme == "https" || scheme == "rtmps" {
        Scheme::Encrypted
    } else if matches!(
        scheme.as_str(),
        "rtsp" | "rtspu" | "rtspt" | "rtsph" | "http" | "rtmp" | "rtp" | "udp"
    ) {
        Scheme::Plain
    } else {
        Scheme::Other
    }
}

fn transport_finding(
    camera: &CameraConfig,
    local: Option<Local>,
    host: HostClass,
) -> SecurityFinding {
    if let Some(local) = local {
        return not_applicable(CheckKind::Transport, TRANSPORT_TITLE, local);
    }
    let plain_video = stream_urls(camera).any(|url| scheme(url) == Scheme::Plain);
    let plain_control = onvif_urls(camera).any(|url| scheme(url) == Scheme::Plain);
    let readable_password = plain_control
        && camera
            .onvif
            .as_ref()
            .is_some_and(|onvif| onvif.allow_password_text);
    let unknown = stream_urls(camera)
        .chain(onvif_urls(camera))
        .any(|url| scheme(url) == Scheme::Other);
    if !plain_video && !plain_control && unknown {
        return finding(
            CheckKind::Transport,
            Severity::Info,
            TRANSPORT_TITLE,
            "NeuroWatch can't tell whether one of this camera's addresses is encrypted: it \
starts with neither rtsps:// nor https://.",
            &[],
        );
    }
    if !plain_video && !plain_control {
        return finding(
            CheckKind::Transport,
            Severity::Ok,
            TRANSPORT_TITLE,
            "Every connection NeuroWatch makes to this camera is encrypted.",
            &[],
        );
    }
    let mut parts = Vec::new();
    if plain_video {
        parts.push(
            "The video stream is not encrypted (rtsp://): anyone on the network path between \
the camera and this computer could watch it.",
        );
    }
    if plain_control {
        parts.push("Camera control (ONVIF) uses plain http://.");
    }
    if readable_password {
        parts.push(
            "Sending the password unencrypted is allowed for this camera, so its password \
can be read by anyone on the network path.",
        );
    }
    let severity = if readable_password || host == HostClass::Public {
        Severity::Warn
    } else {
        Severity::Info
    };
    if severity == Severity::Info {
        parts.push("This is common for cameras on a private network.");
    }
    let mut steps = vec![
        "If the camera supports it, turn on RTSPS or HTTPS in its network settings and change \
the stream address in Edit Camera to start with rtsps://.",
        "Keep cameras on their own network (or VLAN) that only the recorder can reach.",
        "For remote viewing, use a VPN or NeuroWatch Cloud rather than forwarding camera ports \
on your router.",
    ];
    if readable_password {
        steps.insert(
            0,
            "In Edit Camera → Camera, turn off \"Allow sending the password unencrypted\" if \
the camera still works without it.",
        );
    }
    finding(
        CheckKind::Transport,
        severity,
        TRANSPORT_TITLE,
        parts.join(" "),
        &steps,
    )
}

// ---------------------------------------------------------------------------
// TLS certificate
// ---------------------------------------------------------------------------

const CERTIFICATE_TITLE: &str = "Certificate";

fn certificate_finding(
    camera: &CameraConfig,
    local: Option<Local>,
    status: &CertificateStatus,
) -> SecurityFinding {
    if let Some(local) = local {
        return not_applicable(CheckKind::Certificate, CERTIFICATE_TITLE, local);
    }
    if !stream_urls(camera).any(crate::camera_tls::uses_tls) {
        return finding(
            CheckKind::Certificate,
            Severity::NotApplicable,
            CERTIFICATE_TITLE,
            "Not needed: this camera has no encrypted (rtsps://) stream, so there is no \
certificate to check.",
            &[],
        );
    }
    if status.skip_check {
        return finding(
            CheckKind::Certificate,
            Severity::Warn,
            CERTIFICATE_TITLE,
            "The certificate check is turned off for this camera. The video is encrypted, but \
anyone on the network path could pretend to be the camera.",
            &[
                "In Edit Camera → Camera, untick \"Skip certificate check\". NeuroWatch then \
trusts the camera's certificate the next time it connects and refuses any other.",
            ],
        );
    }
    if status.rejected_sha256.is_some() {
        return finding(
            CheckKind::Certificate,
            Severity::Critical,
            CERTIFICATE_TITLE,
            "The camera's certificate changed since it was first trusted, so NeuroWatch \
refuses to connect. This happens when a camera is reset or replaced, but it can also mean \
someone is intercepting the connection.",
            &[
                "If you reset, updated or replaced the camera, open Edit Camera → Camera and \
accept the new certificate.",
                "If nobody changed the camera, don't accept it: check the network between the \
camera and this computer first.",
            ],
        );
    }
    if status.pinned_sha256.is_some() {
        return finding(
            CheckKind::Certificate,
            Severity::Ok,
            CERTIFICATE_TITLE,
            "The camera's certificate is trusted and checked on every connection.",
            &[],
        );
    }
    finding(
        CheckKind::Certificate,
        Severity::Info,
        CERTIFICATE_TITLE,
        "No certificate is trusted yet; NeuroWatch trusts the one the camera presents on its \
first connection and refuses any other after that.",
        &[],
    )
}

// ---------------------------------------------------------------------------
// Firmware
// ---------------------------------------------------------------------------

const FIRMWARE_TITLE: &str = "Firmware";
const UPDATES: &str = "Check the camera maker's website now and then for firmware updates, \
and install security updates when they come out.";

fn firmware_finding(
    camera: &CameraConfig,
    local: Option<Local>,
    firmware: &FirmwareInfo,
) -> SecurityFinding {
    if let Some(local) = local {
        return not_applicable(CheckKind::Firmware, FIRMWARE_TITLE, local);
    }
    let Some(current) = firmware.current.as_deref() else {
        return if camera.onvif.is_none() {
            finding(
                CheckKind::Firmware,
                Severity::NotApplicable,
                FIRMWARE_TITLE,
                "Unknown: the camera's ONVIF service isn't set up in NeuroWatch, so its \
firmware version can't be read.",
                &[UPDATES],
            )
        } else {
            finding(
                CheckKind::Firmware,
                Severity::Info,
                FIRMWARE_TITLE,
                "The firmware version hasn't been read yet. It is read with the camera's \
regular identity check, every few minutes.",
                &[UPDATES],
            )
        };
    };
    match firmware.previous.as_deref() {
        Some(previous) => finding(
            CheckKind::Firmware,
            Severity::Info,
            FIRMWARE_TITLE,
            format!("The firmware changed from {previous} to {current}."),
            &[
                "If you or your installer updated the camera, there is nothing to do.",
                "If nobody updated it, check the camera's user accounts and change its \
password: someone else may have access to it.",
            ],
        ),
        None => finding(
            CheckKind::Firmware,
            Severity::Ok,
            FIRMWARE_TITLE,
            format!("Firmware version {current}."),
            &[UPDATES],
        ),
    }
}

// ---------------------------------------------------------------------------
// Public address
// ---------------------------------------------------------------------------

const EXPOSURE_TITLE: &str = "Internet exposure";

fn exposure_finding(local: Option<Local>, host: HostClass) -> SecurityFinding {
    if let Some(local) = local {
        return not_applicable(CheckKind::Exposure, EXPOSURE_TITLE, local);
    }
    match host {
        HostClass::Public => finding(
            CheckKind::Exposure,
            Severity::Critical,
            EXPOSURE_TITLE,
            "The camera is set up at a public internet address, so anyone on the internet may \
be able to reach it.",
            &[
                "On your router, remove any port forwarding to the camera and turn off UPnP, \
which lets devices open ports by themselves.",
                "Put the camera on your local network and change its address in Edit Camera.",
                "For remote viewing, use a VPN or NeuroWatch Cloud instead.",
            ],
        ),
        HostClass::Private => finding(
            CheckKind::Exposure,
            Severity::Ok,
            EXPOSURE_TITLE,
            "The camera is set up at a private network address. A port forwarded on your router \
could still open it to the internet; NeuroWatch can't see that from here.",
            &[
                "Check your router for port forwarding to this camera, and turn off UPnP, which \
lets devices open ports by themselves.",
            ],
        ),
        HostClass::Unknown => finding(
            CheckKind::Exposure,
            Severity::Info,
            EXPOSURE_TITLE,
            "The camera's host name hasn't been looked up yet, so NeuroWatch can't tell \
whether it is a public address. Re-check in a minute.",
            &[],
        ),
        HostClass::NoHost => finding(
            CheckKind::Exposure,
            Severity::NotApplicable,
            EXPOSURE_TITLE,
            "Not needed: the camera has no network address.",
            &[],
        ),
    }
}
