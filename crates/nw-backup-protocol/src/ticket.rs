//! Tickets: the portal's signed permission for one recorder to back up its
//! cameras on one ingest for a short time.
//!
//! The ingest has no database: the ticket carries everything it needs (the
//! recorder's key, the cameras, their plans' limits and backup windows), and
//! it trusts the portal's signing keys only. A ticket is
//! `base64url(claims JSON) "." base64url(signature)`, the signature covering
//! [`TICKET_DOMAIN`] followed by the JSON bytes exactly as sent, so neither
//! side has to reproduce the other's JSON.
//!
//! The recorder proves it holds the ticket's key and binds it to this
//! connection by signing [`hello_payload`]: the ticket and the TLS exporter
//! ([`EXPORTER_LABEL`](crate::EXPORTER_LABEL)), so a ticket and signature
//! seen on one connection are useless on another.
use crate::limits::Limits;
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use ed25519_dalek::{Signature, Signer, SigningKey, VerifyingKey};
use serde::{Deserialize, Serialize};

/// Ticket format version.
pub const TICKET_VERSION: u32 = 1;
/// What the portal's signature covers, before the claims JSON.
pub const TICKET_DOMAIN: &[u8] = b"nw-backup/1 ticket\0";
const HELLO_DOMAIN: &[u8] = b"nw-backup/1 hello\0";
const RENEW_DOMAIN: &[u8] = b"nw-backup/1 renew\0";
/// Clock difference tolerated between portal, ingest and recorder.
pub const CLOCK_SKEW_MS: i64 = 60_000;
/// Longest ticket an ingest accepts: plans change, so tickets are renewed.
pub const MAX_LIFETIME_MS: i64 = 24 * 3_600_000;
/// Largest ticket text accepted.
pub const MAX_TICKET_BYTES: usize = 64 * 1024;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Ticket {
    /// [`TICKET_VERSION`].
    pub v: u32,
    /// Unique per ticket, for logs.
    pub id: String,
    pub org_id: String,
    pub node_id: String,
    /// The recorder's Ed25519 public key (hex), from its enrolment.
    pub node_key: String,
    /// The ingest this ticket is for (its name, as configured there).
    pub audience: String,
    pub issued_at_ms: i64,
    pub expires_at_ms: i64,
    pub cameras: Vec<CameraGrant>,
}

/// One camera's paid backup.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CameraGrant {
    pub camera_id: String,
    /// How long the cloud keeps its footage in all (seconds, hot plus
    /// archive): the recorder gives up units older than this.
    pub retention_s: u32,
    /// Whether the plan includes the camera's sound.
    #[serde(default)]
    pub sound: bool,
    pub limits: Limits,
    /// How long footage stays on the ingest's own disk, where it plays at
    /// once (0: all of `retention_s`, as tickets before 2026-11-08 meant).
    #[serde(default, skip_serializing_if = "is_zero")]
    pub hot_s: u32,
    /// How often the ingest moves what is older than `hot_s` to object
    /// storage (0: hourly).
    #[serde(default, skip_serializing_if = "is_zero")]
    pub move_every_s: u32,
    /// Which of the camera's streams the plan is for (`main` or `sub`), sent
    /// as the camera sends it: never re-encoded. Absent (tickets before
    /// 2026-11-08): the main stream while it fits `limits`, else the sub.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stream: Option<String>,
    /// An X25519 public key (hex), supplied by the portal: the recorder seals
    /// the camera's footage to it before sending it (a sealed track), and
    /// backs nothing of the camera up without a valid one
    /// ([`seal::TicketKeys`](crate::seal::TicketKeys)).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seal_key: Option<String>,
    /// The stream as it was when the plan was priced (2026-11-17): a stream
    /// that later sends clearly more is still backed up, and the recorder
    /// raises an event so its owner can price it again. Absent (older
    /// tickets): nothing is compared.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub priced: Option<PricedStream>,
    /// Only footage sealed on the recorder (a sealed track, protocol 2) may
    /// be backed up: the ingest refuses other tracks of the camera with
    /// [`NeedsUpdate`](crate::messages::TrackRefusal::NeedsUpdate). Left out
    /// when false, so grants without it sign the same bytes as before; an
    /// ingest before protocol 2 ignores it.
    #[serde(default, skip_serializing_if = "is_false")]
    pub require_sealed: bool,
    /// What of the camera's footage is backed up: all of it, or clips around
    /// its motion and detection events. Left out when continuous, so grants
    /// without it sign the same bytes as before; absent (older tickets):
    /// continuous.
    #[serde(default, skip_serializing_if = "BackupMode::is_continuous")]
    pub mode: BackupMode,
    /// Event clips: seconds kept before an event starts
    /// ([`pre_roll_seconds`](Self::pre_roll_seconds); absent: the default).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pre_roll_s: Option<u32>,
    /// Event clips: seconds kept after an event ends
    /// ([`post_roll_seconds`](Self::post_roll_seconds); absent: the default).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub post_roll_s: Option<u32>,
    /// The name of a trip the owner set in the portal (backup while they are
    /// away), for the recorder to show. Absent: no trip.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trip_name: Option<String>,
    /// When that trip ends (ms since the Unix epoch). Absent: no end set, or
    /// no trip.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trip_ends_at_ms: Option<i64>,
}

/// What of a camera's footage a plan backs up.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BackupMode {
    /// Everything the camera sends (every ticket before event clips).
    #[default]
    Continuous,
    /// Clips around the camera's motion and detection events: from a
    /// keyframe up to the pre-roll before each event until the post-roll
    /// after it, with nothing in between.
    Events,
}

impl BackupMode {
    pub fn is_continuous(&self) -> bool {
        *self == BackupMode::Continuous
    }
}

