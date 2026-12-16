//! Length-prefixed frames: what travels on a session's streams.
//!
//! ```text
//! u32 LE length (of what follows) | u8 kind | body
//! kind 1: a control message (UTF-8 JSON, see crate::messages)
//! kind 2: a media unit: u8 version | u8 media | u16 flags | u32 track |
//!         u64 seq | i64 time_us | i64 pts_ns | i64 dts_ns | payload
//! ```
//!
//! All integers little-endian; a missing timestamp is `i64::MIN`. On QUIC the
//! control stream carries messages and each unidirectional media stream starts
//! with a [`Chunk`](crate::messages::Chunk) message, then units of that one
//! track. On TLS over TCP everything shares the one stream: a chunk message
//! precedes each run of one track's units, and the recorder pings at least
//! every 5 s (TCP has no idle timeout of its own; the ingest gives up after
//! 20 s of silence).
//!
//! A [sealed track](crate::messages::TrackKind::Sealed)'s units
//! ([`MediaKind::Sealed`]) carry one [`SealedPiece`] each as their payload:
//!
//! ```text
//! u8 part | u32 object | rest
//! part 1, an object starts: u16 key length | object key (UTF-8) | sealed header (128 bytes)
//! part 2, a sealed chunk:   u32 index | ciphertext (tag included); flags::LAST on the last
//! part 3, the manifest:     JSON (crate::messages::SealedManifest)
//! ```
use crate::{
    messages::SealedManifest,
    seal::{HEADER_BYTES, TAG_BYTES},
};
use std::io::{self, Read};

/// Largest control message either side accepts.
pub const MAX_MESSAGE_BYTES: usize = 256 * 1024;
/// Largest media unit (a 4K keyframe fits several times over).
pub const MAX_MEDIA_BYTES: usize = 16 * 1024 * 1024;
/// Size of the length prefix.
pub const PREFIX_BYTES: usize = 4;

const KIND_MESSAGE: u8 = 1;
const KIND_MEDIA: u8 = 2;
const MEDIA_VERSION: u8 = 1;
const MEDIA_HEADER_BYTES: usize = 40;
const MAX_BODY_BYTES: usize = 1 + MEDIA_HEADER_BYTES + MAX_MEDIA_BYTES;
const NO_TIME: i64 = i64::MIN;

/// What a unit carries.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MediaKind {
    /// One video access unit, Annex-B, parameter sets before every keyframe.
    Video = 1,
    /// One sound frame as the camera sent it (AAC raw, G.711, Opus, PCM).
    Audio = 2,
    /// One [`SealedPiece`] of a sealed track (protocol 2). Sent only on a
    /// track the ingest opened as sealed: a peer before protocol 2 refuses
    /// such a track, and would take a unit of this kind as malformed.
    Sealed = 3,
}

/// Unit flags.
pub mod flags {
    /// A keyframe: decoding can start here (every sound unit sets it).
    pub const KEYFRAME: u16 = 1;
    /// The first unit after lost units or a new camera connection: timestamps
    /// may start again, and a file should not join it to what came before.
    pub const DISCONTINUITY: u16 = 2;
    /// On a [sealed chunk](super::SealedPiece::Chunk): the object's last
    /// chunk, sealed as last. Set on no other unit.
    pub const LAST: u16 = 4;
}

/// One compressed unit of a backed-up track, unchanged from the camera.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MediaUnit {
    pub media: MediaKind,
    pub flags: u16,
    /// The track, as numbered by the recorder's `OpenTrack` in this session.
    pub track: u32,
    /// The unit's number in its track's epoch: 1, 2, 3… with no gaps, so the
    /// ingest can confirm ranges and a resent unit is recognised.
    pub seq: u64,
    /// When the recorder received it, µs since the Unix epoch (UTC, the
    /// recorder's clock; `Hello.clock_offset_ms` says how far that is off).
    pub time_us: i64,
    /// Presentation and decoding times on the stream's own timeline, ns.
    pub pts_ns: Option<u64>,
    pub dts_ns: Option<u64>,
    pub data: Vec<u8>,
}

