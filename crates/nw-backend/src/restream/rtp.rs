//! RTP packets (RFC 3550) of the restreamed media, and the RTCP sender
//! reports that tie their timestamps to the wall clock.
//!
//! - H.264 (RFC 6184): a single NAL unit per packet, or FU-A fragments.
//! - H.265 (RFC 7798): a single NAL unit per packet, or FU fragments.
//! - AAC (RFC 3640 `AAC-hbr`): one access unit per packet with a 13-bit
//!   size and 3-bit index header, fragmented when it does not fit.
//! - G.711 (RFC 3551 PCMU/PCMA): the samples as they are.
//! - VP8 (RFC 7741): a one-byte payload descriptor.
//!
//! Every packet is at most [`MTU`] bytes; the last packet of a picture
//! carries the marker bit. Packetizing never panics on malformed input:
//! what cannot be sent is left out.

/// Largest RTP packet sent, header included (fits an Ethernet frame with
/// room for IP, UDP and a tunnel).
pub const MTU: usize = 1400;
pub const HEADER_LEN: usize = 12;
/// Smallest packet size a packetizer accepts (tests use small ones).
const MIN_MTU: usize = HEADER_LEN + 16;

/// How a track's frames become RTP payloads.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Payload {
    /// Annex-B access units.
    H264,
    /// Annex-B access units.
    H265,
    /// Raw AAC access units (no ADTS header).
    Aac,
    /// μ-law or A-law samples, interleaved when `channels` > 1.
    G711 {
        channels: u8,
    },
    Vp8,
}

/// One track's packetizer: its payload type, SSRC and sequence numbers.
#[derive(Debug, Clone)]
pub struct Packetizer {
    payload: Payload,
    payload_type: u8,
    ssrc: u32,
    seq: u16,
    mtu: usize,
    packets: u32,
    octets: u32,
}

impl Packetizer {
    pub fn new(payload: Payload, payload_type: u8, ssrc: u32, first_seq: u16) -> Self {
        Self {
            payload,
            payload_type: payload_type & 0x7f,
            ssrc,
            seq: first_seq,
            mtu: MTU,
            packets: 0,
            octets: 0,
        }
    }

    /// With packets of at most `mtu` bytes (tests).
    #[cfg(test)]
    pub fn with_mtu(mut self, mtu: usize) -> Self {
        self.mtu = mtu.max(MIN_MTU);
        self
    }

    pub fn ssrc(&self) -> u32 {
        self.ssrc
    }

    /// The sequence number the next packet gets.
    pub fn next_seq(&self) -> u16 {
        self.seq
    }

    fn room(&self) -> usize {
        self.mtu.max(MIN_MTU) - HEADER_LEN
    }

    fn packet(&mut self, marker: bool, timestamp: u32, parts: &[&[u8]]) -> Vec<u8> {
        let length: usize = parts.iter().map(|part| part.len()).sum();
        let mut packet = Vec::with_capacity(HEADER_LEN + length);
        packet.push(0x80);
        packet.push(self.payload_type | if marker { 0x80 } else { 0 });
        packet.extend_from_slice(&self.seq.to_be_bytes());
        packet.extend_from_slice(&timestamp.to_be_bytes());
        packet.extend_from_slice(&self.ssrc.to_be_bytes());
        for part in parts {
            packet.extend_from_slice(part);
        }
        self.seq = self.seq.wrapping_add(1);
        self.packets = self.packets.wrapping_add(1);
        self.octets = self
            .octets
            .wrapping_add(u32::try_from(length).unwrap_or(u32::MAX));
        packet
    }

    /// The RTP packets of one frame (a whole access unit, one AAC frame or a
    /// run of G.711 samples) at `timestamp`.
    pub fn packetize(&mut self, data: &[u8], timestamp: u32) -> Vec<Vec<u8>> {
        match self.payload {
            Payload::H264 => self.h264(data, timestamp),
            Payload::H265 => self.h265(data, timestamp),
            Payload::Aac => self.aac(data, timestamp),
            Payload::G711 { channels } => self.g711(data, timestamp, channels),
            Payload::Vp8 => self.vp8(data, timestamp),
        }
    }

