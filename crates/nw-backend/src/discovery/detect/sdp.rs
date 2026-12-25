//! Codec and picture size from a camera's SDP (the answer to `DESCRIBE`),
//! and the codec and sample rate of its sound.
//!
//! Only the first video section and the first audio section are read. The
//! size comes from the first of
//! `a=framesize`, `a=x-dimensions`, `a=cliprect` and the H.264 sequence
//! parameter set in `sprop-parameter-sets` that the camera sent; when none
//! did, it stays unknown. Camera input is untrusted: nothing here panics or
//! indexes out of bounds, and every loop is bounded.

use base64::engine::general_purpose::STANDARD;
use base64::Engine as _;

/// What an SDP says about its first video stream.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(crate) struct SdpInfo {
    pub codec: Option<String>,
    pub width: Option<u32>,
    pub height: Option<u32>,
    /// It has a video section (an audio-only answer is not a camera stream).
    pub has_video: bool,
    /// The codec of the first audio section (`AAC`, `G.711 u-law`…).
    pub audio_codec: Option<String>,
    /// Its sample rate in Hz, when the SDP gives it.
    pub audio_sample_rate: Option<u32>,
}

/// Sizes outside this are not believed.
const MAX_SIDE: u32 = 16_384;

fn size(width: u32, height: u32) -> Option<(u32, u32)> {
    ((1..=MAX_SIDE).contains(&width) && (1..=MAX_SIDE).contains(&height)).then_some((width, height))
}

fn pair(text: &str, separator: char) -> Option<(u32, u32)> {
    let (w, h) = text.trim().split_once(separator)?;
    size(w.trim().parse().ok()?, h.trim().parse().ok()?)
}

/// The codec name NeuroWatch shows for an `a=rtpmap` encoding name.
fn codec_name(encoding: &str) -> String {
    let upper = encoding.trim().to_ascii_uppercase();
    match upper.as_str() {
        "H265" | "HEVC" => "H265".into(),
        "JPEG" => "MJPEG".into(),
        "MP4V-ES" => "MPEG4".into(),
        _ => upper.chars().filter(|c| !c.is_control()).take(16).collect(),
    }
}

/// The name NeuroWatch shows for an audio `a=rtpmap` encoding name.
fn audio_codec_name(encoding: &str) -> String {
    let upper = encoding.trim().to_ascii_uppercase();
    match upper.as_str() {
        "MPEG4-GENERIC" | "MP4A-LATM" | "AAC" => "AAC".into(),
        "PCMU" => "G.711 u-law".into(),
        "PCMA" => "G.711 A-law".into(),
        "OPUS" => "Opus".into(),
        "G722" => "G.722".into(),
        "L16" => "L16 PCM".into(),
        "MPA" => "MPEG audio".into(),
        name if name.starts_with("G726") => "G.726".into(),
        _ => upper.chars().filter(|c| !c.is_control()).take(16).collect(),
    }
}

/// The codec and rate of a static audio payload type (RFC 3551), for an
/// audio section without `a=rtpmap`.
fn static_audio(payload: &str) -> Option<(&'static str, u32)> {
    match payload {
        "0" => Some(("G.711 u-law", 8000)),
        "8" => Some(("G.711 A-law", 8000)),
        "9" => Some(("G.722", 8000)),
        _ => None,
    }
}

/// Which media section a line belongs to.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Section {
    /// Before any `m=`, or a section that is not read (a second video
    /// section, a second audio section, application data…).
    Other,
    Video,
    Audio,
}