impl MediaUnit {
    pub fn keyframe(&self) -> bool {
        self.flags & flags::KEYFRAME != 0
    }
    pub fn discontinuity(&self) -> bool {
        self.flags & flags::DISCONTINUITY != 0
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum Frame {
    /// A control message's JSON, decoded by [`crate::messages`].
    Message(Vec<u8>),
    Media(MediaUnit),
}

/// The body length a 4-byte prefix announces, checked against the limits.
pub fn body_length(prefix: [u8; PREFIX_BYTES]) -> io::Result<usize> {
    let length = u32::from_le_bytes(prefix) as usize;
    if length == 0 || length > MAX_BODY_BYTES {
        return Err(invalid("frame length out of range"));
    }
    Ok(length)
}

/// Decode a body of the length [`body_length`] gave.
pub fn decode_body(body: &[u8]) -> io::Result<Frame> {
    let (&kind, rest) = body.split_first().ok_or_else(|| invalid("empty frame"))?;
    match kind {
        KIND_MESSAGE => {
            if rest.len() > MAX_MESSAGE_BYTES {
                return Err(invalid("message too large"));
            }
            Ok(Frame::Message(rest.to_vec()))
        }
        KIND_MEDIA => decode_media(rest).map(Frame::Media),
        _ => Err(invalid("unknown frame kind")),
    }
}

/// Read one frame. `UnexpectedEof` at a frame boundary: the peer closed.
pub fn read_frame(input: &mut impl Read) -> io::Result<Frame> {
    let mut prefix = [0u8; PREFIX_BYTES];
    input.read_exact(&mut prefix)?;
    let mut body = vec![0u8; body_length(prefix)?];
    input.read_exact(&mut body)?;
    decode_body(&body)
}

/// Append one encoded frame to `output`.
pub fn encode_frame(output: &mut Vec<u8>, frame: &Frame) -> io::Result<()> {
    match frame {
        Frame::Message(message) => encode_message(output, message),
        Frame::Media(unit) => encode_media(output, unit),
    }
}

/// Append one control message's frame.
pub fn encode_message(output: &mut Vec<u8>, message: &[u8]) -> io::Result<()> {
    if message.len() > MAX_MESSAGE_BYTES {
        return Err(invalid("message too large"));
    }
    output.extend_from_slice(&((message.len() + 1) as u32).to_le_bytes());
    output.push(KIND_MESSAGE);
    output.extend_from_slice(message);
    Ok(())
}

/// Append one media unit's frame.
pub fn encode_media(output: &mut Vec<u8>, unit: &MediaUnit) -> io::Result<()> {
    if unit.data.len() > MAX_MEDIA_BYTES {
        return Err(invalid("media unit too large"));
    }
    let length = 1 + MEDIA_HEADER_BYTES + unit.data.len();
    output.reserve(PREFIX_BYTES + length);
    output.extend_from_slice(&(length as u32).to_le_bytes());
    output.push(KIND_MEDIA);
    output.push(MEDIA_VERSION);
    output.push(unit.media as u8);
    output.extend_from_slice(&unit.flags.to_le_bytes());
    output.extend_from_slice(&unit.track.to_le_bytes());
    output.extend_from_slice(&unit.seq.to_le_bytes());
    output.extend_from_slice(&unit.time_us.to_le_bytes());
    output.extend_from_slice(&time_to_wire(unit.pts_ns).to_le_bytes());
    output.extend_from_slice(&time_to_wire(unit.dts_ns).to_le_bytes());
    output.extend_from_slice(&unit.data);
    Ok(())
}

/// `N` bytes at `at`, or an error when the header is shorter.
fn bytes_at<const N: usize>(body: &[u8], at: usize) -> io::Result<[u8; N]> {
    at.checked_add(N)
        .and_then(|end| body.get(at..end))
        .and_then(|slice| <[u8; N]>::try_from(slice).ok())
        .ok_or_else(|| invalid("media header too short"))
}

fn decode_media(body: &[u8]) -> io::Result<MediaUnit> {
    let (header, data) = body
        .split_at_checked(MEDIA_HEADER_BYTES)
        .ok_or_else(|| invalid("media header too short"))?;
    let [version, kind] = bytes_at::<2>(header, 0)?;
    if version != MEDIA_VERSION {
        return Err(invalid("unknown media header version"));
    }
    let media = match kind {
        1 => MediaKind::Video,
        2 => MediaKind::Audio,
        3 => MediaKind::Sealed,
        _ => return Err(invalid("unknown media kind")),
    };
    Ok(MediaUnit {
        media,
        flags: u16::from_le_bytes(bytes_at(header, 2)?),
        track: u32::from_le_bytes(bytes_at(header, 4)?),
        seq: u64::from_le_bytes(bytes_at(header, 8)?),
        time_us: i64::from_le_bytes(bytes_at(header, 16)?),
        pts_ns: time_from_wire(i64::from_le_bytes(bytes_at(header, 24)?)),
        dts_ns: time_from_wire(i64::from_le_bytes(bytes_at(header, 32)?)),
        data: data.to_vec(),
    })
}

/// Longest object key a sealed piece carries (an object store's key limit).
pub const MAX_OBJECT_KEY_BYTES: usize = 1024;
/// Largest manifest a sealed piece carries (one is a few hundred bytes).
pub const MAX_MANIFEST_BYTES: usize = 4096;
/// A chunk piece's bytes before its ciphertext: part, object, index.
const CHUNK_PIECE_HEADER: usize = 1 + 4 + 4;
/// Largest plaintext chunk a sealed track may declare
/// ([`SealedFormat::chunk_bytes`](crate::messages::SealedFormat::chunk_bytes)):
/// each sealed chunk travels in one unit.
pub const MAX_SEALED_CHUNK_BYTES: u32 = (MAX_MEDIA_BYTES - CHUNK_PIECE_HEADER - TAG_BYTES) as u32;

const PART_START: u8 = 1;
const PART_CHUNK: u8 = 2;
const PART_MANIFEST: u8 = 3;

/// One piece of a sealed object: the payload of a [`MediaKind::Sealed`]
/// unit (layout in the module docs). An object is sent as its start, its
/// chunks by index from 0, then its manifest; `object` is the recorder's
/// number for it in the track's epoch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SealedPiece {
    /// An object starts: its full key (under the track's
    /// [`object_prefix`](crate::messages::TrackOpened::object_prefix)) and its
    /// first bytes, the NWSEAL2 header.
    Start {
        object: u32,
        object_key: String,
        header: [u8; HEADER_BYTES],
    },
    /// Sealed chunk `index` of the object, GCM tag included; `last` (the
    /// unit's [`flags::LAST`]) ends the object.
    Chunk {
        object: u32,
        index: u32,
        last: bool,
        ciphertext: Vec<u8>,
    },
    /// What the ended object holds, in the clear.
    Manifest {
        object: u32,
        manifest: SealedManifest,
    },
}

impl SealedPiece {
    pub fn object(&self) -> u32 {
        match self {
            Self::Start { object, .. }
            | Self::Chunk { object, .. }
            | Self::Manifest { object, .. } => *object,
        }
    }