    fn h264(&mut self, data: &[u8], timestamp: u32) -> Vec<Vec<u8>> {
        let nals = nal_units(data);
        let room = self.room();
        let mut out = Vec::new();
        let count = nals.len();
        for (index, nal) in nals.into_iter().enumerate() {
            let last_nal = index + 1 == count;
            if nal.len() <= room {
                out.push(self.packet(last_nal, timestamp, &[nal]));
                continue;
            }
            let Some((&header, body)) = nal.split_first() else {
                continue;
            };
            let indicator = (header & 0xe0) | 28;
            let kind = header & 0x1f;
            let pieces: Vec<&[u8]> = body.chunks(room - 2).collect();
            let last_piece = pieces.len().saturating_sub(1);
            for (at, piece) in pieces.into_iter().enumerate() {
                let start = if at == 0 { 0x80 } else { 0 };
                let end = if at == last_piece { 0x40 } else { 0 };
                let marker = last_nal && at == last_piece;
                out.push(self.packet(
                    marker,
                    timestamp,
                    &[&[indicator, start | end | kind], piece],
                ));
            }
        }
        out
    }

    fn h265(&mut self, data: &[u8], timestamp: u32) -> Vec<Vec<u8>> {
        let nals = nal_units(data);
        let room = self.room();
        let mut out = Vec::new();
        let count = nals.len();
        for (index, nal) in nals.into_iter().enumerate() {
            let last_nal = index + 1 == count;
            if nal.len() <= room {
                out.push(self.packet(last_nal, timestamp, &[nal]));
                continue;
            }
            let (Some(&first), Some(&second), Some(body)) = (nal.first(), nal.get(1), nal.get(2..))
            else {
                continue;
            };
            let kind = (first >> 1) & 0x3f;
            let header = [(first & 0x81) | (49 << 1), second];
            let pieces: Vec<&[u8]> = body.chunks(room - 3).collect();
            let last_piece = pieces.len().saturating_sub(1);
            for (at, piece) in pieces.into_iter().enumerate() {
                let start = if at == 0 { 0x80 } else { 0 };
                let end = if at == last_piece { 0x40 } else { 0 };
                let marker = last_nal && at == last_piece;
                let fu = [start | end | kind];
                out.push(self.packet(marker, timestamp, &[&header, &fu, piece]));
            }
        }
        out
    }

    fn aac(&mut self, data: &[u8], timestamp: u32) -> Vec<Vec<u8>> {
        // 13 bits of size.
        let Ok(size) = u16::try_from(data.len()) else {
            return Vec::new();
        };
        if data.is_empty() || size >= 1 << 13 {
            return Vec::new();
        }
        let header = [0x00, 0x10, (size >> 5) as u8, ((size & 0x1f) << 3) as u8];
        let room = self.room() - header.len();
        let pieces: Vec<&[u8]> = data.chunks(room).collect();
        let last_piece = pieces.len().saturating_sub(1);
        pieces
            .into_iter()
            .enumerate()
            .map(|(at, piece)| self.packet(at == last_piece, timestamp, &[&header, piece]))
            .collect()
    }

    fn g711(&mut self, data: &[u8], timestamp: u32, channels: u8) -> Vec<Vec<u8>> {
        let channels = usize::from(channels.max(1));
        // Whole sample frames per packet.
        let room = (self.room() / channels).max(1) * channels;
        data.chunks(room)
            .enumerate()
            .map(|(at, piece)| {
                let offset = u32::try_from(at * room / channels).unwrap_or(0);
                self.packet(false, timestamp.wrapping_add(offset), &[piece])
            })
            .collect()
    }

    fn vp8(&mut self, data: &[u8], timestamp: u32) -> Vec<Vec<u8>> {
        let room = self.room() - 1;
        let pieces: Vec<&[u8]> = data.chunks(room).collect();
        let last_piece = pieces.len().saturating_sub(1);
        pieces
            .into_iter()
            .enumerate()
            .map(|(at, piece)| {
                // S bit on the first packet of partition 0, PID 0.
                let descriptor = [if at == 0 { 0x10 } else { 0x00 }];
                self.packet(at == last_piece, timestamp, &[&descriptor, piece])
            })
            .collect()
    }

