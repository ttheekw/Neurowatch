//! Pairing a browser or phone at the recorder.
//!
//! A local admin makes a code: an 80-bit secret `s`, shown as
//! `XXXX-XXXX-XXXX-XXXX` and in a QR code
//! `https://neurowatch.app/pair#v=2&n=<node_id>&k=<IK>&s=<s>`. One code is
//! active at a time, for 10 minutes, and 5 wrong MACs end it. The secret is
//! kept in memory only and never logged.
//!
//! The new device sends a `devices.pair` request signed by its own key,
//! with `p = {"device":{"pub","label","user_id","tenant"},"mac"}`:
//! `DR = LP(pub) || LP(label) || LP(user_id) || LP(tenant)`,
//! `mac = HMAC-SHA256(s, "nw-pair-v1\0" || LP(node_id) || IK || pub
//!                       || SHA-256(DR))`.
//! The reply carries
//! `confirm = HMAC-SHA256(s, "nw-pair-confirm-v1\0" || LP(node_id) || IK
//!                           || pub || u64be(seq) || head)`.
//! The role and kind come from the code, never from the request.
//!
//! [`PairingCodeState::check`] takes the verified request itself and
//! refuses it unless it is a `devices.pair` request signed by the key it
//! asks to add (proof of possession). Its errors say why, for the
//! recorder's own log; the device is told only [`PAIRING_REFUSED`].
//! `node_id`, `user_id` and `tenant`
//! are ids (1 to 64 ASCII letters, digits, `-` or `_`), so nothing can be
//! added to the QR code's fragment.

use std::fmt;
use std::time::{Duration, Instant};

use qrcode::{EcLevel, QrCode};
use serde_json::{json, Map, Value};
use zeroize::{Zeroize, Zeroizing};

use super::envelope::VerifiedRequest;
use super::ops::MAX_LABEL_CHARS;
use super::roles::PAIR_METHOD;
use super::wire::{self, WireError, PAIR_CONFIRM_LABEL, PAIR_LABEL};
use super::{DeviceKind, DeviceRole};

pub const PAIRING_SECRET_BYTES: usize = 10;
/// Characters of a pairing code, without hyphens.
pub const PAIRING_CODE_CHARS: usize = 16;
/// How long a pairing code is valid.
pub const PAIRING_CODE_LIFETIME: Duration = Duration::from_secs(10 * 60);
/// Wrong MACs after which a code ends.
pub const MAX_PAIRING_FAILURES: u8 = 5;
/// Where the QR code sends a phone (the rest is in the fragment, which
/// browsers do not send to the server).
pub const PAIR_URL: &str = "https://neurowatch.app/pair";
pub const PAIR_URL_VERSION: u32 = 2;
/// The one reply code for a `devices.pair` request refused before its MAC
/// matched an active code, whatever the reason ([`PairingError::code`],
/// which only the recorder's own log shows). So a key that is not on the
/// list cannot learn whether a code is active, has expired or has ended.
pub const PAIRING_REFUSED: &str = "pairing_refused";

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum PairingError {
    #[error("no pairing code is active")]
    NoCode,
    #[error("the pairing code has expired")]
    Expired,
    #[error("the pairing code does not match")]
    WrongMac,
    #[error("the pairing code was tried too many times and has ended")]
    TooManyFailures,
    #[error("only a browser or a phone can be paired")]
    BadKind,
    #[error("the device belongs to another organisation")]
    WrongTenant,
    #[error("the device's name or user is invalid")]
    BadDevice,
    #[error("the request is not signed by the device it asks to add")]
    WrongSigner,
    #[error("the request is not a pairing request")]
    WrongMethod,
    #[error("the recorder's id is not 1 to 64 letters, digits, '-' or '_'")]
    InvalidId,
    #[error("the pairing request is malformed")]
    Malformed,
    #[error("the system's random numbers are not available")]
    NoRandomness,
    #[error("the QR code could not be made")]
    Qr,
}

impl PairingError {
    /// A stable code for fixtures and replies.
    pub fn code(&self) -> &'static str {
        match self {
            Self::NoCode => "no_code",
            Self::Expired => "expired",
            Self::WrongMac => "wrong_mac",
            Self::TooManyFailures => "too_many_failures",
            Self::BadKind => "bad_kind",
            Self::WrongTenant => "wrong_tenant",
            Self::BadDevice => "bad_device",
            Self::WrongSigner => "wrong_signer",
            Self::WrongMethod => "wrong_method",
            Self::InvalidId => "invalid_id",
            Self::Malformed => "malformed",
            Self::NoRandomness => "no_randomness",
            Self::Qr => "qr",
        }
    }
}