    /// The unit flags the piece needs: [`flags::LAST`] on a last chunk. The
    /// sender may add others.
    pub fn flags(&self) -> u16 {
        match self {
            Self::Chunk { last: true, .. } => flags::LAST,
            _ => 0,
        }
    }

    /// The piece as a unit of `track` (no stream times: the objects carry
    /// their own).
    pub fn to_unit(&self, track: u32, seq: u64, time_us: i64) -> io::Result<MediaUnit> {
        Ok(MediaUnit {
            media: MediaKind::Sealed,
            flags: self.flags(),
            track,
            seq,
            time_us,
            pts_ns: None,
            dts_ns: None,
            data: self.encode()?,
        })
    }

    /// The piece of a sealed unit.
    pub fn from_unit(unit: &MediaUnit) -> io::Result<Self> {
        if unit.media != MediaKind::Sealed {
            return Err(invalid("not a sealed unit"));
        }
        Self::decode(unit.flags, &unit.data)
    }

    /// The unit payload; an error when the piece breaks the limits.
    pub fn encode(&self) -> io::Result<Vec<u8>> {
        let mut out = Vec::new();
        match self {
            Self::Start {
                object,
                object_key,
                header,
            } => {
                let key = object_key.as_bytes();
                let length = u16::try_from(key.len())
                    .ok()
                    .filter(|_| (1..=MAX_OBJECT_KEY_BYTES).contains(&key.len()))
                    .ok_or_else(|| invalid("object key length out of range"))?;
                check_header(header)?;
                out.reserve(1 + 4 + 2 + key.len() + HEADER_BYTES);
                out.push(PART_START);
                out.extend_from_slice(&object.to_le_bytes());
                out.extend_from_slice(&length.to_le_bytes());
                out.extend_from_slice(key);
                out.extend_from_slice(header);
            }
            Self::Chunk {
                object,
                index,
                ciphertext,
                ..
            } => {
                if ciphertext.len() < TAG_BYTES {
                    return Err(invalid("sealed chunk shorter than its tag"));
                }
                if CHUNK_PIECE_HEADER + ciphertext.len() > MAX_MEDIA_BYTES {
                    return Err(invalid("sealed chunk too large"));
                }
                out.reserve(CHUNK_PIECE_HEADER + ciphertext.len());
                out.push(PART_CHUNK);
                out.extend_from_slice(&object.to_le_bytes());
                out.extend_from_slice(&index.to_le_bytes());
                out.extend_from_slice(ciphertext);
            }
            Self::Manifest { object, manifest } => {
                check_manifest(manifest)?;
                let json = crate::messages::encode(manifest);
                if json.len() > MAX_MANIFEST_BYTES {
                    return Err(invalid("manifest too large"));
                }
                out.reserve(1 + 4 + json.len());
                out.push(PART_MANIFEST);
                out.extend_from_slice(&object.to_le_bytes());
                out.extend_from_slice(&json);
            }
        }
        Ok(out)
    }