/// Event clips: seconds kept before an event when a grant does not say.
pub const DEFAULT_PRE_ROLL_S: u32 = 5;
/// Event clips: seconds kept after an event when a grant does not say.
pub const DEFAULT_POST_ROLL_S: u32 = 15;
/// The longest pre-roll a recorder keeps (it holds that much of the camera
/// in memory all the time).
pub const MAX_PRE_ROLL_S: u32 = 60;
/// The longest post-roll a recorder keeps.
pub const MAX_POST_ROLL_S: u32 = 300;

/// A stream as a plan priced it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PricedStream {
    pub width: u32,
    pub height: u32,
    pub fps: f64,
    /// Compressed video bits a second (the recorder's minute average).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bitrate_bps: Option<u64>,
    /// `h264` or `h265`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub codec: Option<String>,
    /// How much more the bitrate or frame rate may be before it counts as
    /// changed (percent; the portal's `BACKUP_CHANGE_TOLERANCE_PERCENT`).
    #[serde(default = "default_tolerance")]
    pub tolerance_percent: u32,
}

fn default_tolerance() -> u32 {
    20
}

/// A stream as the recorder sees it now.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct SeenStream<'a> {
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub fps: Option<f64>,
    pub bitrate_bps: Option<u64>,
    pub codec: Option<&'a str>,
}

fn codec_name(codec: &str) -> &str {
    match codec {
        "h264" => "H.264",
        "h265" => "H.265",
        other => other,
    }
}

impl PricedStream {
    /// What the stream sends more of than when it was priced, in plain
    /// words (empty: nothing). Less never counts; neither does what is not
    /// measured yet.
    pub fn changes(&self, now: &SeenStream<'_>) -> Vec<String> {
        let allowed = 1.0 + f64::from(self.tolerance_percent) / 100.0;
        let mut changes = Vec::new();
        if let (Some(width), Some(height)) = (now.width, now.height) {
            if u64::from(width) * u64::from(height) > u64::from(self.width) * u64::from(self.height)
            {
                changes.push(format!(
                    "picture size {width}×{height} (priced {}×{})",
                    self.width, self.height
                ));
            }
        }
        if let Some(fps) = now.fps {
            if fps > self.fps * allowed {
                changes.push(format!("{fps:.0} fps (priced {:.0} fps)", self.fps));
            }
        }
        if let (Some(bps), Some(priced)) = (now.bitrate_bps, self.bitrate_bps) {
            if priced > 0 && bps as f64 > priced as f64 * allowed {
                changes.push(format!(
                    "{:.1} Mbit/s (priced {:.1} Mbit/s)",
                    bps as f64 / 1e6,
                    priced as f64 / 1e6
                ));
            }
        }
        if let (Some(codec), Some(priced)) = (now.codec, self.codec.as_deref()) {
            // H.265 is about half H.264's size for the same picture.
            if priced == "h265" && codec != "h265" {
                changes.push(format!(
                    "{} (priced {})",
                    codec_name(codec),
                    codec_name(priced)
                ));
            }
        }
        changes
    }
}

fn is_zero(value: &u32) -> bool {
    *value == 0
}

fn is_false(value: &bool) -> bool {
    !*value
}

/// The streams a grant may name.
pub const GRANT_STREAMS: [&str; 2] = ["main", "sub"];

impl CameraGrant {
    /// The stream the plan is for, when it names one the protocol knows
    /// (`None`: choose by `limits`, as before streams were named).
    pub fn named_stream(&self) -> Option<&str> {
        self.stream
            .as_deref()
            .filter(|stream| GRANT_STREAMS.contains(stream))
    }

    /// The public key stored footage is sealed to, when the grant has a
    /// well-formed one.
    pub fn seal_key(&self) -> Option<[u8; 32]> {
        unhex(self.seal_key.as_deref()?)
    }

    /// Seconds footage stays on the ingest's disk.
    pub fn hot_seconds(&self) -> u32 {
        if self.hot_s == 0 {
            self.retention_s
        } else {
            self.hot_s.min(self.retention_s)
        }
    }

    /// Seconds between the ingest's moves to object storage.
    pub fn move_every_seconds(&self) -> u32 {
        if self.move_every_s == 0 {
            3600
        } else {
            self.move_every_s.clamp(60, 86_400)
        }
    }

    /// Event clips: seconds kept before an event starts, at most
    /// [`MAX_PRE_ROLL_S`] ([`DEFAULT_PRE_ROLL_S`] when the grant does not say).
    pub fn pre_roll_seconds(&self) -> u32 {
        clamp_pre_roll(self.pre_roll_s)
    }

    /// Event clips: seconds kept after an event ends, at most
    /// [`MAX_POST_ROLL_S`] ([`DEFAULT_POST_ROLL_S`] when the grant does not say).
    pub fn post_roll_seconds(&self) -> u32 {
        clamp_post_roll(self.post_roll_s)
    }
}

/// A pre-roll as a recorder keeps it: the default when unset, never more
/// than [`MAX_PRE_ROLL_S`].
pub fn clamp_pre_roll(seconds: Option<u32>) -> u32 {
    seconds.unwrap_or(DEFAULT_PRE_ROLL_S).min(MAX_PRE_ROLL_S)
}

/// A post-roll as a recorder keeps it: the default when unset, never more
/// than [`MAX_POST_ROLL_S`].
pub fn clamp_post_roll(seconds: Option<u32>) -> u32 {
    seconds.unwrap_or(DEFAULT_POST_ROLL_S).min(MAX_POST_ROLL_S)
}

impl Ticket {
    pub fn camera(&self, camera_id: &str) -> Option<&CameraGrant> {
        self.cameras
            .iter()
            .find(|grant| grant.camera_id == camera_id)
    }

