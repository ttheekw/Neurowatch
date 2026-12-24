//! The SDP a `DESCRIBE` answers with (RFC 4566, RFC 2326 appendix C): one
//! media section per track, each with its `a=control:trackID=N` (relative
//! to the request URL) and what a player needs to decode without waiting:
//! H.264 `sprop-parameter-sets`, H.265 `sprop-vps/sps/pps`, the AAC
//! `config`.

use base64::{engine::general_purpose::STANDARD, Engine as _};

use super::source::{Codec, StreamDescription, Track};

/// The control attribute of track `index` (`a=control:trackID=N`).
pub fn track_control(index: usize) -> String {
    format!("trackID={index}")
}

/// `text` safe on an SDP line: no line breaks or other control characters.
fn line_safe(text: &str) -> String {
    let safe: String = text.chars().filter(|c| !c.is_control()).take(128).collect();
    if safe.trim().is_empty() {
        "NeuroWatch".into()
    } else {
        safe
    }
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn h264_fmtp(parameter_sets: &[Vec<u8>]) -> String {
    let kind = |nal: &[u8]| nal.first().map(|b| b & 0x1f);
    let sps: Vec<&Vec<u8>> = parameter_sets
        .iter()
        .filter(|nal| kind(nal) == Some(7))
        .collect();
    let pps: Vec<&Vec<u8>> = parameter_sets
        .iter()
        .filter(|nal| kind(nal) == Some(8))
        .collect();
    let mut fmtp = String::from("packetization-mode=1");
    if let Some(profile) = sps.first().and_then(|sps| sps.get(1..4)) {
        fmtp.push_str(&format!(
            ";profile-level-id={}",
            hex(profile).to_ascii_uppercase()
        ));
    }
    if !sps.is_empty() && !pps.is_empty() {
        let sets: Vec<String> = sps
            .iter()
            .chain(pps.iter())
            .map(|nal| STANDARD.encode(nal))
            .collect();
        fmtp.push_str(&format!(";sprop-parameter-sets={}", sets.join(",")));
    }
    fmtp
}

fn h265_fmtp(parameter_sets: &[Vec<u8>]) -> Option<String> {
    let kind = |nal: &[u8]| nal.first().map(|b| (b >> 1) & 0x3f);
    let mut parts = Vec::new();
    for (name, wanted) in [("sprop-vps", 32), ("sprop-sps", 33), ("sprop-pps", 34)] {
        let sets: Vec<String> = parameter_sets
            .iter()
            .filter(|nal| kind(nal) == Some(wanted))
            .map(|nal| STANDARD.encode(nal))
            .collect();
        if !sets.is_empty() {
            parts.push(format!("{name}={}", sets.join(",")));
        }
    }
    (!parts.is_empty()).then(|| parts.join(";"))
}

fn g711(name: &str, rate: u32, channels: u8) -> String {
    if channels > 1 {
        format!("{name}/{rate}/{channels}")
    } else {
        format!("{name}/{rate}")
    }
}

fn media(out: &mut String, index: usize, track: &Track) {
    let pt = track.payload_type;
    let kind = if track.codec.is_video() {
        "video"
    } else {
        "audio"
    };
    out.push_str(&format!("m={kind} 0 RTP/AVP {pt}\r\n"));
    let (rtpmap, fmtp) = match &track.codec {
        Codec::H264 { parameter_sets } => {
            ("H264/90000".to_owned(), Some(h264_fmtp(parameter_sets)))
        }
        Codec::H265 { parameter_sets } => ("H265/90000".to_owned(), h265_fmtp(parameter_sets)),
        Codec::Vp8 => ("VP8/90000".to_owned(), None),
        Codec::Aac {
            config,
            rate,
            channels,
        } => (
            format!("MPEG4-GENERIC/{rate}/{}", (*channels).max(1)),
            Some(format!(
                "streamtype=5;profile-level-id=1;mode=AAC-hbr;sizelength=13;indexlength=3;\
                 indexdeltalength=3;config={}",
                hex(config)
            )),
        ),
        Codec::Pcmu { rate, channels } => (g711("PCMU", *rate, *channels), None),
        Codec::Pcma { rate, channels } => (g711("PCMA", *rate, *channels), None),
    };
    out.push_str(&format!("a=rtpmap:{pt} {rtpmap}\r\n"));
    if let Some(fmtp) = fmtp {
        out.push_str(&format!("a=fmtp:{pt} {fmtp}\r\n"));
    }
    out.push_str(&format!("a=control:{}\r\n", track_control(index)));
}

/// The SDP of `description`, named `name`; `session_id` should change
/// between descriptions of a source.
pub fn build(description: &StreamDescription, name: &str, session_id: u64) -> String {
    let mut out = format!(
        "v=0\r\no=- {session_id} 1 IN IP4 0.0.0.0\r\ns={}\r\nc=IN IP4 0.0.0.0\r\nt=0 0\r\n\
         a=tool:NeuroWatch\r\na=control:*\r\na=range:npt=now-\r\n",
        line_safe(name)
    );
    for (index, track) in description.tracks.iter().enumerate() {
        media(&mut out, index, track);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const SPS: [u8; 5] = [0x67, 0x64, 0x00, 0x1f, 0xac];
    const PPS: [u8; 4] = [0x68, 0xee, 0x3c, 0x80];

    fn described(tracks: Vec<Track>) -> StreamDescription {
        StreamDescription { tracks }
    }

    #[test]
    fn h264_with_audio_lists_both_tracks_with_their_parameters() {
        let sdp = build(
            &described(vec![
                Track {
                    codec: Codec::H264 {
                        parameter_sets: vec![SPS.to_vec(), PPS.to_vec()],
                    },
                    payload_type: 96,
                    ssrc: 1,
                },
                Track {
                    codec: Codec::Aac {
                        config: vec![0x14, 0x08],
                        rate: 16_000,
                        channels: 1,
                    },
                    payload_type: 97,
                    ssrc: 2,
                },
            ]),
            "Front door\r\nx=evil",
            42,
        );
        assert!(sdp.starts_with("v=0\r\no=- 42 1 IN IP4"), "{sdp}");
        assert!(sdp.contains("s=Front doorx=evil\r\n"), "{sdp}");
        assert!(sdp.contains("m=video 0 RTP/AVP 96\r\na=rtpmap:96 H264/90000\r\n"));
        let sets = format!(
            "sprop-parameter-sets={},{}",
            STANDARD.encode(SPS),
            STANDARD.encode(PPS)
        );
        assert!(sdp.contains(&sets), "{sdp}");
        assert!(sdp.contains("profile-level-id=64001F"), "{sdp}");
        assert!(sdp.contains("packetization-mode=1"), "{sdp}");
        assert!(sdp.contains("a=control:trackID=0\r\n"), "{sdp}");
        assert!(sdp.contains("m=audio 0 RTP/AVP 97\r\n"), "{sdp}");
        assert!(
            sdp.contains("a=rtpmap:97 MPEG4-GENERIC/16000/1\r\n"),
            "{sdp}"
        );
        assert!(
            sdp.contains("mode=AAC-hbr;sizelength=13;indexlength=3;indexdeltalength=3;config=1408"),
            "{sdp}"
        );
        assert!(sdp.contains("a=control:trackID=1\r\n"), "{sdp}");
        assert!(sdp.lines().all(|line| !line.is_empty()));
        // The client's own parser finds the video.
        let info = crate::discovery::detect::sdp::parse(&sdp);
        assert!(info.has_video);
        assert_eq!(info.codec.as_deref(), Some("H264"));
    }

    #[test]
    fn h265_lists_each_parameter_set() {
        let (vps, sps, pps) = ([0x40, 0x01, 0x0c], [0x42, 0x01, 0x01], [0x44, 0x01, 0xc0]);
        let sdp = build(
            &described(vec![Track {
                codec: Codec::H265 {
                    parameter_sets: vec![vps.to_vec(), sps.to_vec(), pps.to_vec()],
                },
                payload_type: 96,
                ssrc: 1,
            }]),
            "cam",
            1,
        );
        assert!(sdp.contains("a=rtpmap:96 H265/90000\r\n"), "{sdp}");
        assert!(
            sdp.contains(&format!(
                "a=fmtp:96 sprop-vps={};sprop-sps={};sprop-pps={}\r\n",
                STANDARD.encode(vps),
                STANDARD.encode(sps),
                STANDARD.encode(pps)
            )),
            "{sdp}"
        );
    }

    #[test]
    fn vp8_and_g711_need_no_parameters() {
        let sdp = build(
            &described(vec![
                Track {
                    codec: Codec::Vp8,
                    payload_type: 96,
                    ssrc: 1,
                },
                Track {
                    codec: Codec::Pcmu {
                        rate: 8000,
                        channels: 1,
                    },
                    payload_type: 0,
                    ssrc: 2,
                },
                Track {
                    codec: Codec::Pcma {
                        rate: 16_000,
                        channels: 2,
                    },
                    payload_type: 98,
                    ssrc: 3,
                },
            ]),
            "",
            1,
        );
        assert!(sdp.contains("s=NeuroWatch\r\n"));
        assert!(sdp.contains("a=rtpmap:96 VP8/90000\r\n"));
        assert!(sdp.contains("m=audio 0 RTP/AVP 0\r\na=rtpmap:0 PCMU/8000\r\n"));
        assert!(sdp.contains("a=rtpmap:98 PCMA/16000/2\r\n"));
        assert!(!sdp.contains("a=fmtp"), "{sdp}");
        assert!(sdp.contains("a=control:trackID=2\r\n"));
    }

    #[test]
    fn h264_without_parameter_sets_still_has_a_mode() {
        let sdp = build(
            &described(vec![Track {
                codec: Codec::H264 {
                    parameter_sets: Vec::new(),
                },
                payload_type: 96,
                ssrc: 1,
            }]),
            "cam",
            1,
        );
        assert!(sdp.contains("a=fmtp:96 packetization-mode=1\r\n"), "{sdp}");
    }
}