    /// The piece a sealed unit with `unit_flags` carries in `payload`.
    pub fn decode(unit_flags: u16, payload: &[u8]) -> io::Result<Self> {
        let mut rest = payload;
        let [part] = take::<1>(&mut rest)?;
        let object = u32::from_le_bytes(take(&mut rest)?);
        let piece = match part {
            PART_START => {
                let length = usize::from(u16::from_le_bytes(take(&mut rest)?));
                if !(1..=MAX_OBJECT_KEY_BYTES).contains(&length) {
                    return Err(invalid("object key length out of range"));
                }
                let (key, header) = rest
                    .split_at_checked(length)
                    .ok_or_else(|| invalid("sealed piece too short"))?;
                let object_key = std::str::from_utf8(key)
                    .map_err(|_| invalid("object key is not UTF-8"))?
                    .to_owned();
                let header = <[u8; HEADER_BYTES]>::try_from(header)
                    .map_err(|_| invalid("sealed header is not 128 bytes"))?;
                check_header(&header)?;
                Self::Start {
                    object,
                    object_key,
                    header,
                }
            }
            PART_CHUNK => {
                let index = u32::from_le_bytes(take(&mut rest)?);
                if rest.len() < TAG_BYTES {
                    return Err(invalid("sealed chunk shorter than its tag"));
                }
                Self::Chunk {
                    object,
                    index,
                    last: unit_flags & flags::LAST != 0,
                    ciphertext: rest.to_vec(),
                }
            }
            PART_MANIFEST => {
                if rest.len() > MAX_MANIFEST_BYTES {
                    return Err(invalid("manifest too large"));
                }
                let manifest: SealedManifest =
                    crate::messages::decode(rest).map_err(|_| invalid("malformed manifest"))?;
                check_manifest(&manifest)?;
                Self::Manifest { object, manifest }
            }
            _ => return Err(invalid("unknown sealed piece part")),
        };
        if unit_flags & flags::LAST != 0 && !matches!(piece, Self::Chunk { .. }) {
            return Err(invalid("only a sealed chunk can be last"));
        }
        Ok(piece)
    }
}

/// The next `N` bytes of `rest`, moving past them.
fn take<const N: usize>(rest: &mut &[u8]) -> io::Result<[u8; N]> {
    let (head, tail) = rest
        .split_first_chunk::<N>()
        .ok_or_else(|| invalid("sealed piece too short"))?;
    *rest = tail;
    Ok(*head)
}

fn check_header(header: &[u8; HEADER_BYTES]) -> io::Result<()> {
    if header.starts_with(crate::seal::MAGIC) {
        Ok(())
    } else {
        Err(invalid("not a sealed object header"))
    }
}

fn check_manifest(manifest: &SealedManifest) -> io::Result<()> {
    if manifest.end_us < manifest.start_us {
        return Err(invalid("manifest ends before it starts"));
    }
    if manifest.complete && manifest.chunks == 0 {
        return Err(invalid("a complete object has a last chunk"));
    }
    Ok(())
}

fn time_to_wire(time: Option<u64>) -> i64 {
    time.and_then(|t| i64::try_from(t).ok()).unwrap_or(NO_TIME)
}

fn time_from_wire(time: i64) -> Option<u64> {
    u64::try_from(time).ok()
}

fn invalid(what: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, what)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::messages::{encode, Codec};

