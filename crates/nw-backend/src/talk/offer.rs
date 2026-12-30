//! The sound formats a camera's speaker accepts, read from its session
//! description (the answer to `DESCRIBE`), and the one NeuroWatch sends.
//!
//! Every format of every send-only audio section is an offer: `rtspsrc` itself
//! only reports the first format of each section. The format chosen for the
//! camera wins, or by default the one its own microphone uses; else G.711
//! µ-law, then A-law (both the lowest delay and the widest support), then AAC;
//! among equals the first in the description.
//!
//! Camera input is untrusted: nothing here panics or indexes, every loop is
//! bounded, and names taken from the description are cut short and keep only
//! printable ASCII.

use super::Format;

/// Lines of a description read.
const MAX_LINES: usize = 1024;
/// Media sections (`m=` lines) read.
const MAX_SECTIONS: u32 = 16;
/// Formats read from one `m=` line.
const MAX_FORMATS: usize = 64;
/// `key=value` pairs read from one `a=fmtp` line.
const MAX_FMTP: usize = 32;
/// Longest encoding name or `fmtp` key kept.
const MAX_NAME: usize = 24;
/// Longest `fmtp` value kept.
const MAX_VALUE: usize = 64;
/// Longest format name in a message.
const MAX_SHOWN: usize = 40;
/// Formats a refusal names before "and others".
const MAX_NAMED: usize = 4;
/// AAC sampling rates, in the order of their frequency index.
const AAC_RATES: [u32; 13] = [
    96_000, 88_200, 64_000, 48_000, 44_100, 32_000, 24_000, 22_050, 16_000, 12_000, 11_025, 8_000,
    7_350,
];

/// One sound format a camera's speaker accepts: a payload type on a send-only
/// audio line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Offer {
    /// Index of the `m=` line, which is `rtspsrc`'s stream id.
    pub stream: u32,
    pub payload: u32,
    /// Upper-case `rtpmap` name, or the static payload type's name.
    pub encoding: String,
    /// `rtpmap` clock rate (8000 for static payload types).
    pub rate: u32,
    /// `rtpmap` encoding parameter, 1 when absent.
    pub channels: u32,
    /// `a=fmtp` parameters, keys in lower case.
    pub fmtp: Vec<(String, String)>,
}

/// A sound format NeuroWatch sends, best first.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Codec {
    #[default]
    Pcmu,
    Pcma,
    Aac,
}

impl Codec {
    /// The name the desktop and the portal show.
    pub fn label(self) -> &'static str {
        match self {
            Self::Pcmu => "G.711 µ-law",
            Self::Pcma => "G.711 A-law",
            Self::Aac => "AAC",
        }
    }
}

/// The chosen backchannel: the stream to set up and how to encode for it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct Backchannel {
    pub stream: u32,
    pub codec: Codec,
    pub payload: u32,
    pub rate: u32,
    pub channels: u32,
}

/// Why no backchannel was chosen.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Refusal {
    /// No send-only audio stream at all.
    NoBackchannel,
    /// Only formats NeuroWatch cannot send, named as shown to the user (one
    /// more than [`MAX_NAMED`] at most, which stands for "and others").
    Unsupported(Vec<String>),
}

impl Refusal {
    /// The plain-language message (at most 300 characters, the portal's limit).
    pub fn message(&self) -> String {
        match self {
            Self::NoBackchannel => {
                "this camera does not accept sound (it offers no ONVIF audio backchannel)".into()
            }
            Self::Unsupported(names) => {
                let shown: Vec<String> = names
                    .iter()
                    .take(MAX_NAMED)
                    .map(|name| name.chars().take(MAX_SHOWN).collect())
                    .collect();
                let list = match shown.split_last() {
                    None => "formats".to_owned(),
                    Some((last, [])) => last.clone(),
                    Some((last, rest)) if names.len() <= MAX_NAMED => {
                        format!("{} or {last}", rest.join(", "))
                    }
                    Some(_) => format!("{} and others", shown.join(", ")),
                };
                format!(
                    "this camera's speaker takes only {list} sound, which NeuroWatch cannot send \
                     (it sends G.711 and AAC)"
                )
            }
        }
    }
}