impl From<WireError> for PairingError {
    fn from(_: WireError) -> Self {
        Self::Malformed
    }
}

/// The pairing secret `s`. Wiped from memory when dropped; never shown by
/// `Debug`.
#[derive(Clone)]
pub struct PairingSecret([u8; PAIRING_SECRET_BYTES]);

impl Drop for PairingSecret {
    fn drop(&mut self) {
        self.0.zeroize();
    }
}

impl fmt::Debug for PairingSecret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("PairingSecret(<redacted>)")
    }
}

impl PairingSecret {
    pub fn from_bytes(bytes: [u8; PAIRING_SECRET_BYTES]) -> Self {
        Self(bytes)
    }

    pub fn generate() -> Result<Self, PairingError> {
        let mut secret = Self([0u8; PAIRING_SECRET_BYTES]);
        getrandom::getrandom(&mut secret.0).map_err(|_| PairingError::NoRandomness)?;
        Ok(secret)
    }

    pub fn as_bytes(&self) -> &[u8; PAIRING_SECRET_BYTES] {
        &self.0
    }

    /// The 16 Crockford characters.
    pub fn compact(&self) -> Zeroizing<String> {
        Zeroizing::new(wire::crockford_encode(&self.0))
    }

    /// The code as shown: `XXXX-XXXX-XXXX-XXXX`.
    pub fn code(&self) -> Zeroizing<String> {
        Zeroizing::new(wire::grouped(&self.compact(), 4))
    }

    /// Read a typed code (hyphens, spaces and case ignored).
    pub fn parse(code: &str) -> Result<Self, PairingError> {
        let compact: Zeroizing<String> = Zeroizing::new(
            code.chars()
                .filter(|c| *c != '-' && !c.is_whitespace())
                .collect(),
        );
        if compact.chars().count() != PAIRING_CODE_CHARS {
            return Err(PairingError::Malformed);
        }
        let bytes = Zeroizing::new(wire::crockford_decode(&compact)?);
        let secret: [u8; PAIRING_SECRET_BYTES] = bytes
            .as_slice()
            .try_into()
            .map_err(|_| PairingError::Malformed)?;
        Ok(Self(secret))
    }

    /// The QR code's address for the recorder `node_id` with identity key
    /// `ik_pub`. `node_id` must be an id, so it cannot carry `&`, `#` or
    /// `=` into the fragment.
    pub fn qr_url(
        &self,
        node_id: &str,
        ik_pub: &[u8; 32],
    ) -> Result<Zeroizing<String>, PairingError> {
        if !wire::is_valid_id(node_id) {
            return Err(PairingError::InvalidId);
        }
        Ok(Zeroizing::new(format!(
            "{PAIR_URL}#v={PAIR_URL_VERSION}&n={node_id}&k={}&s={}",
            wire::b64(ik_pub),
            self.compact().as_str()
        )))
    }
}

/// `text` as an SVG QR code (black on white).
pub fn qr_svg(text: &str) -> Result<String, PairingError> {
    use qrcode::render::svg;
    let code =
        QrCode::with_error_correction_level(text, EcLevel::M).map_err(|_| PairingError::Qr)?;
    Ok(code
        .render::<svg::Color<'_>>()
        .min_dimensions(240, 240)
        .dark_color(svg::Color("#000000"))
        .light_color(svg::Color("#ffffff"))
        .build())
}

/// `text` as a QR code drawn with Unicode half blocks for a terminal. A
/// full block is a light module (for a dark terminal), two module rows per
/// text line, with a quiet zone of two modules.
pub fn qr_unicode(text: &str) -> Result<String, PairingError> {
    const QUIET: usize = 2;
    let code =
        QrCode::with_error_correction_level(text, EcLevel::M).map_err(|_| PairingError::Qr)?;
    let width = code.width();
    let colors = code.to_colors();
    let size = width + 2 * QUIET;
    let light = |x: usize, y: usize| -> bool {
        if x < QUIET || y < QUIET || x >= QUIET + width || y >= QUIET + width {
            return y < size;
        }
        !matches!(
            colors.get((y - QUIET) * width + (x - QUIET)),
            Some(qrcode::Color::Dark)
        )
    };
    let mut out = String::with_capacity((size + 1) * size.div_ceil(2) * 3);
    for row in (0..size).step_by(2) {
        for x in 0..size {
            out.push(match (light(x, row), light(x, row + 1)) {
                (true, true) => '\u{2588}',
                (true, false) => '\u{2580}',
                (false, true) => '\u{2584}',
                (false, false) => ' ',
            });
        }
        out.push('\n');
    }
    Ok(out)
}