    /// The recorder's key this ticket names.
    pub fn node_key(&self) -> Option<VerifyingKey> {
        let bytes: [u8; 32] = unhex(&self.node_key)?;
        VerifyingKey::from_bytes(&bytes).ok()
    }
}

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum TicketError {
    #[error("the ticket is malformed")]
    Malformed,
    #[error("the ticket's signature is not the portal's")]
    Signature,
    #[error("unsupported ticket version {0}")]
    Version(u32),
    #[error("the ticket is for another ingest")]
    Audience,
    #[error("the ticket is not valid yet")]
    NotYetValid,
    #[error("the ticket has expired")]
    Expired,
    #[error("the ticket is valid for too long")]
    TooLong,
    #[error("the ticket names no valid recorder key")]
    NodeKey,
}

/// Sign a ticket (the portal does this; here for tests and tools).
pub fn issue(ticket: &Ticket, portal_key: &SigningKey) -> String {
    let claims = serde_json::to_vec(ticket).unwrap_or_default();
    let mut signed = TICKET_DOMAIN.to_vec();
    signed.extend_from_slice(&claims);
    let signature = portal_key.sign(&signed);
    format!(
        "{}.{}",
        URL_SAFE_NO_PAD.encode(&claims),
        URL_SAFE_NO_PAD.encode(signature.to_bytes())
    )
}

/// A ticket's claims without checking its signature: what the recorder reads
/// from the ticket it was given (the ingest checks it).
pub fn read_claims(text: &str) -> Option<Ticket> {
    let (claims, _) = text.split_once('.')?;
    let claims = URL_SAFE_NO_PAD.decode(claims).ok()?;
    serde_json::from_slice(&claims).ok()
}

/// Check a ticket: signed by one of `portal_keys`, for `audience`, current at
/// `now_ms`, naming a usable recorder key.
pub fn verify(
    text: &str,
    portal_keys: &[VerifyingKey],
    audience: &str,
    now_ms: i64,
) -> Result<Ticket, TicketError> {
    if text.len() > MAX_TICKET_BYTES {
        return Err(TicketError::Malformed);
    }
    let (claims, signature) = text.split_once('.').ok_or(TicketError::Malformed)?;
    let claims = URL_SAFE_NO_PAD
        .decode(claims)
        .map_err(|_| TicketError::Malformed)?;
    let signature: [u8; 64] = URL_SAFE_NO_PAD
        .decode(signature)
        .ok()
        .and_then(|bytes| bytes.try_into().ok())
        .ok_or(TicketError::Malformed)?;
    let signature = Signature::from_bytes(&signature);
    let mut signed = TICKET_DOMAIN.to_vec();
    signed.extend_from_slice(&claims);
    if !portal_keys
        .iter()
        .any(|key| key.verify_strict(&signed, &signature).is_ok())
    {
        return Err(TicketError::Signature);
    }
    let ticket: Ticket = serde_json::from_slice(&claims).map_err(|_| TicketError::Malformed)?;
    if ticket.v != TICKET_VERSION {
        return Err(TicketError::Version(ticket.v));
    }
    if ticket.audience != audience {
        return Err(TicketError::Audience);
    }
    // The times come from the ticket (and the clock): extreme values must
    // end in a refusal, not an overflow (a panic in debug builds, a wrapped
    // and so valid-looking window in release ones).
    if ticket.expires_at_ms.saturating_sub(ticket.issued_at_ms) > MAX_LIFETIME_MS {
        return Err(TicketError::TooLong);
    }
    if now_ms.saturating_add(CLOCK_SKEW_MS) < ticket.issued_at_ms {
        return Err(TicketError::NotYetValid);
    }
    if now_ms.saturating_sub(CLOCK_SKEW_MS) >= ticket.expires_at_ms {
        return Err(TicketError::Expired);
    }
    if ticket.node_key().is_none() {
        return Err(TicketError::NodeKey);
    }
    Ok(ticket)
}

/// What a portal's file token signs, before its claims JSON.
pub const FILE_TOKEN_DOMAIN: &[u8] = b"nw-backup/1 file\0";
/// Longest file token an ingest accepts.
pub const MAX_FILE_TOKEN_MS: i64 = 3_600_000;

/// The portal's permission for a browser to read hot footage from one
/// ingest's disk: every file under `prefix` (one camera's), until `exp_ms`.
/// Same form as a ticket: `base64url(JSON).base64url(signature)`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileToken {
    pub v: u32,
    /// The ingest (its name).
    pub aud: String,
    /// Object keys starting with this may be read (`backup/<org>/<camera>/`).
    pub prefix: String,
    /// When set, this one object only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file: Option<String>,
    pub exp_ms: i64,
}

pub fn issue_file_token(token: &FileToken, portal_key: &SigningKey) -> String {
    let claims = serde_json::to_vec(token).unwrap_or_default();
    let mut signed = FILE_TOKEN_DOMAIN.to_vec();
    signed.extend_from_slice(&claims);
    let signature = portal_key.sign(&signed);
    format!(
        "{}.{}",
        URL_SAFE_NO_PAD.encode(&claims),
        URL_SAFE_NO_PAD.encode(signature.to_bytes())
    )
}