    /// An RTCP sender report: this track's timestamp `rtp_time` was at
    /// wall-clock `ntp` (see [`ntp_from_unix_us`]).
    pub fn sender_report(&self, ntp: u64, rtp_time: u32) -> Vec<u8> {
        let mut report = Vec::with_capacity(28);
        report.extend_from_slice(&[0x80, 200, 0x00, 0x06]);
        report.extend_from_slice(&self.ssrc.to_be_bytes());
        report.extend_from_slice(&ntp.to_be_bytes());
        report.extend_from_slice(&rtp_time.to_be_bytes());
        report.extend_from_slice(&self.packets.to_be_bytes());
        report.extend_from_slice(&self.octets.to_be_bytes());
        report
    }
}

/// The 64-bit NTP time of `unix_us` (µs since the Unix epoch).
pub fn ntp_from_unix_us(unix_us: i64) -> u64 {
    const NTP_UNIX_OFFSET: u64 = 2_208_988_800;
    let unix_us = u64::try_from(unix_us).unwrap_or(0);
    let seconds = unix_us / 1_000_000 + NTP_UNIX_OFFSET;
    let fraction = ((unix_us % 1_000_000) << 32) / 1_000_000;
    (seconds << 32) | fraction
}

/// The NAL units of an Annex-B access unit, without start codes or the
/// zero bytes that pad them. Data without any start code is one NAL unit.
pub fn nal_units(data: &[u8]) -> Vec<&[u8]> {
    // (where the start code begins, where the NAL unit begins)
    let mut starts: Vec<(usize, usize)> = Vec::new();
    let mut at = 0;
    while at + 3 <= data.len() {
        if data.get(at..at + 3) == Some(&[0u8, 0, 1][..]) {
            let code = if at > 0 && data.get(at - 1) == Some(&0) {
                at - 1
            } else {
                at
            };
            starts.push((code, at + 3));
            at += 3;
        } else {
            at += 1;
        }
    }
    if starts.is_empty() {
        return if data.is_empty() {
            Vec::new()
        } else {
            vec![data]
        };
    }
    let mut nals = Vec::with_capacity(starts.len());
    for (index, (_, begin)) in starts.iter().enumerate() {
        let end = starts.get(index + 1).map_or(data.len(), |(code, _)| *code);
        let Some(mut nal) = data.get(*begin..end) else {
            continue;
        };
        while let Some((&0, rest)) = nal.split_last() {
            nal = rest;
        }
        if !nal.is_empty() {
            nals.push(nal);
        }
    }
    nals
}

/// A track's RTP clock: frame times (ns, any origin) as `rate` Hz
/// timestamps from a random start, carried on smoothly across a
/// connection loss (whose times start again elsewhere).
#[derive(Debug, Clone)]
pub struct Timeline {
    rate: u32,
    /// The time and timestamp everything is counted from.
    base: Option<(u64, u32)>,
    last: u32,
}

impl Timeline {
    pub fn new(rate: u32, start: u32) -> Self {
        Self {
            rate: rate.max(1),
            base: None,
            last: start,
        }
    }

    /// The timestamp of a frame at `time_ns`.
    pub fn at(&mut self, time_ns: u64) -> u32 {
        let step = self.rate / 25;
        let (base_ns, base_ts) = match self.base {
            Some((base_ns, base_ts)) if time_ns >= base_ns => (base_ns, base_ts),
            Some(_) => {
                // Time went back: count on from the last frame.
                let ts = self.last.wrapping_add(step);
                self.base = Some((time_ns, ts));
                (time_ns, ts)
            }
            None => {
                let ts = self.last;
                self.base = Some((time_ns, ts));
                (time_ns, ts)
            }
        };
        let ticks = u128::from(time_ns - base_ns) * u128::from(self.rate) / 1_000_000_000;
        let ts = base_ts.wrapping_add(ticks as u32);
        self.last = ts;
        ts
    }