    fn unit(media: MediaKind) -> MediaUnit {
        MediaUnit {
            media,
            flags: flags::KEYFRAME | flags::DISCONTINUITY,
            track: 7,
            seq: 1234,
            time_us: 1_762_500_000_000_000,
            pts_ns: Some(40_000_000),
            dts_ns: None,
            data: vec![0, 0, 0, 1, 0x65, 1, 2, 3],
        }
    }

    #[test]
    fn frames_round_trip() {
        let frames = [
            Frame::Message(br#"{"type":"ping","at_ms":1}"#.to_vec()),
            Frame::Media(unit(MediaKind::Video)),
            Frame::Media(unit(MediaKind::Audio)),
        ];
        let mut wire = Vec::new();
        for frame in &frames {
            encode_frame(&mut wire, frame).unwrap();
        }
        let mut input = wire.as_slice();
        for frame in &frames {
            assert_eq!(&read_frame(&mut input).unwrap(), frame);
        }
        let end = read_frame(&mut input).unwrap_err();
        assert_eq!(end.kind(), io::ErrorKind::UnexpectedEof);
    }

    #[test]
    fn the_media_header_layout_is_fixed() {
        let mut wire = Vec::new();
        encode_frame(&mut wire, &Frame::Media(unit(MediaKind::Audio))).unwrap();
        assert_eq!(&wire[0..4], &(1u32 + 40 + 8).to_le_bytes());
        assert_eq!(wire[4], KIND_MEDIA);
        assert_eq!(&wire[5..7], &[1, 2]);
        assert_eq!(&wire[7..9], &3u16.to_le_bytes());
        assert_eq!(&wire[9..13], &7u32.to_le_bytes());
        assert_eq!(&wire[13..21], &1234u64.to_le_bytes());
        assert_eq!(&wire[37..45], &i64::MIN.to_le_bytes());
    }

    #[test]
    fn malformed_frames_are_refused() {
        for wire in [
            vec![0, 0, 0, 0],
            vec![2, 0, 0, 0, 9, 0],
            vec![5, 0, 0, 0, KIND_MEDIA, 1, 1, 0, 0],
            (u32::MAX).to_le_bytes().to_vec(),
        ] {
            let error = read_frame(&mut wire.as_slice()).unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::InvalidData, "{wire:?}");
        }
        let mut wire = Vec::new();
        encode_frame(&mut wire, &Frame::Media(unit(MediaKind::Video))).unwrap();
        wire[5] = 2;
        assert!(
            read_frame(&mut wire.as_slice()).is_err(),
            "unknown header version"
        );
        let too_big = vec![b' '; MAX_MESSAGE_BYTES + 1];
        assert!(encode_message(&mut Vec::new(), &too_big).is_err());
    }