/// Read the first video and first audio sections of `sdp`.
pub(crate) fn parse(sdp: &str) -> SdpInfo {
    let mut info = SdpInfo::default();
    let mut section = Section::Other;
    let mut seen_audio = false;
    let mut payloads: Vec<String> = Vec::new();
    let mut audio_payloads: Vec<String> = Vec::new();
    let mut framesize = None;
    let mut dimensions = None;
    let mut cliprect = None;
    let mut sps = None;
    for line in sdp.lines().take(512) {
        let line = line.trim();
        if let Some(media) = line.strip_prefix("m=") {
            let mut fields = media.split_whitespace();
            section = match fields.next() {
                Some("video") if !info.has_video => {
                    info.has_video = true;
                    payloads = fields.skip(2).take(16).map(str::to_owned).collect();
                    Section::Video
                }
                Some("audio") if !seen_audio => {
                    seen_audio = true;
                    audio_payloads = fields.skip(2).take(16).map(str::to_owned).collect();
                    Section::Audio
                }
                _ => Section::Other,
            };
            continue;
        }
        let Some(attribute) = line.strip_prefix("a=") else {
            continue;
        };
        if section == Section::Audio {
            let (name, value) = attribute.split_once(':').unwrap_or((attribute, ""));
            if name.eq_ignore_ascii_case("rtpmap") && info.audio_codec.is_none() {
                if let Some((pt, rest)) = value.split_once(char::is_whitespace) {
                    let ours = audio_payloads.is_empty() || audio_payloads.iter().any(|p| p == pt);
                    let mut parts = rest.trim().split('/');
                    let encoding = parts.next().unwrap_or_default();
                    if ours && !encoding.trim().is_empty() {
                        info.audio_codec = Some(audio_codec_name(encoding));
                        info.audio_sample_rate = parts
                            .next()
                            .and_then(|rate| rate.trim().parse::<u32>().ok())
                            .filter(|rate| (1000..=384_000).contains(rate));
                    }
                }
            }
            continue;
        }
        if section != Section::Video {
            continue;
        }
        let (name, value) = attribute.split_once(':').unwrap_or((attribute, ""));
        let for_us = |value: &str| -> Option<String> {
            let (pt, rest) = value.split_once(char::is_whitespace)?;
            (payloads.is_empty() || payloads.iter().any(|p| p == pt)).then(|| rest.to_owned())
        };
        match name.to_ascii_lowercase().as_str() {
            "rtpmap" if info.codec.is_none() => {
                if let Some(rest) = for_us(value) {
                    let encoding = rest.split('/').next().unwrap_or_default();
                    if !encoding.trim().is_empty() {
                        info.codec = Some(codec_name(encoding));
                    }
                }
            }
            "framesize" if framesize.is_none() => {
                framesize = for_us(value).and_then(|rest| pair(&rest, '-'));
            }
            "x-dimensions" if dimensions.is_none() => {
                dimensions = pair(value, ',');
            }
            "cliprect" if cliprect.is_none() => {
                // top,left,bottom,right
                let numbers: Vec<u32> = value
                    .split(',')
                    .take(4)
                    .filter_map(|n| n.trim().parse().ok())
                    .collect();
                if let [top, left, bottom, right] = numbers.as_slice() {
                    cliprect = size(right.saturating_sub(*left), bottom.saturating_sub(*top));
                }
            }
            "fmtp" if sps.is_none() => {
                if let Some(rest) = for_us(value) {
                    sps = rest
                        .split(';')
                        .filter_map(|p| p.trim().split_once('='))
                        .find(|(key, _)| key.trim().eq_ignore_ascii_case("sprop-parameter-sets"))
                        .and_then(|(_, sets)| sets.split(',').next())
                        .and_then(|first| STANDARD.decode(first.trim()).ok())
                        .and_then(|nal| h264_sps_nal_size(&nal));
                }
            }
            _ => {}
        }
    }
    if info.has_video && info.codec.is_none() && payloads.first().map(String::as_str) == Some("26")
    {
        info.codec = Some("MJPEG".into());
    }
    if info.audio_codec.is_none() {
        if let Some((codec, rate)) = audio_payloads.first().and_then(|pt| static_audio(pt)) {
            info.audio_codec = Some(codec.into());
            info.audio_sample_rate = Some(rate);
        }
    }
    if let Some((width, height)) = framesize.or(dimensions).or(cliprect).or(sps) {
        info.width = Some(width);
        info.height = Some(height);
    }
    info
}

