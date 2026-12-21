//! Control messages: JSON objects tagged by `type`.
//!
//! A type a side does not know decodes as `Unknown` and is ignored, so either
//! side may add messages; unknown fields are ignored too.
use crate::ranges::SeqRange;
use serde::{de::DeserializeOwned, Deserialize, Serialize};

/// Recorder → ingest.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ClientMessage {
    Hello(Hello),
    /// A fresh ticket for the same recorder, before the current one expires
    /// (plans change, so tickets are short-lived).
    Renew(Renew),
    OpenTrack(OpenTrack),
    CloseTrack(CloseTrack),
    Gap(Gap),
    Ping(Ping),
    /// Starts each QUIC media stream; on TLS over TCP, says which track the
    /// units that follow on the shared stream belong to.
    Chunk(Chunk),
    /// The recorder is stopping backup: the ingest finishes its files.
    Bye,
    #[serde(other)]
    Unknown,
}

/// Ingest → recorder.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ServerMessage {
    Welcome(Welcome),
    /// The session is refused or ended; the connection closes after it.
    Refused(Refused),
    TicketAccepted(TicketAccepted),
    TrackOpened(TrackOpened),
    TrackRefused(TrackRefused),
    Ack(Ack),
    /// This ingest is being drained: reconnect through the portal's
    /// assignment, after `retry_after_ms`, resending what is not confirmed.
    Move(Move),
    Pong(Ping),
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Hello {
    pub protocol: u32,
    /// The portal's [ticket](crate::ticket::Ticket), as issued.
    pub ticket: String,
    /// The recorder's Ed25519 signature (hex) of
    /// [`hello_payload`](crate::ticket::hello_payload).
    pub signature: String,
    /// The recorder's version, for the ingest's logs.
    #[serde(default)]
    pub recorder: String,
    /// The cloud's clock minus the recorder's, as the recorder learned it.
    #[serde(default)]
    pub clock_offset_ms: i64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Renew {
    pub ticket: String,
    /// Signature of [`renew_payload`](crate::ticket::renew_payload).
    pub signature: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct OpenTrack {
    /// The recorder's number for this track in this session (units carry it).
    pub track: u32,
    pub camera_id: String,
    pub kind: TrackKind,
    /// Chosen by the recorder when it starts backing up this track (random,
    /// new after a restart). `(camera, kind, epoch)` names a run of units
    /// across reconnects and ingests; their `seq` count within it.
    pub epoch: u64,
    pub format: TrackFormat,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TrackKind {
    Video,
    Audio,
    /// A camera's footage sealed on the recorder (protocol 2): units of
    /// [`MediaKind::Sealed`](crate::frame::MediaKind::Sealed), the format in
    /// [`TrackFormat::sealed`]. A peer without it reads `Unknown` (an ingest
    /// refuses the track as an unsupported codec).
    Sealed,
    #[serde(other)]
    Unknown,
}

/// A track's format. Without [`sealed`](Self::sealed) it is the JSON
/// recorders before protocol 2 send, byte for byte.
///
/// Not `Eq`: a sealed format's `fps` is a float.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TrackFormat {
    /// The video's codec (for a sealed track, the codec inside the objects).
    pub codec: Codec,
    /// Video size as the recorder knows it; the ingest reads the SPS itself
    /// (except in a sealed track, where it has only this).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub width: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub height: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sample_rate: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub channels: Option<u8>,
    /// Codec configuration where units do not carry it (AAC's
    /// AudioSpecificConfig), base64.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub codec_data: Option<String>,
    /// How a [sealed track](TrackKind::Sealed) is sealed; absent for every
    /// other kind.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sealed: Option<SealedFormat>,
}

/// What a sealed track's objects are, declared when it opens: the ingest
/// cannot read them.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SealedFormat {
    pub scheme: SealedScheme,
    /// Plaintext bytes per sealed chunk (the objects' headers say it too).
    /// At most [`MAX_SEALED_CHUNK_BYTES`](crate::frame::MAX_SEALED_CHUNK_BYTES),
    /// so a chunk fits in one unit.
    pub chunk_bytes: u32,
    /// Pictures a second, as the recorder measures them: the ingest cannot
    /// count pictures in ciphertext (plan limits, status).
    pub fps: f64,
    /// Whether the objects hold the camera's sound too (a sealed track has no
    /// separate sound track); the grant must allow sound.
    pub sound: bool,
}

/// How a sealed track's objects are made.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SealedScheme {
    /// Fragmented MP4 (video, and AAC sound when declared) sealed as it is
    /// written in the NWSEAL2 format ([`crate::seal`]), one object per
    /// minute or less.
    #[serde(rename = "nwseal2-fmp4")]
    Nwseal2Fmp4,
    /// A scheme this side does not know.
    #[serde(other)]
    Unknown,
}