    fn hex(bytes: &[u8]) -> String {
        crate::ticket::hex(bytes)
    }

    /// Protocol 1's units, as recorders in use send them (fixed bytes
    /// written from the layout in the module docs).
    #[test]
    fn protocol_1_units_keep_their_bytes() {
        let video = MediaUnit {
            media: MediaKind::Video,
            flags: flags::KEYFRAME,
            track: 1,
            seq: 2,
            time_us: 3,
            pts_ns: Some(4),
            dts_ns: None,
            data: vec![0, 0, 0, 1, 0x65],
        };
        let mut wire = Vec::new();
        encode_frame(&mut wire, &Frame::Media(video.clone())).unwrap();
        // Length (1 + 40 + 5), media unit, header version, video, KEYFRAME,
        // track, seq, time_us, pts, no dts, data.
        let expected = [
            "2e000000",
            "02",
            "01",
            "01",
            "0100",
            "01000000",
            "0200000000000000",
            "0300000000000000",
            "0400000000000000",
            "0000000000000080",
            "0000000165",
        ]
        .concat();
        assert_eq!(hex(&wire), expected);
        assert_eq!(
            read_frame(&mut wire.as_slice()).unwrap(),
            Frame::Media(video)
        );
        assert_eq!(flags::LAST & (flags::KEYFRAME | flags::DISCONTINUITY), 0);
    }

    fn header() -> [u8; HEADER_BYTES] {
        let mut header = [0x5a; HEADER_BYTES];
        header[..8].copy_from_slice(crate::seal::MAGIC);
        header
    }

    fn manifest() -> SealedManifest {
        SealedManifest {
            start_us: 1_797_120_000_000_000,
            end_us: 1_797_120_060_000_000,
            frames: 1500,
            codec: Codec::H264,
            width: 1920,
            height: 1080,
            sound: true,
            chunks: 4,
            complete: true,
        }
    }

    fn pieces() -> Vec<SealedPiece> {
        vec![
            SealedPiece::Start {
                object: 7,
                object_key: "backup/org-1/cam-1/2026-12-13/000000Z-0123456789abcdef-o7.mp4".into(),
                header: header(),
            },
            SealedPiece::Chunk {
                object: 7,
                index: 0,
                last: false,
                ciphertext: vec![0xc1; 16_384 + TAG_BYTES],
            },
            SealedPiece::Chunk {
                object: 7,
                index: 3,
                last: true,
                ciphertext: vec![0xc2; TAG_BYTES],
            },
            SealedPiece::Manifest {
                object: 7,
                manifest: manifest(),
            },
        ]
    }