/// Whether `text` lets a browser read `key` from `audience` at `now_ms`.
pub fn verify_file_token(
    text: &str,
    portal_keys: &[VerifyingKey],
    audience: &str,
    key: &str,
    now_ms: i64,
) -> bool {
    let Some((claims, signature)) = text.split_once('.') else {
        return false;
    };
    let (Ok(claims), Ok(signature)) = (
        URL_SAFE_NO_PAD.decode(claims),
        URL_SAFE_NO_PAD.decode(signature),
    ) else {
        return false;
    };
    let Ok(signature) = <[u8; 64]>::try_from(signature) else {
        return false;
    };
    let signature = Signature::from_bytes(&signature);
    let mut signed = FILE_TOKEN_DOMAIN.to_vec();
    signed.extend_from_slice(&claims);
    if !portal_keys
        .iter()
        .any(|k| k.verify_strict(&signed, &signature).is_ok())
    {
        return false;
    }
    let Ok(token) = serde_json::from_slice::<FileToken>(&claims) else {
        return false;
    };
    token.v == 1
        && token.aud == audience
        && !token.prefix.is_empty()
        && token.prefix.ends_with('/')
        && key.starts_with(&token.prefix)
        && token.file.as_deref().is_none_or(|file| file == key)
        && !key.contains("..")
        && now_ms < token.exp_ms
        && token.exp_ms.saturating_sub(now_ms) <= MAX_FILE_TOKEN_MS + CLOCK_SKEW_MS
}

/// What the recorder signs in `Hello`.
pub fn hello_payload(ticket: &str, channel_binding: &[u8]) -> Vec<u8> {
    bound(HELLO_DOMAIN, ticket, channel_binding)
}

/// What the recorder signs in `Renew`.
pub fn renew_payload(ticket: &str, channel_binding: &[u8]) -> Vec<u8> {
    bound(RENEW_DOMAIN, ticket, channel_binding)
}

fn bound(domain: &[u8], ticket: &str, channel_binding: &[u8]) -> Vec<u8> {
    let mut payload = Vec::with_capacity(domain.len() + 8 + ticket.len() + channel_binding.len());
    payload.extend_from_slice(domain);
    payload.extend_from_slice(&(ticket.len() as u32).to_le_bytes());
    payload.extend_from_slice(ticket.as_bytes());
    payload.extend_from_slice(&(channel_binding.len() as u32).to_le_bytes());
    payload.extend_from_slice(channel_binding);
    payload
}

/// The recorder's signature of a payload, hex.
pub fn sign(node_key: &SigningKey, payload: &[u8]) -> String {
    hex(&node_key.sign(payload).to_bytes())
}

/// Whether `signature` (hex) is the ticket's recorder signing `payload`.
pub fn verify_signature(ticket: &Ticket, payload: &[u8], signature: &str) -> bool {
    let (Some(key), Some(signature)) = (ticket.node_key(), unhex::<64>(signature)) else {
        return false;
    };
    key.verify_strict(payload, &Signature::from_bytes(&signature))
        .is_ok()
}

/// Whether a renewed ticket is for the same recorder as the session's.
pub fn same_recorder(current: &Ticket, renewed: &Ticket) -> bool {
    current.org_id == renewed.org_id
        && current.node_id == renewed.node_id
        && current.node_key.eq_ignore_ascii_case(&renewed.node_key)
}

pub fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