    /// The frames that follow come from a new connection.
    pub fn discontinuity(&mut self) {
        if self.base.is_some() {
            self.last = self.last.wrapping_add(self.rate / 25);
        }
        self.base = None;
    }

    pub fn last(&self) -> u32 {
        self.last
    }
}

/// Reassembling packets into what was packetized (tests: this module's,
/// the server's and the relay's).
#[cfg(test)]
pub(crate) mod depacketize {
    /// The header fields of a packet: (marker, payload type, seq, ts, ssrc).
    pub fn header(packet: &[u8]) -> (bool, u8, u16, u32, u32) {
        assert!(packet.len() >= 12 && packet[0] == 0x80, "{packet:?}");
        (
            packet[1] & 0x80 != 0,
            packet[1] & 0x7f,
            u16::from_be_bytes([packet[2], packet[3]]),
            u32::from_be_bytes([packet[4], packet[5], packet[6], packet[7]]),
            u32::from_be_bytes([packet[8], packet[9], packet[10], packet[11]]),
        )
    }

    /// H.264 packets of one access unit as Annex-B (4-byte start codes).
    pub fn h264<P: AsRef<[u8]>>(packets: &[P]) -> Vec<u8> {
        let mut out = Vec::new();
        for packet in packets {
            let payload = &packet.as_ref()[12..];
            let kind = payload[0] & 0x1f;
            if kind == 28 {
                let fu = payload[1];
                if fu & 0x80 != 0 {
                    out.extend_from_slice(&[0, 0, 0, 1, (payload[0] & 0xe0) | (fu & 0x1f)]);
                }
                out.extend_from_slice(&payload[2..]);
            } else {
                out.extend_from_slice(&[0, 0, 0, 1]);
                out.extend_from_slice(payload);
            }
        }
        out
    }

