//! The protocol between a NeuroWatch recorder and the cloud backup ingest
//! service. Design: `docs/plans/2026-11-07-cloud-backup.md`.
//!
//! The recorder connects (QUIC, or TLS over TCP where UDP is blocked; ALPN
//! [`ALPN`]) and streams its backed-up cameras' compressed video and sound as
//! it arrives. The ingest writes it to disk and confirms what is safe there;
//! the recorder keeps only what is not yet confirmed.
//!
//! A session:
//!
//! 1. recorder → [`Hello`](messages::Hello): a [ticket](ticket) the portal
//!    signed, and the recorder's signature binding it to this connection;
//!    ingest → [`Welcome`](messages::Welcome) or [`Refused`](messages::Refused);
//! 2. recorder → [`OpenTrack`](messages::OpenTrack) per camera track (video,
//!    and sound when the camera has it) → `TrackOpened` with what this ingest
//!    already holds of it, or `TrackRefused` (not in the plan, over its
//!    [limits](limits), unsupported);
//! 3. recorder → [media units](frame::MediaUnit), numbered per track without
//!    gaps; `Gap` when it lost some or gave them up, or (naming no unit
//!    numbers) when it left time out on purpose: a camera backed up as event
//!    clips ([`BackupMode::Events`]) sends nothing between its clips;
//! 4. ingest → `Ack` with each track's durable ranges, about once a second;
//! 5. recorder → `Renew` before the ticket expires; ingest → `Move` when it is
//!    being drained, and the recorder reconnects elsewhere.
//!
//! [`seal`] holds the sealed-object format (NWSEAL2) that stored footage is
//! encrypted in, and the customer key type it is sealed to.
//!
//! # Sealed tracks (protocol 2)
//!
//! A recorder that seals footage itself opens a track of kind
//! [`Sealed`](messages::TrackKind::Sealed): its units
//! ([`MediaKind::Sealed`](frame::MediaKind::Sealed)) carry
//! [sealed pieces](frame::SealedPiece) of NWSEAL2 objects the ingest stores
//! without opening, named under the
//! [`object_prefix`](messages::TrackOpened::object_prefix) the ingest gives
//! ([`object_key`]). Such a recorder says [`PROTOCOL_VERSION_SEALED`] in
//! `Hello`. An ingest that does not know sealed tracks reads the kind as
//! `Unknown` and refuses the track; a recorder that does not know them is
//! refused with [`NeedsUpdate`](messages::TrackRefusal::NeedsUpdate) once a
//! camera's grant [requires](ticket::CameraGrant::require_sealed) them.
//!
//! This crate does no I/O: both sides bring their own transport.
pub mod frame;
pub mod limits;
pub mod messages;
pub mod object_key;
pub mod ranges;
pub mod seal;
pub mod sps;
pub mod ticket;

pub use ticket::BackupMode;

/// The protocol version a recorder without sealed tracks sends in `Hello`.
///
/// Not bumped for sealed tracks: an ingest built from this crate that
/// compared `Hello.protocol` against a bumped constant would refuse every
/// recorder in use, and recorders sending a bumped constant would be refused
/// by the ingests in use. Peers that know sealed tracks use
/// [`PROTOCOL_VERSION_SEALED`] and [`MIN_PROTOCOL_VERSION`] instead.
pub const PROTOCOL_VERSION: u32 = 1;

/// The protocol version a recorder that opens sealed tracks (see the crate
/// docs) sends in `Hello`. A sealed-capable ingest speaks it and accepts
/// `MIN_PROTOCOL_VERSION..=PROTOCOL_VERSION_SEALED`.
pub const PROTOCOL_VERSION_SEALED: u32 = 2;

/// The oldest protocol version a sealed-capable peer still accepts: the
/// version recorders without sealed tracks send ([`PROTOCOL_VERSION`]).
pub const MIN_PROTOCOL_VERSION: u32 = 1;

/// The TLS application protocol both transports negotiate (every protocol
/// version: sealed tracks change neither transport).
pub const ALPN: &[u8] = b"nw-backup/1";

/// TLS exporter label of the channel binding the recorder signs
/// ([`ticket::hello_payload`]); 32 bytes, empty context. The same for every
/// protocol version.
pub const EXPORTER_LABEL: &[u8] = b"EXPORTER-nw-backup/1";

/// Length of the channel binding taken from the TLS exporter.
pub const CHANNEL_BINDING_BYTES: usize = 32;

#[cfg(test)]
mod tests {
    use super::*;

    /// Recorders in use send 1 and ingests in use accept only 1: neither the
    /// constant they share nor what they negotiate may change.
    #[test]
    fn version_one_and_the_transport_names_stay() {
        assert_eq!(PROTOCOL_VERSION, 1);
        assert_eq!(MIN_PROTOCOL_VERSION, 1);
        assert_eq!(PROTOCOL_VERSION_SEALED, 2);
        assert_eq!(ALPN, b"nw-backup/1");
        assert_eq!(EXPORTER_LABEL, b"EXPORTER-nw-backup/1");
    }
}