pub fn unhex<const N: usize>(text: &str) -> Option<[u8; N]> {
    if text.len() != N * 2 || !text.is_ascii() {
        return None;
    }
    let mut bytes = [0u8; N];
    for (i, byte) in bytes.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&text[i * 2..i * 2 + 2], 16).ok()?;
    }
    Some(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: i64 = 1_762_500_000_000;

    fn keys() -> (SigningKey, SigningKey) {
        (
            SigningKey::from_bytes(&[1; 32]),
            SigningKey::from_bytes(&[2; 32]),
        )
    }

    fn ticket(node: &SigningKey) -> Ticket {
        Ticket {
            v: TICKET_VERSION,
            id: "t-1".into(),
            org_id: "org-1".into(),
            node_id: "node-1".into(),
            node_key: hex(node.verifying_key().as_bytes()),
            audience: "ingest-1.neurowatch.app".into(),
            issued_at_ms: NOW,
            expires_at_ms: NOW + 3_600_000,
            cameras: vec![CameraGrant {
                stream: None,
                seal_key: None,
                priced: None,
                camera_id: "cam-1".into(),
                retention_s: 3600,
                sound: false,
                limits: Limits::P1080_10,
                hot_s: 0,
                move_every_s: 0,
                require_sealed: false,
                mode: BackupMode::Continuous,
                pre_roll_s: None,
                post_roll_s: None,
                trip_name: None,
                trip_ends_at_ms: None,
            }],
        }
    }

    #[test]
    fn a_signed_ticket_verifies_and_reads_back() {
        let (portal, node) = keys();
        let text = issue(&ticket(&node), &portal);
        let got = verify(
            &text,
            &[portal.verifying_key()],
            "ingest-1.neurowatch.app",
            NOW,
        )
        .unwrap();
        assert_eq!(got, ticket(&node));
        assert_eq!(got.camera("cam-1").unwrap().retention_s, 3600);
        assert_eq!(
            read_claims(&text),
            Some(ticket(&node)),
            "the recorder reads its own"
        );
        assert_eq!(read_claims("nonsense"), None);
        assert!(got.camera("cam-2").is_none());
        // Any of several keys (rotation).
        let other = SigningKey::from_bytes(&[9; 32]).verifying_key();
        assert!(verify(
            &text,
            &[other, portal.verifying_key()],
            "ingest-1.neurowatch.app",
            NOW
        )
        .is_ok());
    }

    #[test]
    fn bad_tickets_are_refused_with_the_reason() {
        let (portal, node) = keys();
        let keys = [portal.verifying_key()];
        let aud = "ingest-1.neurowatch.app";
        let text = issue(&ticket(&node), &portal);
        assert_eq!(
            verify(&text, &keys, "ingest-2", NOW),
            Err(TicketError::Audience)
        );
        assert_eq!(
            verify(&text, &keys, aud, NOW + 3_600_000 + CLOCK_SKEW_MS),
            Err(TicketError::Expired)
        );
        assert!(
            verify(&text, &keys, aud, NOW + 3_600_000).is_ok(),
            "within the skew"
        );
        assert_eq!(
            verify(&text, &keys, aud, NOW - CLOCK_SKEW_MS - 1),
            Err(TicketError::NotYetValid)
        );
        assert_eq!(
            verify(&text, &[node.verifying_key()], aud, NOW),
            Err(TicketError::Signature)
        );

        // A changed claim breaks the signature.
        let (claims, signature) = text.split_once('.').unwrap();
        let mut json = URL_SAFE_NO_PAD.decode(claims).unwrap();
        let at = json.windows(5).position(|w| w == b"cam-1").unwrap();
        json[at + 4] = b'2';
        let forged = format!("{}.{signature}", URL_SAFE_NO_PAD.encode(json));
        assert_eq!(
            verify(&forged, &keys, aud, NOW),
            Err(TicketError::Signature)
        );

        for malformed in ["", "abc", "a.b", &format!("{claims}.")] {
            assert_eq!(
                verify(malformed, &keys, aud, NOW),
                Err(TicketError::Malformed),
                "{malformed}"
            );
        }

        let mut long = ticket(&node);
        long.expires_at_ms = long.issued_at_ms + MAX_LIFETIME_MS + 1;
        assert_eq!(
            verify(&issue(&long, &portal), &keys, aud, NOW),
            Err(TicketError::TooLong)
        );
        // Extreme times: refused, never an overflow.
        let mut extreme = ticket(&node);
        extreme.issued_at_ms = i64::MIN;
        extreme.expires_at_ms = i64::MAX;
        assert_eq!(
            verify(&issue(&extreme, &portal), &keys, aud, NOW),
            Err(TicketError::TooLong)
        );
        let mut backwards = ticket(&node);
        backwards.issued_at_ms = i64::MAX;
        backwards.expires_at_ms = i64::MIN;
        assert!(verify(&issue(&backwards, &portal), &keys, aud, i64::MIN).is_err());
        assert_eq!(
            verify(&issue(&ticket(&node), &portal), &keys, aud, i64::MAX),
            Err(TicketError::Expired)
        );
        let mut keyless = ticket(&node);
        keyless.node_key = "00".into();
        assert_eq!(
            verify(&issue(&keyless, &portal), &keys, aud, NOW),
            Err(TicketError::NodeKey)
        );
        let mut future = ticket(&node);
        future.v = 2;
        assert_eq!(
            verify(&issue(&future, &portal), &keys, aud, NOW),
            Err(TicketError::Version(2))
        );
    }

    #[test]
    fn the_hello_signature_binds_ticket_key_and_connection() {
        let (portal, node) = keys();
        let text = issue(&ticket(&node), &portal);
        let ticket = verify(
            &text,
            &[portal.verifying_key()],
            "ingest-1.neurowatch.app",
            NOW,
        )
        .unwrap();
        let binding = [7u8; 32];
        let signature = sign(&node, &hello_payload(&text, &binding));
        assert!(verify_signature(
            &ticket,
            &hello_payload(&text, &binding),
            &signature
        ));
        // Another connection, a renewal payload, or another key: refused.
        assert!(!verify_signature(
            &ticket,
            &hello_payload(&text, &[8u8; 32]),
            &signature
        ));
        assert!(!verify_signature(
            &ticket,
            &renew_payload(&text, &binding),
            &signature
        ));
        let thief = sign(&portal, &hello_payload(&text, &binding));
        assert!(!verify_signature(
            &ticket,
            &hello_payload(&text, &binding),
            &thief
        ));
        assert!(!verify_signature(
            &ticket,
            &hello_payload(&text, &binding),
            "zz"
        ));
    }

    #[test]
    fn renewal_must_name_the_same_recorder() {
        let (_, node) = keys();
        let current = ticket(&node);
        let mut renewed = ticket(&node);
        renewed.id = "t-2".into();
        renewed.node_key = renewed.node_key.to_uppercase();
        assert!(same_recorder(&current, &renewed));
        renewed.node_id = "node-2".into();
        assert!(!same_recorder(&current, &renewed));
    }

    /// A ticket the web portal signed (Python, `tests/test_backup_api.py`
    /// writes the same file): both sides agree on the signed bytes.
    #[test]
    fn the_portal_s_tickets_verify() {
        let fixture: serde_json::Value =
            serde_json::from_str(include_str!("../fixtures/portal-ticket-v1.json")).unwrap();
        let key: [u8; 32] = unhex(fixture["portal_public_key"].as_str().unwrap()).unwrap();
        let key = VerifyingKey::from_bytes(&key).unwrap();
        let text = fixture["ticket"].as_str().unwrap();
        let audience = fixture["audience"].as_str().unwrap();
        let now = fixture["now_ms"].as_i64().unwrap();
        let ticket = verify(text, &[key], audience, now).unwrap();
        let claims: Ticket = serde_json::from_value(fixture["claims"].clone()).unwrap();
        assert_eq!(ticket, claims);
        assert_eq!(ticket.cameras[0].limits, Limits::P1080_10);
        assert!(ticket.cameras[0].sound);
        assert!(!ticket.cameras[0].require_sealed);
        // The claims the portal signed are exactly what this crate writes
        // for them: `issue` signs the same bytes.
        let (signed, _) = text.split_once('.').unwrap();
        let signed = URL_SAFE_NO_PAD.decode(signed).unwrap();
        assert_eq!(serde_json::to_vec(&ticket).unwrap(), signed);
        // The portal's link to hot footage verifies on the ingest it names.
        let file_token = fixture["file_token"].as_str().unwrap();
        let file_key = fixture["file_key"].as_str().unwrap();
        assert!(verify_file_token(
            file_token,
            &[key],
            audience,
            file_key,
            now
        ));
        assert!(!verify_file_token(
            file_token,
            &[key],
            "ingest-2",
            file_key,
            now
        ));
    }

    #[test]
    fn a_priced_stream_counts_only_clearly_more_as_changed() {
        let priced = PricedStream {
            width: 1920,
            height: 1080,
            fps: 15.0,
            bitrate_bps: Some(1_000_000),
            codec: Some("h265".into()),
            tolerance_percent: 20,
        };
        let seen = SeenStream {
            width: Some(1920),
            height: Some(1080),
            fps: Some(17.0),
            bitrate_bps: Some(1_150_000),
            codec: Some("h265"),
        };
        assert!(priced.changes(&seen).is_empty(), "within 20 %");
        assert!(
            priced.changes(&SeenStream::default()).is_empty(),
            "nothing measured yet"
        );
        let smaller = SeenStream {
            width: Some(1280),
            height: Some(720),
            fps: Some(10.0),
            bitrate_bps: Some(500_000),
            ..seen
        };
        assert!(
            priced.changes(&smaller).is_empty(),
            "less is never a change"
        );
        let more = SeenStream {
            width: Some(2560),
            height: Some(1440),
            fps: Some(25.0),
            bitrate_bps: Some(2_100_000),
            codec: Some("h264"),
        };
        assert_eq!(
            priced.changes(&more),
            vec![
                "picture size 2560×1440 (priced 1920×1080)".to_owned(),
                "25 fps (priced 15 fps)".to_owned(),
                "2.1 Mbit/s (priced 1.0 Mbit/s)".to_owned(),
                "H.264 (priced H.265)".to_owned(),
            ]
        );
        // Read from a ticket without a tolerance: 20 %.
        let read: PricedStream =
            serde_json::from_str(r#"{"width":1920,"height":1080,"fps":15}"#).unwrap();
        assert_eq!((read.tolerance_percent, read.bitrate_bps), (20, None));
    }

    #[test]
    fn grants_say_how_long_footage_stays_hot() {
        let grant = |retention_s, hot_s, move_every_s| CameraGrant {
            stream: None,
            seal_key: None,
            priced: None,
            camera_id: "c".into(),
            retention_s,
            sound: false,
            limits: Limits::P1080_10,
            hot_s,
            move_every_s,
            require_sealed: false,
            mode: BackupMode::Continuous,
            pre_roll_s: None,
            post_roll_s: None,
            trip_name: None,
            trip_ends_at_ms: None,
        };
        assert_eq!(
            grant(3600, 0, 0).hot_seconds(),
            3600,
            "older tickets: all of it hot"
        );
        assert_eq!(grant(8 * 86_400, 86_400, 0).hot_seconds(), 86_400);
        assert_eq!(grant(3600, 0, 0).move_every_seconds(), 3600);
        assert_eq!(
            grant(3600, 0, 5).move_every_seconds(),
            60,
            "at most once a minute"
        );
        let json = serde_json::to_value(grant(3600, 0, 0)).unwrap();
        assert!(
            json.get("hot_s").is_none(),
            "unset fields are left out: {json}"
        );
    }

    #[test]
    fn a_file_token_naming_a_file_opens_only_that_file() {
        let (portal, _) = keys();
        let keys = [portal.verifying_key()];
        let token = issue_file_token(
            &FileToken {
                v: 1,
                aud: "ingest-1".into(),
                prefix: "backup/org/cam-1/".into(),
                file: Some("backup/org/cam-1/a.mp4".into()),
                exp_ms: NOW + 180_000,
            },
            &portal,
        );
        assert!(verify_file_token(
            &token,
            &keys,
            "ingest-1",
            "backup/org/cam-1/a.mp4",
            NOW
        ));
        assert!(!verify_file_token(
            &token,
            &keys,
            "ingest-1",
            "backup/org/cam-1/b.mp4",
            NOW
        ));
    }

    #[test]
    fn file_tokens_cover_one_prefix_on_one_ingest_for_a_while() {
        let (portal, other) = keys();
        let token = FileToken {
            v: 1,
            aud: "ingest-1".into(),
            prefix: "backup/org/cam-1/".into(),
            file: None,
            exp_ms: NOW + 600_000,
        };
        let text = issue_file_token(&token, &portal);
        let keys = [portal.verifying_key()];
        let key = "backup/org/cam-1/2026-11-08/120000Z-1-p0-0.mp4";
        assert!(verify_file_token(&text, &keys, "ingest-1", key, NOW));
        assert!(
            !verify_file_token(&text, &keys, "ingest-2", key, NOW),
            "another ingest"
        );
        assert!(
            !verify_file_token(&text, &keys, "ingest-1", "backup/org/cam-2/x.mp4", NOW),
            "another camera"
        );
        assert!(!verify_file_token(
            &text,
            &keys,
            "ingest-1",
            "backup/org/cam-1/../cam-2/x.mp4",
            NOW
        ));
        assert!(
            !verify_file_token(&text, &keys, "ingest-1", key, NOW + 600_000),
            "expired"
        );
        assert!(
            !verify_file_token(&text, &[other.verifying_key()], "ingest-1", key, NOW),
            "not the portal's"
        );
        assert!(!verify_file_token("junk", &keys, "ingest-1", key, NOW));
        let long = FileToken {
            exp_ms: NOW + 2 * MAX_FILE_TOKEN_MS,
            ..token.clone()
        };
        assert!(
            !verify_file_token(
                &issue_file_token(&long, &portal),
                &keys,
                "ingest-1",
                key,
                NOW
            ),
            "too long-lived"
        );
        let endless = FileToken {
            exp_ms: i64::MAX,
            ..token.clone()
        };
        let endless = issue_file_token(&endless, &portal);
        assert!(
            !verify_file_token(&endless, &keys, "ingest-1", key, -1),
            "an extreme lifetime is refused, not wrapped"
        );
        let bare = FileToken {
            prefix: "backup/".into(),
            ..token
        };
        assert!(verify_file_token(
            &issue_file_token(&bare, &portal),
            &keys,
            "ingest-1",
            key,
            NOW
        ));
    }

    #[test]
    fn hex_round_trips() {
        assert_eq!(hex(&[0, 15, 255]), "000fff");
        assert_eq!(unhex::<3>("000fff"), Some([0, 15, 255]));
        assert_eq!(unhex::<3>("000FFF"), Some([0, 15, 255]));
        assert_eq!(unhex::<3>("000ff"), None);
        assert_eq!(unhex::<2>("zz00"), None);
        assert_eq!(unhex::<2>("é0"), None);
    }

    #[test]
    fn a_grant_names_its_stream_and_older_grants_stay_byte_identical() {
        let mut grant: CameraGrant = serde_json::from_value(serde_json::json!({
            "camera_id": "cam-1", "retention_s": 3600, "sound": false,
            "limits": {"max_long_side": 8192, "max_short_side": 8192, "max_fps": 60.0, "max_bitrate_bps": 40_000_000}
        }))
        .unwrap();
        assert_eq!(grant.named_stream(), None, "choose by limits, as before");
        assert!(!serde_json::to_string(&grant).unwrap().contains("stream"));
        grant.stream = Some("sub".into());
        assert_eq!(grant.named_stream(), Some("sub"));
        assert!(serde_json::to_string(&grant)
            .unwrap()
            .contains(r#""stream":"sub""#));
        grant.stream = Some("other".into());
        assert_eq!(grant.named_stream(), None, "an unknown stream is not taken");
    }

    fn full_grant() -> CameraGrant {
        CameraGrant {
            camera_id: "cam-1".into(),
            retention_s: 7200,
            sound: true,
            limits: Limits::P1080_10,
            hot_s: 3600,
            move_every_s: 600,
            stream: Some("sub".into()),
            seal_key: Some("11".repeat(32)),
            priced: Some(PricedStream {
                width: 1920,
                height: 1080,
                fps: 15.0,
                bitrate_bps: Some(1_000_000),
                codec: Some("h265".into()),
                tolerance_percent: 20,
            }),
            require_sealed: false,
            mode: BackupMode::Continuous,
            pre_roll_s: None,
            post_roll_s: None,
            trip_name: None,
            trip_ends_at_ms: None,
        }
    }

    /// A grant with every field protocol 1 knows signs the same bytes as
    /// before `require_sealed` (fixed JSON written from protocol 1's types).
    #[test]
    fn grants_without_require_sealed_sign_the_same_bytes() {
        let seal_key = "11".repeat(32);
        let protocol_1 = [
            r#"{"camera_id":"cam-1","retention_s":7200,"sound":true,"#,
            r#""limits":{"max_long_side":1920,"max_short_side":1080,"#,
            r#""max_fps":10.0,"max_bitrate_bps":2000000},"#,
            r#""hot_s":3600,"move_every_s":600,"stream":"sub","#,
            format!(r#""seal_key":"{seal_key}","#).as_str(),
            r#""priced":{"width":1920,"height":1080,"fps":15.0,"#,
            r#""bitrate_bps":1000000,"codec":"h265","tolerance_percent":20}}"#,
        ]
        .concat();
        assert_eq!(serde_json::to_string(&full_grant()).unwrap(), protocol_1);
        let read: CameraGrant = serde_json::from_str(&protocol_1).unwrap();
        assert_eq!(read, full_grant());

        // So a whole ticket's signed claims are unchanged too.
        let (portal, node) = keys();
        let mut ticket = ticket(&node);
        ticket.cameras = vec![full_grant()];
        let text = issue(&ticket, &portal);
        let (claims, _) = text.split_once('.').unwrap();
        let claims = URL_SAFE_NO_PAD.decode(claims).unwrap();
        let claims = String::from_utf8(claims).unwrap();
        let cameras = format!(r#""cameras":[{protocol_1}]}}"#);
        assert!(claims.ends_with(&cameras), "{claims}");
        assert!(!claims.contains("require_sealed"));
    }

    #[test]
    fn a_grant_can_require_sealed_footage() {
        let grant = CameraGrant {
            require_sealed: true,
            ..full_grant()
        };
        let json = serde_json::to_string(&grant).unwrap();
        let tail = r#""tolerance_percent":20},"require_sealed":true}"#;
        assert!(json.ends_with(tail), "{json}");
        assert_eq!(serde_json::from_str::<CameraGrant>(&json).unwrap(), grant);

        // Signed and verified like any other claim.
        let (portal, node) = keys();
        let mut ticket = ticket(&node);
        ticket.cameras = vec![grant];
        let text = issue(&ticket, &portal);
        let aud = "ingest-1.neurowatch.app";
        let got = verify(&text, &[portal.verifying_key()], aud, NOW).unwrap();
        assert!(got.cameras[0].require_sealed);

        // A ticket from before it requires nothing.
        let old: Ticket = serde_json::from_value(serde_json::json!({
            "v": 1, "id": "t", "org_id": "o", "node_id": "n", "node_key": "00",
            "audience": "a", "issued_at_ms": 0, "expires_at_ms": 1,
            "cameras": [{"camera_id": "cam-1", "retention_s": 60,
                "limits": {"max_long_side": 1, "max_short_side": 1,
                           "max_fps": 1.0, "max_bitrate_bps": 1}}]
        }))
        .unwrap();
        assert!(!old.cameras[0].require_sealed);
    }

    /// Grants from before event clips name no mode: they are continuous,
    /// and a continuous grant writes exactly the bytes it did before.
    #[test]
    fn a_grant_without_a_mode_is_continuous_and_signs_the_same_bytes() {
        let old: CameraGrant = serde_json::from_value(serde_json::json!({
            "camera_id": "cam-1", "retention_s": 60,
            "limits": {"max_long_side": 1, "max_short_side": 1,
                       "max_fps": 1.0, "max_bitrate_bps": 1}
        }))
        .unwrap();
        assert_eq!(old.mode, BackupMode::Continuous);
        assert!(old.mode.is_continuous());
        assert_eq!((old.pre_roll_s, old.post_roll_s), (None, None));
        assert_eq!(
            (old.trip_name.as_deref(), old.trip_ends_at_ms),
            (None, None)
        );
        assert_eq!(
            (old.pre_roll_seconds(), old.post_roll_seconds()),
            (DEFAULT_PRE_ROLL_S, DEFAULT_POST_ROLL_S)
        );
        assert_eq!(BackupMode::default(), BackupMode::Continuous);

        // Written back: none of the new fields appear.
        let json = serde_json::to_string(&old).unwrap();
        assert_eq!(
            json,
            r#"{"camera_id":"cam-1","retention_s":60,"sound":false,"limits":{"max_long_side":1,"max_short_side":1,"max_fps":1.0,"max_bitrate_bps":1}}"#
        );
        // Saying continuous outright reads the same and writes nothing more.
        let said: CameraGrant = serde_json::from_value(serde_json::json!({
            "camera_id": "cam-1", "retention_s": 60, "mode": "continuous",
            "limits": {"max_long_side": 1, "max_short_side": 1,
                       "max_fps": 1.0, "max_bitrate_bps": 1}
        }))
        .unwrap();
        assert_eq!(said, old);
        assert_eq!(serde_json::to_string(&said).unwrap(), json);
        // A mode this recorder does not know is not taken for continuous.
        assert!(serde_json::from_value::<CameraGrant>(serde_json::json!({
            "camera_id": "cam-1", "retention_s": 60, "mode": "sometimes",
            "limits": {"max_long_side": 1, "max_short_side": 1,
                       "max_fps": 1.0, "max_bitrate_bps": 1}
        }))
        .is_err());
    }

    #[test]
    fn an_event_clip_grant_round_trips_with_its_rolls_and_trip() {
        let grant = CameraGrant {
            mode: BackupMode::Events,
            pre_roll_s: Some(8),
            post_roll_s: Some(30),
            trip_name: Some("Summer holiday".into()),
            trip_ends_at_ms: Some(NOW + 86_400_000),
            ..full_grant()
        };
        let json = serde_json::to_string(&grant).unwrap();
        let tail = format!(
            r#""tolerance_percent":20}},"mode":"events","pre_roll_s":8,"post_roll_s":30,"trip_name":"Summer holiday","trip_ends_at_ms":{}}}"#,
            NOW + 86_400_000
        );
        assert!(json.ends_with(&tail), "{json}");
        let read: CameraGrant = serde_json::from_str(&json).unwrap();
        assert_eq!(read, grant);
        assert_eq!((read.pre_roll_seconds(), read.post_roll_seconds()), (8, 30));

        // Signed and verified like any other claim.
        let (portal, node) = keys();
        let mut ticket = ticket(&node);
        ticket.cameras = vec![grant.clone()];
        let text = issue(&ticket, &portal);
        let got = verify(
            &text,
            &[portal.verifying_key()],
            "ingest-1.neurowatch.app",
            NOW,
        )
        .unwrap();
        assert_eq!(got.cameras[0], grant);
        assert_eq!(
            read_claims(&text).unwrap().cameras[0].mode,
            BackupMode::Events
        );

        // Events with the rolls left to the recorder: its defaults.
        let bare: CameraGrant =
            serde_json::from_str(&format!(r#"{}"mode":"events"}}"#, protocol_1_prefix())).unwrap();
        assert_eq!(bare.mode, BackupMode::Events);
        assert_eq!(
            (bare.pre_roll_seconds(), bare.post_roll_seconds()),
            (DEFAULT_PRE_ROLL_S, DEFAULT_POST_ROLL_S)
        );
        assert!(serde_json::to_string(&bare)
            .unwrap()
            .ends_with(r#""mode":"events"}"#));
    }

    /// `full_grant()`'s JSON up to its closing brace, for adding fields.
    fn protocol_1_prefix() -> String {
        let json = serde_json::to_string(&full_grant()).unwrap();
        format!("{},", json.strip_suffix('}').unwrap())
    }

    #[test]
    fn rolls_are_clamped_to_what_a_recorder_keeps() {
        assert_eq!(clamp_pre_roll(None), DEFAULT_PRE_ROLL_S);
        assert_eq!(clamp_post_roll(None), DEFAULT_POST_ROLL_S);
        assert_eq!(clamp_pre_roll(Some(0)), 0);
        assert_eq!(clamp_post_roll(Some(0)), 0);
        assert_eq!(clamp_pre_roll(Some(MAX_PRE_ROLL_S)), MAX_PRE_ROLL_S);
        assert_eq!(clamp_pre_roll(Some(MAX_PRE_ROLL_S + 1)), MAX_PRE_ROLL_S);
        assert_eq!(clamp_pre_roll(Some(u32::MAX)), MAX_PRE_ROLL_S);
        assert_eq!(clamp_post_roll(Some(MAX_POST_ROLL_S + 1)), MAX_POST_ROLL_S);
        assert_eq!(clamp_post_roll(Some(u32::MAX)), MAX_POST_ROLL_S);
        let grant = CameraGrant {
            mode: BackupMode::Events,
            pre_roll_s: Some(3600),
            post_roll_s: Some(3600),
            ..full_grant()
        };
        assert_eq!(
            (grant.pre_roll_seconds(), grant.post_roll_seconds()),
            (MAX_PRE_ROLL_S, MAX_POST_ROLL_S)
        );
    }
}