/// The picture size of an H.264 SPS NAL unit (header byte included).
fn h264_sps_nal_size(nal: &[u8]) -> Option<(u32, u32)> {
    let (&header, payload) = nal.split_first()?;
    if header & 0x1f != 7 {
        return None;
    }
    h264_sps_size(&without_emulation_prevention(payload))
}

/// Drop the emulation-prevention bytes (`00 00 03` → `00 00`).
fn without_emulation_prevention(bytes: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(bytes.len());
    let mut zeros = 0;
    for &byte in bytes {
        if zeros >= 2 && byte == 3 {
            zeros = 0;
            continue;
        }
        zeros = if byte == 0 { zeros + 1 } else { 0 };
        out.push(byte);
    }
    out
}

struct Bits<'a> {
    bytes: &'a [u8],
    at: usize,
}

impl Bits<'_> {
    fn bit(&mut self) -> Option<u32> {
        let byte = *self.bytes.get(self.at / 8)?;
        let bit = (byte >> (7 - (self.at % 8))) & 1;
        self.at += 1;
        Some(u32::from(bit))
    }

    fn bits(&mut self, count: u32) -> Option<u32> {
        (0..count).try_fold(0u32, |value, _| Some((value << 1) | self.bit()?))
    }

    /// Unsigned exp-Golomb.
    fn ue(&mut self) -> Option<u32> {
        let mut zeros = 0;
        while self.bit()? == 0 {
            zeros += 1;
            if zeros > 31 {
                return None;
            }
        }
        let rest = self.bits(zeros)?;
        Some(((1u64 << zeros) - 1 + u64::from(rest)).min(u64::from(u32::MAX)) as u32)
    }

    /// Signed exp-Golomb.
    fn se(&mut self) -> Option<i64> {
        let code = i64::from(self.ue()?);
        Some(if code % 2 == 1 {
            (code + 1) / 2
        } else {
            -(code / 2)
        })
    }
}

fn skip_scaling_list(bits: &mut Bits<'_>, size: usize) -> Option<()> {
    let mut last: i64 = 8;
    let mut next: i64 = 8;
    for _ in 0..size {
        if next != 0 {
            next = (last + bits.se()? + 256).rem_euclid(256);
        }
        if next != 0 {
            last = next;
        }
    }
    Some(())
}