/// The device a `devices.pair` request asks to add.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PairingDevice {
    pub public: [u8; 32],
    pub label: String,
    pub user_id: String,
    pub tenant: String,
}

/// `DR = LP(pub) || LP(label) || LP(user_id) || LP(tenant)`.
pub fn device_record_bytes(device: &PairingDevice) -> Result<Vec<u8>, WireError> {
    let mut out = Vec::new();
    wire::put_lp(&mut out, &device.public)?;
    wire::put_lp(&mut out, device.label.as_bytes())?;
    wire::put_lp(&mut out, device.user_id.as_bytes())?;
    wire::put_lp(&mut out, device.tenant.as_bytes())?;
    Ok(out)
}

/// The MAC a new device proves it knows the code with.
pub fn pairing_mac(
    secret: &PairingSecret,
    node_id: &str,
    ik_pub: &[u8; 32],
    device_pub: &[u8; 32],
    dr: &[u8],
) -> Result<[u8; 32], WireError> {
    let node = wire::lp(node_id.as_bytes())?;
    let record = wire::sha256(&[dr]);
    wire::hmac_sha256(
        secret.as_bytes(),
        &[PAIR_LABEL, &node, ik_pub, device_pub, &record],
    )
}

/// The MAC the recorder confirms a pairing with, over the log head that
/// includes the new device.
pub fn confirm_mac(
    secret: &PairingSecret,
    node_id: &str,
    ik_pub: &[u8; 32],
    device_pub: &[u8; 32],
    seq: u64,
    head: &[u8; 32],
) -> Result<[u8; 32], WireError> {
    let node = wire::lp(node_id.as_bytes())?;
    wire::hmac_sha256(
        secret.as_bytes(),
        &[
            PAIR_CONFIRM_LABEL,
            &node,
            ik_pub,
            device_pub,
            &seq.to_be_bytes(),
            head,
        ],
    )
}

/// The parameters of a `devices.pair` request. `Debug` does not show the
/// MAC.
#[derive(Clone, PartialEq, Eq)]
pub struct PairingRequest {
    pub device: PairingDevice,
    pub mac: [u8; 32],
}

impl fmt::Debug for PairingRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PairingRequest")
            .field("device", &self.device)
            .field("mac", &format_args!("<redacted>"))
            .finish()
    }
}

impl PairingRequest {
    /// `p` as a new device sends it.
    pub fn to_json(&self) -> Value {
        json!({
            "device": {
                "pub": wire::b64(&self.device.public),
                "label": self.device.label,
                "user_id": self.device.user_id,
                "tenant": self.device.tenant,
            },
            "mac": wire::b64(&self.mac),
        })
    }

    /// Strict: `{"device":{"pub","label","user_id","tenant"},"mac"}`.
    pub fn from_params(params: &Map<String, Value>) -> Result<Self, PairingError> {
        wire::exact_keys(params, &["device", "mac"])?;
        let device = params
            .get("device")
            .and_then(Value::as_object)
            .ok_or(PairingError::Malformed)?;
        wire::exact_keys(device, &["pub", "label", "user_id", "tenant"])?;
        Ok(Self {
            device: PairingDevice {
                public: wire::get_b64(device, "pub")?,
                label: wire::get_str(device, "label")?.to_owned(),
                user_id: wire::get_str(device, "user_id")?.to_owned(),
                tenant: wire::get_str(device, "tenant")?.to_owned(),
            },
            mac: wire::get_b64(params, "mac")?,
        })
    }
}

/// An active pairing code and what it grants.
#[derive(Debug)]
pub struct PairingCode {
    secret: PairingSecret,
    role: DeviceRole,
    kind: DeviceKind,
    created: Instant,
    failures: u8,
}

impl PairingCode {
    pub fn secret(&self) -> &PairingSecret {
        &self.secret
    }

    pub fn role(&self) -> DeviceRole {
        self.role
    }

    pub fn kind(&self) -> DeviceKind {
        self.kind
    }

    pub fn failures(&self) -> u8 {
        self.failures
    }

    pub fn is_live(&self, at: Instant) -> bool {
        at.saturating_duration_since(self.created) < PAIRING_CODE_LIFETIME
    }
}