/// Printable ASCII of `text`, at most `max` characters.
fn clean(text: &str, max: usize) -> String {
    text.chars()
        .filter(|c| c.is_ascii_graphic() || *c == ' ')
        .take(max)
        .collect()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Direction {
    SendOnly,
    Other,
}

fn direction(attribute: &str) -> Option<Direction> {
    if attribute.eq_ignore_ascii_case("sendonly") {
        Some(Direction::SendOnly)
    } else if ["recvonly", "sendrecv", "inactive"]
        .iter()
        .any(|other| attribute.eq_ignore_ascii_case(other))
    {
        Some(Direction::Other)
    } else {
        None
    }
}

/// One `rtpmap` entry: payload type, name, rate, channels.
type RtpMap = (u32, String, u32, u32);

#[derive(Debug, Default)]
struct Section {
    index: u32,
    audio: bool,
    formats: Vec<u32>,
    direction: Option<Direction>,
    rtpmap: Vec<RtpMap>,
    fmtp: Vec<(u32, Vec<(String, String)>)>,
}

impl Section {
    fn has(&self, payload: u32) -> bool {
        self.formats.contains(&payload)
    }

    /// `a=rtpmap:<pt> <name>/<rate>[/<channels>]` (the first for a payload
    /// type on this line counts).
    fn read_rtpmap(&mut self, value: &str) -> Option<()> {
        let (pt, rest) = payload_and_rest(value)?;
        if !self.has(pt) || self.rtpmap.iter().any(|(p, ..)| *p == pt) {
            return None;
        }
        let mut parts = rest.split('/');
        let encoding = clean(parts.next()?.trim(), MAX_NAME);
        if encoding.is_empty() {
            return None;
        }
        let rate = parts
            .next()
            .and_then(|r| r.trim().parse::<u32>().ok())
            .unwrap_or(0);
        let channels = parts
            .next()
            .and_then(|c| c.trim().parse::<u32>().ok())
            .unwrap_or(1);
        self.rtpmap
            .push((pt, encoding.to_ascii_uppercase(), rate, channels));
        Some(())
    }

    /// `a=fmtp:<pt> key=value; key=value` (the first for a payload type on
    /// this line counts).
    fn read_fmtp(&mut self, value: &str) -> Option<()> {
        let (pt, rest) = payload_and_rest(value)?;
        if !self.has(pt) || self.fmtp.iter().any(|(p, _)| *p == pt) {
            return None;
        }
        let pairs = rest
            .split(';')
            .take(MAX_FMTP)
            .filter_map(|pair| pair.split_once('='))
            .map(|(key, value)| {
                (
                    clean(key.trim(), MAX_NAME).to_ascii_lowercase(),
                    clean(value.trim(), MAX_VALUE),
                )
            })
            .collect();
        self.fmtp.push((pt, pairs));
        Some(())
    }

    fn offers(self, session: Option<Direction>, out: &mut Vec<Offer>) {
        let send_only = self.direction.or(session) == Some(Direction::SendOnly);
        if !self.audio || !send_only {
            return;
        }
        for &payload in &self.formats {
            let (encoding, rate, channels) = self
                .rtpmap
                .iter()
                .find(|(pt, ..)| *pt == payload)
                .map(|(_, name, rate, channels)| (name.clone(), *rate, *channels))
                .unwrap_or_else(|| static_payload(payload));
            let fmtp = self
                .fmtp
                .iter()
                .find(|(pt, _)| *pt == payload)
                .map(|(_, pairs)| pairs.clone())
                .unwrap_or_default();
            out.push(Offer {
                stream: self.index,
                payload,
                encoding,
                rate,
                channels,
                fmtp,
            });
        }
    }
}

/// The name, rate and channels of a static payload type without `rtpmap`.
fn static_payload(payload: u32) -> (String, u32, u32) {
    let name = match payload {
        0 => "PCMU",
        3 => "GSM",
        4 => "G723",
        8 => "PCMA",
        9 => "G722",
        18 => "G729",
        _ => return (format!("payload type {payload}"), 0, 1),
    };
    (name.to_owned(), 8000, 1)
}

/// `<pt> <rest>` of an `rtpmap` or `fmtp` attribute value.
fn payload_and_rest(value: &str) -> Option<(u32, &str)> {
    let (pt, rest) = value.trim().split_once(char::is_whitespace)?;
    Some((pt.parse().ok()?, rest.trim()))
}

/// Every format of every send-only audio section of `sdp`, in description order.
pub(super) fn offers(sdp: &str) -> Vec<Offer> {
    let (session, sections) = sections(sdp);
    let mut out = Vec::new();
    for section in sections {
        section.offers(session, &mut out);
    }
    out
}

/// The format the camera sends its own microphone's sound in: that of its
/// first audio line that is not its speaker's.
pub(super) fn microphone(sdp: &str) -> Option<Codec> {
    let (session, sections) = sections(sdp);
    let own = sections
        .iter()
        .find(|s| s.audio && s.direction.or(session) != Some(Direction::SendOnly))?;
    let payload = *own.formats.first()?;
    let name = own
        .rtpmap
        .iter()
        .find(|(pt, ..)| *pt == payload)
        .map_or_else(|| static_payload(payload).0, |(_, name, ..)| name.clone());
    match name.as_str() {
        "PCMU" => Some(Codec::Pcmu),
        "PCMA" => Some(Codec::Pcma),
        "MPEG4-GENERIC" | "MP4A-LATM" => Some(Codec::Aac),
        _ => None,
    }
}

/// The description's direction for all lines, and its media lines.
fn sections(sdp: &str) -> (Option<Direction>, Vec<Section>) {
    let mut session: Option<Direction> = None;
    let mut sections: Vec<Section> = Vec::new();
    let mut current: Option<Section> = None;
    let mut count: u32 = 0;
    for line in sdp.lines().take(MAX_LINES) {
        let line = line.trim();
        if let Some(media) = line.strip_prefix("m=") {
            if count >= MAX_SECTIONS {
                break;
            }
            if let Some(done) = current.take() {
                sections.push(done);
            }
            let mut fields = media.split_whitespace();
            let audio = fields.next() == Some("audio");
            let formats = fields
                .skip(2)
                .take(MAX_FORMATS)
                .filter_map(|f| f.parse::<u32>().ok())
                .filter(|pt| *pt <= 127)
                .collect();
            current = Some(Section {
                index: count,
                audio,
                formats,
                ..Section::default()
            });
            count += 1;
            continue;
        }
        let Some(attribute) = line.strip_prefix("a=") else {
            continue;
        };
        let (name, value) = attribute.split_once(':').unwrap_or((attribute, ""));
        let name = name.trim();
        let Some(section) = current.as_mut() else {
            if let Some(found) = direction(name) {
                session = Some(found);
            }
            continue;
        };
        if let Some(found) = direction(name) {
            section.direction = Some(found);
            continue;
        }
        if name.eq_ignore_ascii_case("rtpmap") {
            section.read_rtpmap(value);
        } else if name.eq_ignore_ascii_case("fmtp") {
            section.read_fmtp(value);
        }
    }
    if let Some(done) = current {
        sections.push(done);
    }
    (session, sections)
}

/// What an AAC `config` (AudioSpecificConfig, in hex) says: object type,
/// sampling rate and channel count (0: not given there).
fn aac_config(hex: &str) -> Option<(u8, u32, u32)> {
    // 6 bytes hold the longest prefix read here (43 bits).
    let digits: Vec<u32> = hex
        .trim()
        .chars()
        .take(12)
        .map(|c| c.to_digit(16))
        .collect::<Option<_>>()?;
    let bits_total = (digits.len() * 4) as u32;
    let value = digits
        .iter()
        .fold(0u64, |value, d| (value << 4) | u64::from(*d));
    let mut at = 0u32;
    let mut read = |count: u32| -> Option<u32> {
        if at + count > bits_total {
            return None;
        }
        at += count;
        let shift = bits_total - at;
        Some(((value >> shift) & ((1u64 << count) - 1)) as u32)
    };
    let mut object = read(5)?;
    if object == 31 {
        object = 32 + read(6)?;
    }
    let index = read(4)?;
    let rate = if index == 15 {
        read(24)?
    } else {
        *AAC_RATES.get(index as usize)?
    };
    let channels = match read(4)? {
        7 => 8,
        other => other,
    };
    Some((u8::try_from(object).ok()?, rate, channels))
}

/// The codec, rate and channels NeuroWatch sends for `offer`, or the name the
/// user is shown for a format it cannot send.
fn codec_of(offer: &Offer) -> Result<(Codec, u32, u32), String> {
    match offer.encoding.as_str() {
        "PCMU" => Ok((Codec::Pcmu, offer.rate.max(8000), 1)),
        "PCMA" => Ok((Codec::Pcma, offer.rate.max(8000), 1)),
        "MPEG4-GENERIC" => aac(offer),
        other => Err(other.to_owned()),
    }
}

/// An MPEG4-GENERIC offer NeuroWatch can fill: AAC-hbr as `rtpmp4gpay` packs it.
fn aac(offer: &Offer) -> Result<(Codec, u32, u32), String> {
    let fmtp = |key: &str| {
        offer
            .fmtp
            .iter()
            .find(|(k, _)| k == key)
            .map(|(_, v)| v.as_str())
    };
    if !(96..=127).contains(&offer.payload) {
        return Err(format!("AAC on payload type {}", offer.payload));
    }
    if let Some(mode) = fmtp("mode") {
        if !mode.eq_ignore_ascii_case("AAC-hbr") {
            return Err(format!("MPEG4-GENERIC ({mode})"));
        }
    }
    for (key, wanted) in [
        ("sizelength", 13),
        ("indexlength", 3),
        ("indexdeltalength", 3),
    ] {
        if let Some(value) = fmtp(key) {
            if value.parse::<u32>().ok() != Some(wanted) {
                return Err(format!("AAC with {key} {value}"));
            }
        }
    }
    if let Some(value) = fmtp("streamtype") {
        if value.parse::<u32>().ok() != Some(5) {
            return Err(format!("MPEG4-GENERIC (stream type {value})"));
        }
    }
    let (mut rate, mut channels) = (offer.rate, offer.channels);
    // The decoder the camera sets up follows its config, not the rtpmap.
    if let Some((object, config_rate, config_channels)) = fmtp("config").and_then(aac_config) {
        rate = config_rate;
        if config_channels != 0 {
            channels = config_channels;
        }
        if object != 2 {
            tracing::debug!(
                object,
                "The camera's speaker names another AAC object type; AAC-LC is sent"
            );
        }
    }
    if !AAC_RATES.contains(&rate) {
        return Err(format!("AAC at {rate} Hz"));
    }
    if !(1..=2).contains(&channels) {
        return Err(format!("AAC with {channels} channels"));
    }
    Ok((Codec::Aac, rate, channels))
}

/// The best offer with nothing wished for.
pub(super) fn choose(offers: &[Offer]) -> Result<Backchannel, Refusal> {
    choose_for(offers, Wish::default())
}

/// What decides between the formats a speaker accepts.
#[derive(Debug, Clone, Copy, Default)]
pub(super) struct Wish {
    /// Chosen for this camera.
    pub format: Format,
    /// The format of the camera's own microphone.
    pub microphone: Option<Codec>,
    /// This installation can encode AAC.
    pub aac: bool,
}

impl Wish {
    fn wants(self, codec: Codec) -> bool {
        match (self.format, codec) {
            (_, Codec::Aac) if !self.aac => false,
            // Cameras may list formats their speaker stays silent with; the
            // one the camera itself sends is one it can play.
            (Format::Automatic, codec) => self.microphone == Some(codec),
            (Format::Pcmu, codec) => codec == Codec::Pcmu,
            (Format::Pcma, codec) => codec == Codec::Pcma,
            (Format::Aac, codec) => codec == Codec::Aac,
        }
    }
}

/// The best offer NeuroWatch can send, or why there is none: one that is
/// wished for, else G.711 µ-law, A-law and AAC in that order.
pub(super) fn choose_for(offers: &[Offer], wish: Wish) -> Result<Backchannel, Refusal> {
    if offers.is_empty() {
        return Err(Refusal::NoBackchannel);
    }
    let mut usable: Vec<Backchannel> = Vec::new();
    let mut refused: Vec<String> = Vec::new();
    for offer in offers {
        match codec_of(offer) {
            Ok((codec, rate, channels)) => usable.push(Backchannel {
                stream: offer.stream,
                codec,
                payload: offer.payload,
                rate,
                channels,
            }),
            Err(name) => {
                if refused.len() <= MAX_NAMED && !refused.contains(&name) {
                    refused.push(name);
                }
            }
        }
    }
    usable
        .into_iter()
        .min_by_key(|back| (!wish.wants(back.codec), back.codec))
        .ok_or(Refusal::Unsupported(refused))
}

#[cfg(test)]
mod tests {
    use super::*;

    const HEAD: &str = "v=0\r\no=- 0 0 IN IP4 127.0.0.1\r\ns=Test\r\nt=0 0\r\n";
    /// A video stream, then one speaker line listing AAC first, then G.711.
    const MIXED: &str = "m=video 0 RTP/AVP 96\r\na=rtpmap:96 H264/90000\r\na=recvonly\r\nm=audio 0 RTP/AVP 97 0 8\r\na=control:trackID=2\r\na=rtpmap:97 MPEG4-GENERIC/16000/1\r\na=fmtp:97 streamtype=5; profile-level-id=15; Mode=AAC-hbr; config=1408; sizeLength=13; indexLength=3; indexDeltaLength=3\r\na=rtpmap:0 PCMU/8000\r\na=rtpmap:8 PCMA/8000\r\na=sendonly\r\n";
    /// Two speaker lines: AAC, then G.711.
    const TWO_LINES: &str = "m=audio 0 RTP/AVP 97\r\na=rtpmap:97 MPEG4-GENERIC/16000\r\na=sendonly\r\nm=audio 0 RTP/AVP 0\r\na=rtpmap:0 PCMU/8000\r\na=sendonly\r\n";

    fn sdp(body: &str) -> String {
        format!("{HEAD}{body}")
    }

    fn offer(encoding: &str, payload: u32, rate: u32, channels: u32) -> Offer {
        Offer {
            stream: 0,
            payload,
            encoding: encoding.into(),
            rate,
            channels,
            fmtp: Vec::new(),
        }
    }

    fn with_fmtp(mut offer: Offer, pairs: &[(&str, &str)]) -> Offer {
        offer.fmtp = pairs
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect();
        offer
    }

    fn aac_line(stream: u32) -> Offer {
        Offer {
            stream,
            ..offer("MPEG4-GENERIC", 97, 16000, 1)
        }
    }

    fn g711_line(stream: u32) -> Offer {
        Offer {
            stream,
            ..offer("PCMU", 0, 8000, 1)
        }
    }

    #[test]
    fn every_format_of_every_send_only_audio_line_is_an_offer() {
        let found = offers(&sdp(MIXED));
        assert_eq!(found.len(), 3, "{found:?}");
        let names: Vec<(u32, u32, &str, u32, u32)> = found
            .iter()
            .map(|o| (o.stream, o.payload, o.encoding.as_str(), o.rate, o.channels))
            .collect();
        assert_eq!(
            names,
            [
                (1, 97, "MPEG4-GENERIC", 16000, 1),
                (1, 0, "PCMU", 8000, 1),
                (1, 8, "PCMA", 8000, 1)
            ]
        );
        let aac = found.first().unwrap();
        let mode = ("mode".to_owned(), "AAC-hbr".to_owned());
        let config = ("config".to_owned(), "1408".to_owned());
        assert!(aac.fmtp.contains(&mode) && aac.fmtp.contains(&config));
        assert!(found.get(1).unwrap().fmtp.is_empty());
        // Separate send-only lines are separate streams.
        let two = offers(&sdp(TWO_LINES));
        let streams: Vec<(u32, &str)> = two
            .iter()
            .map(|o| (o.stream, o.encoding.as_str()))
            .collect();
        assert_eq!(streams, [(0, "MPEG4-GENERIC"), (1, "PCMU")]);
    }

    #[test]
    fn static_payload_types_without_rtpmap_are_named() {
        let found = offers(&sdp("m=audio 0 RTP/AVP 0 8 9 18 101\r\na=sendonly\r\n"));
        let names: Vec<(&str, u32)> = found
            .iter()
            .map(|o| (o.encoding.as_str(), o.rate))
            .collect();
        assert_eq!(
            names,
            [
                ("PCMU", 8000),
                ("PCMA", 8000),
                ("G722", 8000),
                ("G729", 8000),
                ("payload type 101", 0)
            ]
        );
        // An rtpmap of a payload type not on the line is not used.
        let other = offers(&sdp(
            "m=audio 0 RTP/AVP 0\r\na=rtpmap:8 PCMA/8000\r\na=sendonly\r\n",
        ));
        assert_eq!(other.first().map(|o| o.encoding.as_str()), Some("PCMU"));
    }

    #[test]
    fn send_only_comes_from_the_section_or_the_session() {
        // Session-level sendonly covers a section that says nothing.
        let session = offers(&format!(
            "{HEAD}a=sendonly\r\nm=audio 0 RTP/AVP 0\r\na=rtpmap:0 PCMU/8000\r\n"
        ));
        assert_eq!(session.len(), 1);
        // A section's own direction wins over the session's.
        let overridden = offers(&format!(
            "{HEAD}a=sendonly\r\nm=audio 0 RTP/AVP 0\r\na=recvonly\r\nm=audio 0 RTP/AVP 8\r\n"
        ));
        let streams: Vec<(u32, &str)> = overridden
            .iter()
            .map(|o| (o.stream, o.encoding.as_str()))
            .collect();
        assert_eq!(streams, [(1, "PCMA")]);
        // The camera's own sound is not its speaker.
        for body in [
            "m=audio 0 RTP/AVP 0\r\na=recvonly\r\n",
            "m=audio 0 RTP/AVP 0\r\n",
            "m=audio 0 RTP/AVP 0\r\na=sendrecv\r\n",
        ] {
            assert!(offers(&sdp(body)).is_empty(), "{body}");
        }
    }

    #[test]
    fn g711_is_preferred_over_aac_in_any_order() {
        let line = |body: &str| {
            choose(&offers(&sdp(&format!(
                "m=audio 0 RTP/AVP {body}\r\na=rtpmap:97 MPEG4-GENERIC/16000/1\r\na=sendonly\r\n"
            ))))
        };
        let mulaw = line("97 0 8").unwrap();
        assert_eq!(
            mulaw,
            Backchannel {
                stream: 0,
                codec: Codec::Pcmu,
                payload: 0,
                rate: 8000,
                channels: 1
            }
        );
        assert_eq!(line("97 8").unwrap().codec, Codec::Pcma);
        assert_eq!(line("97 8").unwrap().payload, 8);
        let aac = line("97").unwrap();
        assert_eq!(
            aac,
            Backchannel {
                stream: 0,
                codec: Codec::Aac,
                payload: 97,
                rate: 16000,
                channels: 1
            }
        );
        // Separate lines, either order.
        assert_eq!(choose(&[aac_line(0), g711_line(1)]).unwrap().stream, 1);
        assert_eq!(choose(&[g711_line(0), aac_line(1)]).unwrap().stream, 0);
        // µ-law before A-law, wherever it is.
        let alaw = Offer {
            stream: 0,
            ..offer("PCMA", 8, 8000, 1)
        };
        let both = choose(&[alaw, g711_line(1)]).unwrap();
        assert_eq!((both.codec, both.stream), (Codec::Pcmu, 1));
        // Equals: the first in the description.
        let first = choose(&[aac_line(0), aac_line(1)]).unwrap();
        assert_eq!(first.stream, 0);
        assert_eq!(Codec::Aac.label(), "AAC");
        assert_eq!(Codec::Pcmu.label(), "G.711 µ-law");
        assert_eq!(Codec::Pcma.label(), "G.711 A-law");
    }

    /// An MPEG4-GENERIC offer.
    fn mpeg4(payload: u32, rate: u32, channels: u32) -> Offer {
        offer("MPEG4-GENERIC", payload, rate, channels)
    }

    /// The codec, rate and channels chosen for `offer` alone.
    fn chosen(offer: Offer) -> (Codec, u32, u32) {
        let back = choose(&[offer]).unwrap();
        (back.codec, back.rate, back.channels)
    }

    /// The message for `offers`, which must be refused.
    fn refused(offers: &[Offer]) -> String {
        match choose(offers) {
            Err(refusal) => refusal.message(),
            Ok(back) => panic!("chose {back:?}"),
        }
    }

    const AAC_MONO: &str =
        "m=audio 0 RTP/AVP 97\r\na=rtpmap:97 mpeg4-generic/16000\r\na=sendonly\r\n";
    const AAC_STEREO: &str =
        "m=audio 0 RTP/AVP 97\r\na=rtpmap:97 MPEG4-GENERIC/48000/2\r\na=sendonly\r\n";
    const VIDEO: &str = "m=video 0 RTP/AVP 96\r\na=rtpmap:96 H264/90000\r\na=recvonly\r\n";

    #[test]
    fn aac_uses_the_advertised_rate_and_channels() {
        assert_eq!(chosen(mpeg4(97, 16000, 1)), (Codec::Aac, 16000, 1));
        assert_eq!(chosen(mpeg4(96, 48000, 2)), (Codec::Aac, 48000, 2));
        // From the description: no channel count means mono.
        let mono = offers(&sdp(AAC_MONO)).pop().unwrap();
        assert_eq!(mono.encoding, "MPEG4-GENERIC");
        assert_eq!(mono.channels, 1);
        let stereo = offers(&sdp(AAC_STEREO)).pop().unwrap();
        assert_eq!(chosen(stereo), (Codec::Aac, 48000, 2));
        // config: AAC-LC, 16 kHz mono; AAC-LC, 48 kHz stereo.
        assert_eq!(aac_config("1408"), Some((2, 16000, 1)));
        assert_eq!(aac_config("1190"), Some((2, 48000, 2)));
        // Frequency index 15: the rate follows in 24 bits (16 kHz here).
        assert_eq!(aac_config("17801F4008"), Some((2, 16000, 1)));
        // The config takes precedence over the rtpmap.
        let disagree = with_fmtp(mpeg4(97, 8000, 2), &[("config", "1190")]);
        assert_eq!(chosen(disagree), (Codec::Aac, 48000, 2));
        // Channel configuration 0 keeps the rtpmap's count.
        let keep = with_fmtp(mpeg4(97, 16000, 2), &[("config", "1400")]);
        assert_eq!(chosen(keep), (Codec::Aac, 16000, 2));
        // An unreadable config is ignored.
        let junk = with_fmtp(mpeg4(97, 16000, 1), &[("config", "zz")]);
        assert_eq!(chosen(junk), (Codec::Aac, 16000, 1));
        assert_eq!(aac_config(""), None);
        assert_eq!(aac_config("1"), None);
        // Another object type (HE-AAC, 5) is still answered with AAC-LC.
        let he = with_fmtp(mpeg4(97, 16000, 1), &[("config", "2C08")]);
        assert_eq!(chosen(he), (Codec::Aac, 16000, 1));
        // The packing NeuroWatch sends is accepted.
        let hbr = with_fmtp(
            mpeg4(97, 16000, 1),
            &[
                ("mode", "aac-HBR"),
                ("sizelength", "13"),
                ("indexlength", "3"),
                ("indexdeltalength", "3"),
                ("streamtype", "5"),
            ],
        );
        assert_eq!(chosen(hbr), (Codec::Aac, 16000, 1));
    }

    #[test]
    fn unsupported_formats_are_named() {
        let opus = refused(&[offer("OPUS", 111, 48000, 2)]);
        assert_eq!(
            opus,
            "this camera's speaker takes only OPUS sound, which NeuroWatch cannot send \
             (it sends G.711 and AAC)"
        );
        let latm = refused(&[offer("MP4A-LATM", 96, 16000, 1)]);
        assert!(latm.contains("MP4A-LATM"), "{latm}");
        let lbr = with_fmtp(mpeg4(97, 16000, 1), &[("mode", "AAC-lbr")]);
        let lbr = refused(&[lbr]);
        assert!(lbr.contains("MPEG4-GENERIC (AAC-lbr)"), "{lbr}");
        let static_pt = refused(&[mpeg4(0, 16000, 1)]);
        assert!(static_pt.contains("AAC on payload type 0"), "{static_pt}");
        let odd_rate = refused(&[mpeg4(97, 11000, 1)]);
        assert!(odd_rate.contains("AAC at 11000 Hz"), "{odd_rate}");
        let surround = refused(&[mpeg4(97, 48000, 6)]);
        assert!(surround.contains("AAC with 6 channels"), "{surround}");
        let size = with_fmtp(mpeg4(97, 16000, 1), &[("sizelength", "6")]);
        let size = refused(&[size]);
        assert!(size.contains("sizelength"), "{size}");
        // Two and three names.
        let opus = offer("OPUS", 111, 48000, 2);
        let g726 = offer("G726-32", 2, 8000, 1);
        let two = refused(&[opus.clone(), g726.clone()]);
        assert!(two.contains("only OPUS or G726-32 sound"), "{two}");
        let three = refused(&[
            opus,
            g726,
            offer("OPUS", 112, 48000, 2),
            offer("L16", 11, 44100, 1),
        ]);
        assert!(three.contains("only OPUS, G726-32 or L16 sound"), "{three}");
        // No send-only audio: video only, or nothing.
        let video = offers(&sdp(VIDEO));
        assert_eq!(choose(&video), Err(Refusal::NoBackchannel));
        assert_eq!(choose(&[]), Err(Refusal::NoBackchannel));
        let none = Refusal::NoBackchannel.message();
        assert!(none.contains("no ONVIF audio backchannel"), "{none}");
        // Twenty hostile names: short, clean, four named and "and others".
        let mut body = String::from("m=audio 0 RTP/AVP");
        for pt in 100..120 {
            body.push_str(&format!(" {pt}"));
        }
        body.push_str("\r\na=sendonly\r\n");
        for pt in 100..120 {
            body.push_str(&format!(
                "a=rtpmap:{pt} \u{7}EVIL\u{1b}[31m{pt}{}\u{0}/8000\r\n",
                "X".repeat(200)
            ));
        }
        let message = refused(&offers(&sdp(&body)));
        assert!(message.chars().count() <= 300, "{}", message.len());
        assert!(!message.chars().any(char::is_control), "{message:?}");
        assert!(message.contains("and others"), "{message}");
        assert_eq!(message.matches("EVIL").count(), 4, "{message}");
        // Worst case: four names of the longest kind still fit.
        let long = |pt: u32| {
            let mode = format!("{pt}{}", "M".repeat(70));
            with_fmtp(mpeg4(96 + pt, 16000, 1), &[("mode", mode.as_str())])
        };
        let worst = refused(&(0..10).map(long).collect::<Vec<_>>());
        assert!(worst.chars().count() <= 300, "{}", worst.chars().count());
    }

    #[test]
    fn hostile_sdp_never_panics() {
        let huge_line = format!("a={}", "x".repeat(1 << 20));
        let formats: Vec<String> = (0..10_000).map(|n| (n % 128).to_string()).collect();
        let many_formats = format!("m=audio 0 RTP/AVP {}\r\na=sendonly\r\n", formats.join(" "));
        let rtpmap = |map: &str| {
            sdp(&format!(
                "m=audio 0 RTP/AVP 97\r\na=rtpmap:97 {map}\r\na=sendonly\r\n"
            ))
        };
        for text in [
            String::new(),
            huge_line,
            sdp("m=audio\r\na=sendonly\r\n"),
            sdp("m=audio 0 RTP/AVP x -1 128 9999999999\r\na=sendonly\r\n"),
            sdp(&many_formats),
            rtpmap("MPEG4-GENERIC"),
            rtpmap("MPEG4-GENERIC/0"),
            rtpmap("MPEG4-GENERIC/16000/4294967295"),
            rtpmap("MPEG4-GENERIC/16000/99999999999999"),
            rtpmap("/"),
            rtpmap(""),
            sdp("m=audio 0 RTP/AVP 97\r\na=rtpmap:\r\na=fmtp:\r\n"),
            sdp("m=audio 0 RTP/AVP 97\r\na=fmtp:97\r\n"),
            sdp("m=audio 0 RTP/AVP 97\r\na=fmtp:97 ;;=;config=\r\n"),
            sdp("a=rtpmap:0 PCMU/8000\r\n"),
            "\u{0}\u{ffff}m=audio 0 RTP/AVP 0\r\n".into(),
        ] {
            let found = offers(&text);
            assert!(found.len() <= MAX_FORMATS * MAX_SECTIONS as usize);
            let _ = choose(&found).map_err(|refusal| refusal.message());
        }
        let many = offers(&sdp(&many_formats));
        assert_eq!(many.len(), MAX_FORMATS);
        // Sections beyond the limit are not read.
        let sections = sdp(&"m=audio 0 RTP/AVP 0\r\na=sendonly\r\n".repeat(40));
        assert_eq!(offers(&sections).len(), MAX_SECTIONS as usize);
        // A config too long or with a huge object type escape.
        for config in ["F".repeat(1000), "FFFFFFFFFFFF".into(), "F8".into()] {
            let _ = aac_config(&config);
        }
        // Random bytes.
        let mut state: u64 = 0x9E37_79B9_7F4A_7C15;
        let mut next = move || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state
        };
        let alphabet =
            b"m=audio 0RTP/AVP97 08a:rtpmapfmtpMPEG4-GENERIC/16000/1sendonlyconfig=1408;mode\r\n";
        for round in 0..5_000 {
            let len = (next() % 300) as usize;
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
            let text = String::from_utf8_lossy(&bytes);
            let _ = choose(&offers(&text)).map_err(|refusal| refusal.message());
            let _ = aac_config(&text);
        }
    }

    /// A real EZVIZ camera's description, shortened: its speaker line lists G.711 as
    /// well, but stays silent with it; its microphone sends AAC.
    const EZVIZ: &str = "m=video 0 RTP/AVP 96\r\na=rtpmap:96 H265/90000\r\na=recvonly\r\nm=audio 0 RTP/AVP 104\r\na=rtpmap:104 mpeg4-generic/16000/1\r\na=recvonly\r\nm=audio 0 RTP/AVP 0 104\r\na=rtpmap:0 PCMU/8000/1\r\na=rtpmap:104 mpeg4-generic/16000/1\r\na=fmtp:104 profile-level-id=15; streamtype=5; mode=AAC-hbr; config=1408; SizeLength=13; IndexLength=3; IndexDeltaLength=3\r\na=sendonly\r\n";

    fn picked(body: &str, format: Format, aac: bool) -> Codec {
        let text = sdp(body);
        let microphone = microphone(&text);
        let wish = Wish {
            format,
            microphone,
            aac,
        };
        choose_for(&offers(&text), wish).unwrap().codec
    }

    #[test]
    fn the_speaker_gets_the_format_of_the_cameras_own_microphone() {
        assert_eq!(microphone(&sdp(EZVIZ)), Some(Codec::Aac));
        assert_eq!(picked(EZVIZ, Format::Automatic, true), Codec::Aac);
        let alaw = EZVIZ
            .replace(
                "RTP/AVP 104\r\na=rtpmap:104 mpeg4-generic/16000/1",
                "RTP/AVP 8",
            )
            .replace("RTP/AVP 0 104", "RTP/AVP 0 8 104");
        assert_eq!(picked(&alaw, Format::Automatic, true), Codec::Pcma);
        // No microphone, one in a format of its own, or no AAC encoder here:
        // G.711 as ever.
        assert_eq!(microphone(&sdp(MIXED)), None);
        assert_eq!(picked(MIXED, Format::Automatic, true), Codec::Pcmu);
        let opus = EZVIZ.replacen("mpeg4-generic/16000", "opus/48000", 1);
        assert_eq!(picked(&opus, Format::Automatic, true), Codec::Pcmu);
        assert_eq!(picked(EZVIZ, Format::Automatic, false), Codec::Pcmu);
    }

    #[test]
    fn a_format_chosen_for_the_camera_wins_where_its_speaker_takes_it() {
        assert_eq!(picked(EZVIZ, Format::Pcmu, true), Codec::Pcmu);
        assert_eq!(picked(MIXED, Format::Pcma, true), Codec::Pcma);
        assert_eq!(picked(MIXED, Format::Aac, true), Codec::Aac);
        assert_eq!(picked(MIXED, Format::Aac, false), Codec::Pcmu);
        let only = "m=audio 0 RTP/AVP 8\r\na=sendonly\r\n";
        assert_eq!(picked(only, Format::Aac, true), Codec::Pcma);
    }
}