/// The cropped picture size an H.264 SPS (RBSP, after the NAL header) gives.
fn h264_sps_size(rbsp: &[u8]) -> Option<(u32, u32)> {
    let mut bits = Bits { bytes: rbsp, at: 0 };
    let profile = bits.bits(8)?;
    bits.bits(16)?; // constraint flags, level
    bits.ue()?; // seq_parameter_set_id
    let mut chroma_format = 1;
    let mut separate_planes = false;
    if matches!(
        profile,
        100 | 110 | 122 | 244 | 44 | 83 | 86 | 118 | 128 | 138 | 139 | 134 | 135
    ) {
        chroma_format = bits.ue()?;
        if chroma_format > 3 {
            return None;
        }
        if chroma_format == 3 {
            separate_planes = bits.bit()? == 1;
        }
        bits.ue()?; // bit_depth_luma_minus8
        bits.ue()?; // bit_depth_chroma_minus8
        bits.bit()?; // qpprime_y_zero_transform_bypass_flag
        if bits.bit()? == 1 {
            let lists = if chroma_format == 3 { 12 } else { 8 };
            for index in 0..lists {
                if bits.bit()? == 1 {
                    skip_scaling_list(&mut bits, if index < 6 { 16 } else { 64 })?;
                }
            }
        }
    }
    bits.ue()?; // log2_max_frame_num_minus4
    match bits.ue()? {
        0 => {
            bits.ue()?; // log2_max_pic_order_cnt_lsb_minus4
        }
        1 => {
            bits.bit()?;
            bits.se()?;
            bits.se()?;
            let cycle = bits.ue()?;
            if cycle > 255 {
                return None;
            }
            for _ in 0..cycle {
                bits.se()?;
            }
        }
        _ => {}
    }
    bits.ue()?; // max_num_ref_frames
    bits.bit()?; // gaps_in_frame_num_value_allowed_flag
    let width_mbs = u64::from(bits.ue()?) + 1;
    let height_units = u64::from(bits.ue()?) + 1;
    let frame_mbs_only = bits.bit()?;
    if frame_mbs_only == 0 {
        bits.bit()?; // mb_adaptive_frame_field_flag
    }
    bits.bit()?; // direct_8x8_inference_flag
    let field_factor = u64::from(2 - frame_mbs_only);
    let mut width = width_mbs * 16;
    let mut height = field_factor * height_units * 16;
    if bits.bit()? == 1 {
        let (left, right, top, bottom) = (bits.ue()?, bits.ue()?, bits.ue()?, bits.ue()?);
        let (unit_x, unit_y) = if chroma_format == 0 || separate_planes {
            (1, field_factor)
        } else {
            let sub_width = if chroma_format == 3 { 1 } else { 2 };
            let sub_height = if chroma_format == 1 { 2 } else { 1 };
            (sub_width, sub_height * field_factor)
        };
        let crop_x = (u64::from(left) + u64::from(right)) * unit_x;
        let crop_y = (u64::from(top) + u64::from(bottom)) * unit_y;
        width = width.checked_sub(crop_x)?;
        height = height.checked_sub(crop_y)?;
    }
    size(u32::try_from(width).ok()?, u32::try_from(height).ok()?)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// SPS units from libx264 (`testsrc2`, one frame): High profile,
    /// 1920×1080 and 640×360 (both cropped from whole macroblocks), and a
    /// Baseline 1280×720.
    const SPS_1080: &str = "Z2QAKKzZQHgCJ+XARAAAAwAEAAADAAg8YMZY";
    const SPS_360: &str = "Z2QAFqzZQKAv+XARAAADAAEAAAMAAg8WLZY=";
    const SPS_720_BASELINE: &str = "Z0LAH9kAUAW7ARAAAAMAEAAAAwAg8YMkgA==";

    fn h264_sdp(sps: &str) -> String {
        format!(
            "v=0\r\no=- 1 1 IN IP4 0.0.0.0\r\ns=Session\r\nt=0 0\r\nm=video 0 RTP/AVP 96\r\na=rtpmap:96 H264/90000\r\na=fmtp:96 packetization-mode=1;profile-level-id=640028;sprop-parameter-sets={sps},aOvjyyLA\r\na=control:track1\r\nm=audio 0 RTP/AVP 0\r\na=rtpmap:0 PCMU/8000\r\n"
        )
    }

    #[test]
    fn the_size_is_read_from_a_real_h264_sps_with_cropping() {
        let info = parse(&h264_sdp(SPS_1080));
        assert_eq!(info.codec.as_deref(), Some("H264"));
        assert_eq!((info.width, info.height), (Some(1920), Some(1080)));
        assert!(info.has_video);
        let info = parse(&h264_sdp(SPS_360));
        assert_eq!((info.width, info.height), (Some(640), Some(360)));
        let info = parse(&h264_sdp(SPS_720_BASELINE));
        assert_eq!((info.width, info.height), (Some(1280), Some(720)));
    }

    #[test]
    fn codecs_are_named_from_rtpmap() {
        let sdp = |media: &str| format!("v=0\r\nm=video 0 RTP/AVP {media}\r\n");
        let with = |pt: &str, map: &str| parse(&format!("{}a=rtpmap:{pt} {map}\r\n", sdp(pt)));
        assert_eq!(with("96", "H264/90000").codec.as_deref(), Some("H264"));
        assert_eq!(with("98", "H265/90000").codec.as_deref(), Some("H265"));
        assert_eq!(with("98", "hevc/90000").codec.as_deref(), Some("H265"));
        assert_eq!(with("26", "JPEG/90000").codec.as_deref(), Some("MJPEG"));
        assert_eq!(with("97", "MP4V-ES/90000").codec.as_deref(), Some("MPEG4"));
        // Static payload type 26 without rtpmap is JPEG.
        assert_eq!(parse(&sdp("26")).codec.as_deref(), Some("MJPEG"));
        // An rtpmap of another payload type is not this stream's.
        assert_eq!(with("96", "H264/90000").codec, Some("H264".into()));
        let other = parse(&format!("{}a=rtpmap:97 H265/90000\r\n", sdp("96")));
        assert_eq!(other.codec, None);
    }

    #[test]
    fn sizes_come_from_framesize_then_dimensions_then_cliprect() {
        let base = "v=0\r\nm=video 0 RTP/AVP 96\r\na=rtpmap:96 H264/90000\r\n";
        let info = parse(&format!(
            "{base}a=cliprect:0,0,480,640\r\na=x-dimensions:1280,720\r\na=framesize:96 2560-1440\r\n"
        ));
        assert_eq!((info.width, info.height), (Some(2560), Some(1440)));
        let info = parse(&format!(
            "{base}a=cliprect:0,0,480,640\r\na=x-dimensions:1280,720\r\n"
        ));
        assert_eq!((info.width, info.height), (Some(1280), Some(720)));
        let info = parse(&format!("{base}a=cliprect:0,0,480,640\r\n"));
        assert_eq!((info.width, info.height), (Some(640), Some(480)));
        // Before the SPS too.
        let info = parse(&format!(
            "{}a=framesize:96 704-576\r\n",
            h264_sdp(SPS_1080).replace("m=audio 0 RTP/AVP 0\r\na=rtpmap:0 PCMU/8000\r\n", "")
        ));
        assert_eq!((info.width, info.height), (Some(704), Some(576)));
    }

    #[test]
    fn only_the_first_video_section_counts() {
        let sdp = "v=0\r\nm=audio 0 RTP/AVP 0\r\na=rtpmap:0 PCMU/8000\r\na=framesize:0 1-1\r\nm=video 0 RTP/AVP 96\r\na=rtpmap:96 H265/90000\r\na=framesize:96 1280-720\r\nm=video 0 RTP/AVP 97\r\na=rtpmap:97 H264/90000\r\na=framesize:97 640-360\r\n";
        let info = parse(sdp);
        assert_eq!(info.codec.as_deref(), Some("H265"));
        assert_eq!((info.width, info.height), (Some(1280), Some(720)));
    }

    #[test]
    fn an_audio_only_answer_has_no_video() {
        let info = parse("v=0\r\nm=audio 0 RTP/AVP 0\r\na=rtpmap:0 PCMU/8000\r\n");
        assert!(!info.has_video);
        assert_eq!(info.codec, None);
        assert_eq!(parse(""), SdpInfo::default());
    }

    #[test]
    fn the_first_audio_section_gives_its_codec_and_rate() {
        let video =
            "v=0\r\nm=video 0 RTP/AVP 96\r\na=rtpmap:96 H264/90000\r\na=framesize:96 1920-1080\r\n";
        let with = |audio: &str| parse(&format!("{video}{audio}"));
        let aac = with("m=audio 0 RTP/AVP 97\r\na=rtpmap:97 MPEG4-GENERIC/16000/1\r\na=fmtp:97 streamtype=5;mode=AAC-hbr\r\n");
        assert_eq!(aac.audio_codec.as_deref(), Some("AAC"));
        assert_eq!(aac.audio_sample_rate, Some(16_000));
        // Video stays as it was.
        assert_eq!(
            (aac.codec.as_deref(), aac.width),
            (Some("H264"), Some(1920))
        );
        let pcmu = with("m=audio 0 RTP/AVP 0\r\na=rtpmap:0 PCMU/8000\r\n");
        assert_eq!(pcmu.audio_codec.as_deref(), Some("G.711 u-law"));
        assert_eq!(pcmu.audio_sample_rate, Some(8000));
        let pcma = with("m=audio 0 RTP/AVP 8\r\n");
        assert_eq!(pcma.audio_codec.as_deref(), Some("G.711 A-law"));
        assert_eq!(pcma.audio_sample_rate, Some(8000));
        let opus = with("m=audio 0 RTP/AVP 111\r\na=rtpmap:111 opus/48000/2\r\n");
        assert_eq!(opus.audio_codec.as_deref(), Some("Opus"));
        assert_eq!(opus.audio_sample_rate, Some(48_000));
        let latm = with("m=audio 0 RTP/AVP 98\r\na=rtpmap:98 MP4A-LATM/44100\r\n");
        assert_eq!(latm.audio_codec.as_deref(), Some("AAC"));
        let g726 = with("m=audio 0 RTP/AVP 99\r\na=rtpmap:99 G726-32/8000\r\n");
        assert_eq!(g726.audio_codec.as_deref(), Some("G.726"));
        // An rtpmap of another payload type is not this section's.
        let other = with("m=audio 0 RTP/AVP 97\r\na=rtpmap:96 PCMU/8000\r\n");
        assert_eq!(other.audio_codec, None);
        // Audio before video counts too; only the first audio section does.
        let first = parse("v=0\r\nm=audio 0 RTP/AVP 0\r\nm=video 0 RTP/AVP 96\r\na=rtpmap:96 H265/90000\r\nm=audio 0 RTP/AVP 97\r\na=rtpmap:97 opus/48000\r\n");
        assert_eq!(first.audio_codec.as_deref(), Some("G.711 u-law"));
        assert_eq!(first.codec.as_deref(), Some("H265"));
        // A video-only answer has no audio; an odd rate is not believed.
        assert_eq!(parse(video).audio_codec, None);
        let odd = with("m=audio 0 RTP/AVP 97\r\na=rtpmap:97 AAC/abc\r\n");
        assert_eq!(
            (odd.audio_codec.as_deref(), odd.audio_sample_rate),
            (Some("AAC"), None)
        );
    }

    #[test]
    fn malformed_sdp_gives_what_it_can_and_never_panics() {
        for text in [
            "m=video",
            "m=video 0 RTP/AVP\r\na=rtpmap:\r\na=framesize:96\r\na=x-dimensions:abc\r\n",
            "m=video 0 RTP/AVP 96\r\na=fmtp:96 sprop-parameter-sets=!!!,\r\n",
            "m=video 0 RTP/AVP 96\r\na=fmtp:96 sprop-parameter-sets=Zw==\r\n",
            "m=video 0 RTP/AVP 96\r\na=fmtp:96 sprop-parameter-sets=Z2QAKKzZ\r\n",
            "m=video 0 RTP/AVP 96\r\na=framesize:96 99999-99999\r\na=cliprect:9,9,1,1\r\n",
            "m=video 0 RTP/AVP 96\r\na=x-dimensions:0,0\r\n",
        ] {
            let info = parse(text);
            assert!(info.has_video);
            assert_eq!((info.width, info.height), (None, None), "{text:?}");
        }
    }

    #[test]
    fn random_bytes_never_panic() {
        let mut state: u64 = 0x9E37_79B9_7F4A_7C15;
        let mut next = move || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state
        };
        let alphabet = b"m=video 0RTP/AVP96a:rtpmapH264fmtpsprop-parameter-sets,;Z2QAKK\r\n-x1920";
        for round in 0..10_000 {
            let len = (next() % 200) as usize;
            let bytes: Vec<u8> = (0..len)
                .map(|_| {
                    let r = next();
                    if round % 2 == 0 {
                        alphabet[(r as usize) % alphabet.len()]
                    } else {
                        r as u8
                    }
                })
                .collect();
            let _ = parse(&String::from_utf8_lossy(&bytes));
            let _ = h264_sps_nal_size(&bytes);
            let _ = h264_sps_size(&bytes);
        }
    }
}