    /// H.265 packets of one access unit as Annex-B (4-byte start codes).
    pub fn h265<P: AsRef<[u8]>>(packets: &[P]) -> Vec<u8> {
        let mut out = Vec::new();
        for packet in packets {
            let payload = &packet.as_ref()[12..];
            let kind = (payload[0] >> 1) & 0x3f;
            if kind == 49 {
                let fu = payload[2];
                if fu & 0x80 != 0 {
                    out.extend_from_slice(&[
                        0,
                        0,
                        0,
                        1,
                        (payload[0] & 0x81) | ((fu & 0x3f) << 1),
                        payload[1],
                    ]);
                }
                out.extend_from_slice(&payload[3..]);
            } else {
                out.extend_from_slice(&[0, 0, 0, 1]);
                out.extend_from_slice(payload);
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::depacketize::{self, header};
    use super::*;

    fn annex_b(nals: &[&[u8]]) -> Vec<u8> {
        nals.iter()
            .flat_map(|nal| [&[0u8, 0, 0, 1][..], *nal].concat())
            .collect()
    }

    #[test]
    fn nal_units_split_on_three_and_four_byte_start_codes() {
        let data = [
            0, 0, 0, 1, 0x67, 1, 2, 0, 0, 1, 0x68, 3, 0, 0, 0, 0, 1, 0x65, 4, 0, 0,
        ];
        assert_eq!(
            nal_units(&data),
            vec![&[0x67, 1, 2][..], &[0x68, 3][..], &[0x65, 4][..]]
        );
        assert_eq!(nal_units(&[0x41, 9]), vec![&[0x41, 9][..]]);
        assert!(nal_units(&[]).is_empty());
        assert!(nal_units(&[0, 0, 1]).is_empty());
    }

    #[test]
    fn a_small_nal_unit_is_one_packet_with_the_marker() {
        let mut packetizer = Packetizer::new(Payload::H264, 96, 0xdead_beef, 65_535);
        let packets = packetizer.packetize(&annex_b(&[&[0x41, 1, 2, 3]]), 9000);
        assert_eq!(packets.len(), 1);
        assert_eq!(header(&packets[0]), (true, 96, 65_535, 9000, 0xdead_beef));
        assert_eq!(&packets[0][12..], &[0x41, 1, 2, 3]);
        assert_eq!(packetizer.next_seq(), 0, "sequence numbers wrap");
    }

    #[test]
    fn a_large_idr_is_split_into_fu_a_and_reassembles_byte_equal() {
        let sps = [0x67, 0x42, 0x00, 0x1e, 0xab];
        let pps = [0x68, 0xce, 0x3c, 0x80];
        let mut idr = vec![0x65];
        idr.extend((0..5000u32).map(|i| (i % 251) as u8 | 1));
        let au = annex_b(&[&sps, &pps, &idr]);
        let mut packetizer = Packetizer::new(Payload::H264, 96, 1, 100);
        let packets = packetizer.packetize(&au, 1234);
        assert!(packets.len() > 4);
        assert!(packets.iter().all(|p| p.len() <= MTU));
        let markers: Vec<bool> = packets.iter().map(|p| header(p).0).collect();
        assert_eq!(markers.iter().filter(|m| **m).count(), 1);
        assert!(markers[markers.len() - 1], "the marker is on the last one");
        let seqs: Vec<u16> = packets.iter().map(|p| header(p).2).collect();
        assert_eq!(seqs, (100..100 + packets.len() as u16).collect::<Vec<_>>());
        // FU-A: indicator type 28 with the NAL's NRI, S on the first, E on the last.
        let fragments: Vec<&Vec<u8>> = packets.iter().filter(|p| p[12] & 0x1f == 28).collect();
        assert_eq!(fragments[0][12], 0x60 | 28);
        assert_eq!(fragments[0][13], 0x80 | 5);
        assert_eq!(fragments[fragments.len() - 1][13], 0x40 | 5);
        assert_eq!(depacketize::h264(&packets), au);
    }

    #[test]
    fn h265_fragments_carry_the_fu_header_bits() {
        let vps = [0x40, 0x01, 0x0c];
        let mut idr = vec![0x26, 0x01];
        idr.extend((0..3000u32).map(|i| (i % 200) as u8 | 1));
        let au = annex_b(&[&vps, &idr]);
        let mut packetizer = Packetizer::new(Payload::H265, 97, 7, 0);
        let packets = packetizer.packetize(&au, 0);
        assert_eq!(&packets[0][12..], &vps, "small NAL alone");
        let first_fu = &packets[1];
        assert_eq!((first_fu[12] >> 1) & 0x3f, 49);
        assert_eq!(first_fu[13], 0x01);
        assert_eq!(first_fu[14], 0x80 | 19, "S bit and IDR_W_RADL");
        let last = &packets[packets.len() - 1];
        assert_eq!(last[14], 0x40 | 19);
        assert!(header(last).0);
        assert!(packets.iter().all(|p| p.len() <= MTU));
        assert_eq!(depacketize::h265(&packets), au);
    }

    #[test]
    fn aac_gets_an_au_header_with_its_size() {
        let mut packetizer = Packetizer::new(Payload::Aac, 98, 3, 10);
        let frame = [0x21u8; 371];
        let packets = packetizer.packetize(&frame, 1024);
        assert_eq!(packets.len(), 1);
        let p = &packets[0];
        assert!(header(p).0);
        assert_eq!(&p[12..14], &[0x00, 0x10], "16 bits of AU headers");
        let size = (u16::from(p[14]) << 5) | (u16::from(p[15]) >> 3);
        assert_eq!(size, 371);
        assert_eq!(p[15] & 0x07, 0, "index 0");
        assert_eq!(&p[16..], &frame[..]);
        // Larger than a packet: fragments, each with the whole size.
        let big = [0x11u8; 3000];
        let packets = packetizer.packetize(&big, 2048);
        assert_eq!(packets.len(), 3);
        assert!(!header(&packets[0]).0 && header(&packets[2]).0);
        let size = (u16::from(packets[1][14]) << 5) | (u16::from(packets[1][15]) >> 3);
        assert_eq!(size, 3000);
        assert!(
            packetizer.packetize(&[0u8; 9000], 0).is_empty(),
            "over 13 bits"
        );
    }

    #[test]
    fn g711_runs_are_split_with_their_sample_times() {
        let mut packetizer = Packetizer::new(Payload::G711 { channels: 1 }, 0, 5, 0).with_mtu(112);
        let packets = packetizer.packetize(&[0xff; 250], 8000);
        assert_eq!(packets.len(), 3);
        assert_eq!(header(&packets[1]).3, 8100);
        assert_eq!(header(&packets[2]).3, 8200);
        assert_eq!(packets[2].len(), 12 + 50);
        assert!(packets.iter().all(|p| !header(p).0));
    }

    #[test]
    fn vp8_packets_set_the_s_bit_on_the_first_only() {
        let mut packetizer = Packetizer::new(Payload::Vp8, 96, 9, 0);
        let frame = [0x9du8; 2000];
        let packets = packetizer.packetize(&frame, 0);
        assert_eq!(packets.len(), 2);
        assert_eq!(packets[0][12], 0x10);
        assert_eq!(packets[1][12], 0x00);
        assert!(!header(&packets[0]).0 && header(&packets[1]).0);
        let joined: Vec<u8> = packets.iter().flat_map(|p| p[13..].to_vec()).collect();
        assert_eq!(joined, frame);
    }

    #[test]
    fn malformed_input_never_panics() {
        for payload in [
            Payload::H264,
            Payload::H265,
            Payload::Aac,
            Payload::G711 { channels: 2 },
            Payload::Vp8,
        ] {
            let mut packetizer = Packetizer::new(payload, 96, 1, 0).with_mtu(0);
            let data: [&[u8]; 6] = [
                &[],
                &[0],
                &[0, 0, 1],
                &[0, 0, 1, 0x7c],
                &[0, 0, 0, 1, 0x62],
                &[0xff; 4000],
            ];
            for data in data {
                let _ = packetizer.packetize(data, 0);
            }
        }
    }

    #[test]
    fn sender_reports_count_packets_and_octets() {
        let mut packetizer = Packetizer::new(Payload::Vp8, 96, 0x0102_0304, 0);
        packetizer.packetize(&[1; 10], 0);
        let report = packetizer.sender_report(0x1122_3344_5566_7788, 4321);
        assert_eq!(report.len(), 28);
        assert_eq!(&report[..4], &[0x80, 200, 0, 6]);
        assert_eq!(&report[4..8], &[1, 2, 3, 4]);
        assert_eq!(u32::from_be_bytes(report[16..20].try_into().unwrap()), 4321);
        assert_eq!(u32::from_be_bytes(report[20..24].try_into().unwrap()), 1);
        assert_eq!(u32::from_be_bytes(report[24..28].try_into().unwrap()), 11);
        let ntp = ntp_from_unix_us(1_500_000);
        assert_eq!(ntp >> 32, 2_208_988_801);
        assert_eq!(ntp & 0xffff_ffff, 1 << 31);
    }

    #[test]
    fn timelines_count_in_their_rate_and_carry_on_across_a_loss() {
        let mut clock = Timeline::new(90_000, 1000);
        assert_eq!(clock.at(5_000_000_000), 1000);
        assert_eq!(clock.at(5_040_000_000), 1000 + 3600);
        clock.discontinuity();
        // The new connection's times start elsewhere.
        assert_eq!(clock.at(2_000_000_000), 1000 + 3600 + 3600);
        assert_eq!(clock.at(3_000_000_000), 1000 + 7200 + 90_000);
        // Back in time without a discontinuity.
        assert_eq!(clock.at(1_000_000_000), 1000 + 7200 + 90_000 + 3600);
        assert_eq!(clock.last(), 1000 + 7200 + 90_000 + 3600);
        let mut audio = Timeline::new(8000, u32::MAX);
        audio.at(0);
        assert_eq!(audio.at(1_000_000_000), 7999, "wraps");
    }
}