/// What an ended sealed object holds, sent in the clear in its
/// [manifest piece](crate::frame::SealedPiece::Manifest): what the ingest
/// reports and plays back from (no footage, nothing the portal does not
/// already know from the camera's inventory).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SealedManifest {
    /// Its first keyframe's arrival, µs since the Unix epoch (the
    /// recorder's clock).
    pub start_us: i64,
    /// `start_us` plus how long its pictures last.
    pub end_us: i64,
    /// Pictures in it.
    pub frames: u64,
    pub codec: Codec,
    pub width: u32,
    pub height: u32,
    /// Whether it holds sound.
    pub sound: bool,
    /// Sealed chunks the object has, its last one included when `complete`:
    /// the ingest knows when it holds them all.
    pub chunks: u64,
    /// Ended with its seek index and a chunk sealed as last; false: cut
    /// short (it opens up to its last chunk, and says so).
    pub complete: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Codec {
    H264,
    H265,
    Aac,
    Opus,
    /// G.711 µ-law.
    Pcmu,
    /// G.711 A-law.
    Pcma,
    #[serde(other)]
    Unknown,
}

impl Codec {
    pub fn is_video(self) -> bool {
        matches!(self, Codec::H264 | Codec::H265)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CloseTrack {
    pub track: u32,
}

/// Units the recorder will never send: lost before it got them, dropped when
/// its outage folder filled, or given up because they are older than the
/// camera's backup window. The next unit after a gap is a DISCONTINUITY.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Gap {
    pub track: u32,
    /// Unit numbers given up, when any had been numbered.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seqs: Option<SeqRange>,
    /// The time the gap covers (recorder clock, µs since the Unix epoch).
    pub from_time_us: i64,
    pub to_time_us: i64,
    pub reason: GapReason,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GapReason {
    /// The camera's connection was lost.
    CameraLost,
    /// The recorder could not keep up (its queue overflowed).
    Overflow,
    /// The outage folder was full.
    OutageFull,
    /// Older than the backup window: the cloud would delete it at once.
    Expired,
    /// The camera is backed up as event clips
    /// ([`BackupMode::Events`](crate::ticket::BackupMode::Events)): nothing
    /// happened in this time, so none of it is sent. Such a gap names no unit
    /// numbers (none were given up); a peer without it reads `Unknown`.
    BetweenEvents,
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Ping {
    pub at_ms: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Welcome {
    pub session_id: String,
    pub server_time_ms: i64,
    /// How often the ingest confirms durable units.
    pub ack_interval_ms: u32,
    /// Tracks this session may open.
    pub max_tracks: u32,
    /// The ingest's signature (hex, `nw_service_protocol::instance_proof_payload`
    /// of the ticket and this connection) with its catalog key.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instance_proof: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Refused {
    pub code: RefusalCode,
    /// Plain words for logs and the recorder's status line.
    pub message: String,
    /// When to try again (through the portal: a new ticket or ingest).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retry_after_ms: Option<u32>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RefusalCode {
    /// A protocol version this ingest does not speak.
    UnsupportedProtocol,
    /// The ticket's signature, audience or times are wrong, or the
    /// recorder's signature does not match its key and this connection.
    BadTicket,
    TicketExpired,
    /// The ingest is full or draining.
    Busy,
    /// The recorder broke the protocol (malformed or unexpected frames).
    Protocol,
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TicketAccepted {
    pub expires_at_ms: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TrackOpened {
    pub track: u32,
    /// What this ingest already holds of `(camera, kind, epoch)` (after a
    /// reconnect to the same ingest); the recorder skips those units.
    #[serde(default)]
    pub durable: Vec<SeqRange>,
    /// For a [sealed track](TrackKind::Sealed): where this ingest keeps the
    /// camera's objects, `"<prefix><org>/<camera>/"`. The recorder names
    /// each object under it ([`crate::object_key::sealed_object_key`]); the
    /// name is bound into the object's sealing. Absent for other tracks and
    /// from ingests before protocol 2 (recorders before it ignore it).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub object_prefix: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TrackRefused {
    pub track: u32,
    pub code: TrackRefusal,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retry_after_ms: Option<u32>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TrackRefusal {
    /// The ticket grants no backup for this camera (or no sound for it).
    NotInPlan,
    /// Larger than the plan allows.
    OverResolution,
    /// More pictures a second than the plan allows.
    OverFrameRate,
    /// More data than the plan allows.
    OverBitrate,
    /// A codec the ingest does not store.
    UnsupportedCodec,
    /// The track number is in use, or too many tracks.
    BadTrack,
    /// The camera's grant requires footage sealed on the recorder, and this
    /// track is not sealed: the recorder must be updated. Recorders before
    /// protocol 2 read `Unknown` and show the message.
    NeedsUpdate,
    #[serde(other)]
    Unknown,
}

/// What the ingest holds safely on disk of a track, as ranges of `seq`; the
/// recorder may forget those units. Each `Ack` carries the full current set.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Ack {
    pub track: u32,
    pub durable: Vec<SeqRange>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Move {
    pub reason: String,
    #[serde(default)]
    pub retry_after_ms: u32,
}

/// The first message of each QUIC media stream (`{"type":"chunk",…}`): the
/// units that follow are of this one track, in order. Live units and an
/// outage backlog travel on separate streams (the backlog at a lower
/// priority). On TLS over TCP, where everything shares one stream, a chunk
/// message comes before each run of one track's units.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Chunk {
    pub track: u32,
    /// True for units sent as they arrive, false for a backlog being caught up.
    pub live: bool,
    /// When the keyframe that started the first unit's picture group arrived
    /// (µs since the Unix epoch), when the run does not start at that
    /// keyframe: the ingest files the run under that keyframe's minute.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gop_start_us: Option<i64>,
}

/// Encode a message as the JSON a [`Frame::Message`](crate::frame::Frame) carries.
pub fn encode<T: Serialize>(message: &T) -> Vec<u8> {
    // Serializing these types cannot fail: they hold no maps with non-string
    // keys and no failing Serialize impls.
    serde_json::to_vec(message).unwrap_or_default()
}

/// Decode a message's JSON.
pub fn decode<T: DeserializeOwned>(json: &[u8]) -> Result<T, serde_json::Error> {
    serde_json::from_slice(json)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn messages_are_tagged_by_type() {
        let open = ClientMessage::OpenTrack(OpenTrack {
            track: 1,
            camera_id: "cam-1".into(),
            kind: TrackKind::Video,
            epoch: 42,
            format: TrackFormat {
                codec: Codec::H265,
                width: Some(1920),
                height: Some(1080),
                sample_rate: None,
                channels: None,
                codec_data: None,
                sealed: None,
            },
        });
        let wire: serde_json::Value = serde_json::from_slice(&encode(&open)).unwrap();
        assert_eq!(
            wire,
            json!({"type": "open_track", "track": 1, "camera_id": "cam-1", "kind": "video",
                   "epoch": 42, "format": {"codec": "h265", "width": 1920, "height": 1080}})
        );
        assert_eq!(decode::<ClientMessage>(&encode(&open)).unwrap(), open);

        let ack = ServerMessage::Ack(Ack {
            track: 1,
            durable: vec![SeqRange(1, 90)],
        });
        assert_eq!(
            String::from_utf8(encode(&ack)).unwrap(),
            r#"{"type":"ack","track":1,"durable":[[1,90]]}"#
        );
        assert_eq!(
            String::from_utf8(encode(&ClientMessage::Bye)).unwrap(),
            r#"{"type":"bye"}"#
        );
    }

    #[test]
    fn unknown_types_values_and_fields_are_tolerated() {
        let future = br#"{"type":"stats","bytes":1}"#;
        assert_eq!(
            decode::<ClientMessage>(future).unwrap(),
            ClientMessage::Unknown
        );
        assert_eq!(
            decode::<ServerMessage>(future).unwrap(),
            ServerMessage::Unknown
        );

        let refusal =
            br#"{"type":"track_refused","track":2,"code":"quota_spent","message":"x","later":1}"#;
        let ServerMessage::TrackRefused(refused) = decode::<ServerMessage>(refusal).unwrap() else {
            panic!("not a refusal");
        };
        assert_eq!(refused.code, TrackRefusal::Unknown);

        let codec = br#"{"codec":"av1"}"#;
        assert_eq!(decode::<TrackFormat>(codec).unwrap().codec, Codec::Unknown);
    }

    /// Time an event-clip camera left out names no unit numbers; a reason a
    /// peer does not know reads as `Unknown`, so older ingests take it.
    #[test]
    fn a_gap_between_event_clips_names_only_its_time() {
        let gap = ClientMessage::Gap(Gap {
            track: 3,
            seqs: None,
            from_time_us: 1_000,
            to_time_us: 9_000,
            reason: GapReason::BetweenEvents,
        });
        assert_eq!(
            String::from_utf8(encode(&gap)).unwrap(),
            r#"{"type":"gap","track":3,"from_time_us":1000,"to_time_us":9000,"reason":"between_events"}"#
        );
        assert_eq!(decode::<ClientMessage>(&encode(&gap)).unwrap(), gap);
        let later =
            br#"{"type":"gap","track":3,"from_time_us":1,"to_time_us":2,"reason":"paused"}"#;
        let ClientMessage::Gap(read) = decode::<ClientMessage>(later).unwrap() else {
            panic!("not a gap");
        };
        assert_eq!((read.reason, read.seqs), (GapReason::Unknown, None));
    }

    #[test]
    fn malformed_messages_are_errors() {
        assert!(decode::<ClientMessage>(b"{}").is_err(), "no type");
        assert!(decode::<ClientMessage>(br#"{"type":"open_track","track":1}"#).is_err());
        assert!(decode::<ServerMessage>(b"[1]").is_err());
    }

    fn video_format() -> TrackFormat {
        TrackFormat {
            codec: Codec::H264,
            width: Some(1920),
            height: Some(1080),
            sample_rate: None,
            channels: None,
            codec_data: None,
            sealed: None,
        }
    }

    fn sealed_open() -> ClientMessage {
        ClientMessage::OpenTrack(OpenTrack {
            track: 3,
            camera_id: "cam-1".into(),
            kind: TrackKind::Sealed,
            epoch: 0x0123_4567_89ab_cdef,
            format: TrackFormat {
                sealed: Some(SealedFormat {
                    scheme: SealedScheme::Nwseal2Fmp4,
                    chunk_bytes: 16_384,
                    fps: 12.5,
                    sound: true,
                }),
                ..video_format()
            },
        })
    }

    const SEALED_OPEN: &str = concat!(
        r#"{"type":"open_track","track":3,"camera_id":"cam-1","kind":"sealed","#,
        r#""epoch":81985529216486895,"format":{"codec":"h264","width":1920,"height":1080,"#,
        r#""sealed":{"scheme":"nwseal2-fmp4","chunk_bytes":16384,"fps":12.5,"sound":true}}}"#
    );

    /// Every message a recorder or ingest before protocol 2 sends or reads
    /// encodes to the same bytes as before it (fixed JSON written from
    /// protocol 1's types), and decodes back.
    #[test]
    fn protocol_1_messages_keep_their_bytes() {
        let hello = ClientMessage::Hello(Hello {
            protocol: crate::PROTOCOL_VERSION,
            ticket: "e30.c2ln".into(),
            signature: "ab01".into(),
            recorder: "0.9.0".into(),
            clock_offset_ms: -42,
        });
        round_trips_as(&hello, HELLO);

        let video = ClientMessage::OpenTrack(OpenTrack {
            track: 1,
            camera_id: "cam-1".into(),
            kind: TrackKind::Video,
            epoch: 0x0123_4567_89ab_cdef,
            format: video_format(),
        });
        round_trips_as(&video, OPEN_VIDEO);

        let sound = ClientMessage::OpenTrack(OpenTrack {
            track: 2,
            camera_id: "cam-1".into(),
            kind: TrackKind::Audio,
            epoch: 7,
            format: TrackFormat {
                codec: Codec::Aac,
                width: None,
                height: None,
                sample_rate: Some(48_000),
                channels: Some(1),
                codec_data: Some("EZA=".into()),
                sealed: None,
            },
        });
        round_trips_as(&sound, OPEN_SOUND);

        let opened = ServerMessage::TrackOpened(TrackOpened {
            track: 1,
            durable: vec![SeqRange(1, 90), SeqRange(95, 100)],
            object_prefix: None,
        });
        round_trips_as(&opened, OPENED);

        let refused = ServerMessage::TrackRefused(TrackRefused {
            track: 2,
            code: TrackRefusal::OverBitrate,
            message: "Over the plan".into(),
            retry_after_ms: Some(60_000),
        });
        round_trips_as(&refused, REFUSED);

        let refused = ServerMessage::TrackRefused(TrackRefused {
            track: 2,
            code: TrackRefusal::NotInPlan,
            message: "No plan".into(),
            retry_after_ms: None,
        });
        round_trips_as(&refused, REFUSED_FOR_NOW);
    }

    /// `message` encodes to exactly `json`, and `json` decodes to it.
    fn round_trips_as<T>(message: &T, json: &str)
    where
        T: Serialize + DeserializeOwned + PartialEq + std::fmt::Debug,
    {
        assert_eq!(String::from_utf8(encode(message)).unwrap(), json);
        assert_eq!(&decode::<T>(json.as_bytes()).unwrap(), message);
    }

    const HELLO: &str = concat!(
        r#"{"type":"hello","protocol":1,"ticket":"e30.c2ln","signature":"ab01","#,
        r#""recorder":"0.9.0","clock_offset_ms":-42}"#
    );
    const OPEN_VIDEO: &str = concat!(
        r#"{"type":"open_track","track":1,"camera_id":"cam-1","kind":"video","#,
        r#""epoch":81985529216486895,"#,
        r#""format":{"codec":"h264","width":1920,"height":1080}}"#
    );
    const OPEN_SOUND: &str = concat!(
        r#"{"type":"open_track","track":2,"camera_id":"cam-1","kind":"audio","epoch":7,"#,
        r#""format":{"codec":"aac","sample_rate":48000,"channels":1,"codec_data":"EZA="}}"#
    );
    const OPENED: &str = r#"{"type":"track_opened","track":1,"durable":[[1,90],[95,100]]}"#;
    const REFUSED: &str = concat!(
        r#"{"type":"track_refused","track":2,"code":"over_bitrate","#,
        r#""message":"Over the plan","retry_after_ms":60000}"#
    );
    const REFUSED_FOR_NOW: &str = concat!(
        r#"{"type":"track_refused","track":2,"code":"not_in_plan","#,
        r#""message":"No plan"}"#
    );

    #[test]
    fn sealed_tracks_round_trip() {
        round_trips_as(&sealed_open(), SEALED_OPEN);

        let opened = ServerMessage::TrackOpened(TrackOpened {
            track: 3,
            durable: vec![],
            object_prefix: Some("backup/org-1/cam-1/".into()),
        });
        round_trips_as(&opened, SEALED_OPENED);

        let refused = ServerMessage::TrackRefused(TrackRefused {
            track: 1,
            code: TrackRefusal::NeedsUpdate,
            message: "Update NeuroWatch to keep backing up".into(),
            retry_after_ms: None,
        });
        round_trips_as(&refused, NEEDS_UPDATE);

        // A scheme from a later version is unknown, not an error.
        let later = br#"{"scheme":"nwseal3-cmaf","chunk_bytes":1,"fps":1,"sound":false}"#;
        let later = decode::<SealedFormat>(later).unwrap();
        assert_eq!(later.scheme, SealedScheme::Unknown);
        // Everything a sealed format declares is required.
        let partial = br#"{"scheme":"nwseal2-fmp4","chunk_bytes":1}"#;
        assert!(decode::<SealedFormat>(partial).is_err());

        let manifest = SealedManifest {
            start_us: 1_797_120_000_000_000,
            end_us: 1_797_120_059_960_000,
            frames: 1500,
            codec: Codec::H265,
            width: 2560,
            height: 1440,
            sound: true,
            chunks: 48,
            complete: false,
        };
        round_trips_as(&manifest, MANIFEST);
    }

    const SEALED_OPENED: &str = concat!(
        r#"{"type":"track_opened","track":3,"durable":[],"#,
        r#""object_prefix":"backup/org-1/cam-1/"}"#
    );
    const NEEDS_UPDATE: &str = concat!(
        r#"{"type":"track_refused","track":1,"code":"needs_update","#,
        r#""message":"Update NeuroWatch to keep backing up"}"#
    );
    const MANIFEST: &str = concat!(
        r#"{"start_us":1797120000000000,"end_us":1797120059960000,"frames":1500,"#,
        r#""codec":"h265","width":2560,"height":1440,"sound":true,"#,
        r#""chunks":48,"complete":false}"#
    );

    /// The types as protocol 1 declared them: what recorders and ingests in
    /// use decode protocol 2's messages with.
    mod v1 {
        // Only decoded into and compared.
        #![allow(dead_code)]
        use crate::{messages::Codec, ranges::SeqRange};
        use serde::Deserialize;

        #[derive(Debug, PartialEq, Deserialize)]
        #[serde(tag = "type", rename_all = "snake_case")]
        pub enum ClientMessage {
            OpenTrack(OpenTrack),
            #[serde(other)]
            Unknown,
        }

        #[derive(Debug, PartialEq, Deserialize)]
        #[serde(tag = "type", rename_all = "snake_case")]
        pub enum ServerMessage {
            TrackOpened(TrackOpened),
            TrackRefused(TrackRefused),
            #[serde(other)]
            Unknown,
        }

        #[derive(Debug, PartialEq, Deserialize)]
        pub struct OpenTrack {
            pub track: u32,
            pub camera_id: String,
            pub kind: TrackKind,
            pub epoch: u64,
            pub format: TrackFormat,
        }

        #[derive(Debug, PartialEq, Deserialize)]
        #[serde(rename_all = "snake_case")]
        pub enum TrackKind {
            Video,
            Audio,
            #[serde(other)]
            Unknown,
        }

        #[derive(Debug, PartialEq, Deserialize)]
        pub struct TrackFormat {
            pub codec: Codec,
            #[serde(default)]
            pub width: Option<u32>,
            #[serde(default)]
            pub height: Option<u32>,
        }

        #[derive(Debug, PartialEq, Deserialize)]
        pub struct TrackOpened {
            pub track: u32,
            #[serde(default)]
            pub durable: Vec<SeqRange>,
        }

        #[derive(Debug, PartialEq, Deserialize)]
        pub struct TrackRefused {
            pub track: u32,
            pub code: TrackRefusal,
            pub message: String,
        }

        #[derive(Debug, PartialEq, Deserialize)]
        #[serde(rename_all = "snake_case")]
        pub enum TrackRefusal {
            NotInPlan,
            UnsupportedCodec,
            #[serde(other)]
            Unknown,
        }
    }

    #[test]
    fn peers_before_protocol_2_read_its_messages_as_unknown() {
        // An ingest before protocol 2: a sealed track is of an unknown kind
        // (it refuses it), and its format reads as plain video.
        let wire = SEALED_OPEN.as_bytes();
        let v1::ClientMessage::OpenTrack(open) = decode(wire).unwrap() else {
            panic!("not open_track");
        };
        assert_eq!(open.kind, v1::TrackKind::Unknown);
        let format = v1::TrackFormat {
            codec: Codec::H264,
            width: Some(1920),
            height: Some(1080),
        };
        assert_eq!(open.format, format);

        // A recorder before protocol 2: the prefix is ignored, and the new
        // refusal is unknown with its message.
        let opened = encode(&ServerMessage::TrackOpened(TrackOpened {
            track: 3,
            durable: vec![SeqRange(1, 2)],
            object_prefix: Some("backup/o/c/".into()),
        }));
        let v1::ServerMessage::TrackOpened(opened) = decode(&opened).unwrap() else {
            panic!("not track_opened");
        };
        assert_eq!(opened.durable, vec![SeqRange(1, 2)]);

        let refused = encode(&ServerMessage::TrackRefused(TrackRefused {
            track: 1,
            code: TrackRefusal::NeedsUpdate,
            message: "Update NeuroWatch".into(),
            retry_after_ms: None,
        }));
        let v1::ServerMessage::TrackRefused(refused) = decode(&refused).unwrap() else {
            panic!("not track_refused");
        };
        assert_eq!(refused.code, v1::TrackRefusal::Unknown);
        assert_eq!(refused.message, "Update NeuroWatch");
    }
}