    #[test]
    fn sealed_pieces_round_trip_as_units() {
        let mut wire = Vec::new();
        for (seq, piece) in (1..).zip(pieces()) {
            let mut unit = piece.to_unit(3, seq, 1_797_120_000_000_000).unwrap();
            unit.flags |= flags::DISCONTINUITY; // the sender's own flags stay
            assert_eq!(SealedPiece::from_unit(&unit).unwrap(), piece);
            encode_frame(&mut wire, &Frame::Media(unit)).unwrap();
        }
        let mut input = wire.as_slice();
        for (seq, piece) in (1..).zip(pieces()) {
            let Frame::Media(unit) = read_frame(&mut input).unwrap() else {
                panic!("not a unit");
            };
            assert_eq!(unit.media, MediaKind::Sealed);
            assert_eq!((unit.track, unit.seq), (3, seq));
            assert_eq!((unit.pts_ns, unit.dts_ns), (None, None));
            assert_eq!(unit.flags & flags::LAST != 0, piece.flags() == flags::LAST);
            assert_eq!(SealedPiece::from_unit(&unit).unwrap().object(), 7);
            assert_eq!(SealedPiece::from_unit(&unit).unwrap(), piece);
        }
        assert!(input.is_empty());

        // The largest chunk a track may declare fits in one unit.
        let largest = SealedPiece::Chunk {
            object: 0,
            index: u32::MAX,
            last: true,
            ciphertext: vec![0; MAX_SEALED_CHUNK_BYTES as usize + TAG_BYTES],
        };
        let unit = largest.to_unit(1, 1, 0).unwrap();
        assert_eq!(unit.data.len(), MAX_MEDIA_BYTES);
        let mut wire = Vec::new();
        encode_frame(&mut wire, &Frame::Media(unit)).unwrap();
        let Frame::Media(unit) = read_frame(&mut wire.as_slice()).unwrap() else {
            panic!("not a unit");
        };
        assert_eq!(SealedPiece::from_unit(&unit).unwrap(), largest);
    }

    #[test]
    fn the_sealed_piece_layout_is_fixed() {
        let start = SealedPiece::Start {
            object: 0x0102_0304,
            object_key: "k/a.mp4".into(),
            header: header(),
        };
        let wire = start.encode().unwrap();
        // Part, object, key length, key.
        assert_eq!(hex(&wire[..14]), "010403020107006b2f612e6d7034");
        assert_eq!(&wire[14..], &header()[..]);

        let chunk = SealedPiece::Chunk {
            object: 1,
            index: 0x0a0b_0c0d,
            last: true,
            ciphertext: (0..16).collect(),
        };
        assert_eq!(chunk.flags(), flags::LAST);
        assert_eq!(
            hex(&chunk.encode().unwrap()),
            "02010000000d0c0b0a000102030405060708090a0b0c0d0e0f"
        );

        let manifest = SealedPiece::Manifest {
            object: 2,
            manifest: manifest(),
        };
        let wire = manifest.encode().unwrap();
        assert_eq!(&wire[..5], &[3, 2, 0, 0, 0]);
        assert_eq!(std::str::from_utf8(&wire[5..]).unwrap(), MANIFEST_JSON);
    }

    const MANIFEST_JSON: &str = concat!(
        r#"{"start_us":1797120000000000,"end_us":1797120060000000,"frames":1500,"#,
        r#""codec":"h264","width":1920,"height":1080,"sound":true,"#,
        r#""chunks":4,"complete":true}"#
    );

    #[test]
    fn malformed_sealed_pieces_are_refused() {
        let start = pieces()[0].encode().unwrap();
        let chunk = pieces()[1].encode().unwrap();
        let refuse = |why: &str, payload: &[u8]| {
            let error = SealedPiece::decode(0, payload).unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::InvalidData, "{why}");
        };
        refuse("empty", &[]);
        refuse("no object", &[2, 0, 0]);
        refuse("unknown part", &[&[4][..], &chunk[1..]].concat());
        refuse("part 0", &[&[0][..], &chunk[1..]].concat());
        refuse("no key length", &[1, 0, 0, 0, 0, 7]);
        refuse("key cut off", &start[..20]);
        refuse("header cut off", &start[..start.len() - 1]);
        refuse("bytes after the header", &[&start[..], &[0][..]].concat());
        refuse("no index", &[2, 0, 0, 0, 0, 1, 2]);
        let short = &chunk[..CHUNK_PIECE_HEADER + TAG_BYTES - 1];
        refuse("shorter than a tag", short);