/// What a matching pairing request may add: the device it named (which
/// signed the request), the code's role and kind, and the secret for the
/// confirmation MAC.
#[derive(Debug)]
pub struct PairingGrant {
    pub device: PairingDevice,
    pub role: DeviceRole,
    pub kind: DeviceKind,
    pub secret: PairingSecret,
}

impl PairingGrant {
    pub fn confirm(
        &self,
        node_id: &str,
        ik_pub: &[u8; 32],
        device_pub: &[u8; 32],
        seq: u64,
        head: &[u8; 32],
    ) -> Result<[u8; 32], WireError> {
        confirm_mac(&self.secret, node_id, ik_pub, device_pub, seq, head)
    }
}

/// At most one active pairing code, in memory only.
#[derive(Debug, Default)]
pub struct PairingCodeState {
    active: Option<PairingCode>,
}

impl PairingCodeState {
    /// Make a new code (replacing any active one). Without a chosen role,
    /// the first device is an owner and later ones viewers.
    pub fn create(
        &mut self,
        role: Option<DeviceRole>,
        kind: DeviceKind,
        has_active_owner: bool,
        at: Instant,
    ) -> Result<&PairingCode, PairingError> {
        let secret = PairingSecret::generate()?;
        self.create_with(secret, role, kind, has_active_owner, at)
    }

    /// [`Self::create`] with a given secret (tests and vectors).
    pub fn create_with(
        &mut self,
        secret: PairingSecret,
        role: Option<DeviceRole>,
        kind: DeviceKind,
        has_active_owner: bool,
        at: Instant,
    ) -> Result<&PairingCode, PairingError> {
        if !kind.is_interactive() {
            return Err(PairingError::BadKind);
        }
        let role = role.unwrap_or(if has_active_owner {
            DeviceRole::Viewer
        } else {
            DeviceRole::Owner
        });
        self.active = Some(PairingCode {
            secret,
            role,
            kind,
            created: at,
            failures: 0,
        });
        self.active.as_ref().ok_or(PairingError::NoCode)
    }

    /// End the active code.
    pub fn cancel(&mut self) {
        self.active = None;
    }

    /// The active code, if it is still valid at `at`.
    pub fn active(&self, at: Instant) -> Option<&PairingCode> {
        self.active.as_ref().filter(|code| code.is_live(at))
    }

    /// Check a `devices.pair` request whose signature verified, for the
    /// recorder `node_id` with identity key `ik_pub` on a link with
    /// `tenant`. The request must be signed by the key it asks to add;
    /// that, the method, the ids, the tenant and the device's label and
    /// key are checked before the MAC and use no try. A wrong MAC uses
    /// one try; the fifth ends the code. A match consumes the code.
    pub fn check(
        &mut self,
        request: &VerifiedRequest,
        node_id: &str,
        ik_pub: &[u8; 32],
        tenant: &str,
        at: Instant,
    ) -> Result<PairingGrant, PairingError> {
        if request.method() != PAIR_METHOD {
            return Err(PairingError::WrongMethod);
        }
        if !wire::is_valid_id(node_id) {
            return Err(PairingError::InvalidId);
        }
        let pairing = PairingRequest::from_params(request.params())?;
        let device = &pairing.device;
        if !wire::ct_eq(request.device(), &device.public) {
            return Err(PairingError::WrongSigner);
        }
        let code = self.active.as_mut().ok_or(PairingError::NoCode)?;
        if !code.is_live(at) {
            self.active = None;
            return Err(PairingError::Expired);
        }
        if device.tenant != tenant {
            return Err(PairingError::WrongTenant);
        }
        if !wire::is_valid_id(&device.user_id)
            || !wire::is_valid_id(&device.tenant)
            || !wire::is_plain_text(&device.label, MAX_LABEL_CHARS)
            || !wire::is_usable_ed25519(&device.public)
        {
            return Err(PairingError::BadDevice);
        }
        let dr = device_record_bytes(device)?;
        let expected = pairing_mac(&code.secret, node_id, ik_pub, &device.public, &dr)?;
        if !wire::ct_eq(&expected, &pairing.mac) {
            code.failures = code.failures.saturating_add(1);
            if code.failures >= MAX_PAIRING_FAILURES {
                self.active = None;
                return Err(PairingError::TooManyFailures);
            }
            return Err(PairingError::WrongMac);
        }
        let code = self.active.take().ok_or(PairingError::NoCode)?;
        Ok(PairingGrant {
            device: pairing.device,
            role: code.role,
            kind: code.kind,
            secret: code.secret,
        })
    }
}