        // Keys: none, too long, not UTF-8; a header that is not one.
        let with_key = |key: &[u8], header: &[u8]| {
            let length = u16::try_from(key.len()).unwrap().to_le_bytes();
            [&[1, 0, 0, 0, 0][..], &length[..], key, header].concat()
        };
        assert!(SealedPiece::decode(0, &with_key(b"k", &header())).is_ok());
        refuse("empty key", &with_key(b"", &header()));
        let long = vec![b'k'; MAX_OBJECT_KEY_BYTES + 1];
        refuse("oversized key", &with_key(&long, &header()));
        refuse("key not UTF-8", &with_key(&[0xff], &header()));
        refuse("not a header", &with_key(b"k", &[0; HEADER_BYTES]));

        // Manifests: not JSON, missing fields, not possible, too large.
        let with_json = |json: &[u8]| [&[3, 0, 0, 0, 0][..], json].concat();
        let good = with_json(MANIFEST_JSON.as_bytes());
        assert!(SealedPiece::decode(0, &good).is_ok());
        refuse("not JSON", &with_json(b"{"));
        refuse("incomplete", &with_json(br#"{"start_us":1}"#));
        let backwards = SealedManifest {
            end_us: 0,
            ..manifest()
        };
        refuse("backwards", &with_json(&encode(&backwards)));
        let chunkless = SealedManifest {
            chunks: 0,
            ..manifest()
        };
        refuse("no chunks", &with_json(&encode(&chunkless)));
        let large = vec![b' '; MAX_MANIFEST_BYTES + 1];
        refuse("manifest too large", &with_json(&large));

        // Only a chunk may be last.
        assert!(SealedPiece::decode(flags::LAST, &chunk).is_ok());
        assert!(SealedPiece::decode(flags::LAST, &start).is_err());
        let manifest_wire = pieces()[3].encode().unwrap();
        assert!(SealedPiece::decode(flags::LAST, &manifest_wire).is_err());

        // Not a sealed unit.
        let mut unit = pieces()[1].to_unit(1, 1, 0).unwrap();
        unit.media = MediaKind::Video;
        assert!(SealedPiece::from_unit(&unit).is_err());

        // What cannot be decoded is not encoded either.
        let refused = [
            SealedPiece::Start {
                object: 0,
                object_key: String::new(),
                header: header(),
            },
            SealedPiece::Start {
                object: 0,
                object_key: "k".repeat(MAX_OBJECT_KEY_BYTES + 1),
                header: header(),
            },
            SealedPiece::Start {
                object: 0,
                object_key: "k".into(),
                header: [0; HEADER_BYTES],
            },
            SealedPiece::Chunk {
                object: 0,
                index: 0,
                last: true,
                ciphertext: vec![0; TAG_BYTES - 1],
            },
            SealedPiece::Chunk {
                object: 0,
                index: 0,
                last: false,
                ciphertext: vec![0; MAX_SEALED_CHUNK_BYTES as usize + TAG_BYTES + 1],
            },
            SealedPiece::Manifest {
                object: 0,
                manifest: SealedManifest {
                    end_us: 0,
                    ..manifest()
                },
            },
        ];
        for (case, piece) in refused.iter().enumerate() {
            assert!(piece.encode().is_err(), "case {case}");
        }
        let longest = SealedPiece::Start {
            object: 0,
            object_key: "k".repeat(MAX_OBJECT_KEY_BYTES),
            header: header(),
        };
        assert!(longest.encode().is_ok(), "the longest key");
    }

    #[test]
    fn sealed_units_have_their_own_kind() {
        let mut wire = Vec::new();
        let unit = pieces()[1].to_unit(1, 1, 0).unwrap();
        encode_frame(&mut wire, &Frame::Media(unit)).unwrap();
        assert_eq!(wire[6], 3, "MediaKind::Sealed");
        wire[6] = 4;
        assert!(read_frame(&mut wire.as_slice()).is_err(), "still unknown");
    }
}
