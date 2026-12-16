use super::*;

pub(crate) fn unhex(text: &str) -> Vec<u8> {
    (0..text.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&text[i..i + 2], 16).unwrap())
        .collect()
}

// Parameter sets from x264 and x265 (High 1080p; Main 1080p).
pub(crate) const H264_SPS: &str = "67640028acd940780227e5c044000003000400000300503c60c658";
pub(crate) const H264_PPS: &str = "68ebe3cb22c0";
const H265_VPS: &str = "40010c01ffff016000000300900000030000030078959809";
const H265_SPS: &str =
    "420101016000000300900000030000030078a003c08010e596566924caf0168080000003008000000504";
const H265_PPS: &str = "4401c172b46240";
/// AAC-LC, 48 kHz, stereo.
pub(crate) const AAC_48K_STEREO: [u8; 2] = [0x11, 0x90];

pub(crate) fn annexb(nals: &[&[u8]]) -> Vec<u8> {
    let mut out: Vec<u8> = Vec::new();
    for (at, nal) in nals.iter().enumerate() {
        // Both start code lengths, as cameras mix them.
        let start_code: &[u8] = if at.is_multiple_of(2) {
            &[0, 0, 0, 1]
        } else {
            &[0, 0, 1]
        };
        out.extend_from_slice(start_code);
        out.extend_from_slice(nal);
    }
    out
}

pub(crate) fn h264_keyframe(slice: &[u8]) -> Vec<u8> {
    annexb(&[&[0x09, 0xf0], &unhex(H264_SPS), &unhex(H264_PPS), slice])
}

fn h264_config() -> VideoConfig {
    VideoConfig::from_access_unit(Codec::H264, &h264_keyframe(&[0x65, 0x88, 0x84])).unwrap()
}

/// A parsed box: its type and body (after the 8-byte header).
#[derive(Debug, Clone, Copy)]
pub(crate) struct Bx<'a> {
    pub(crate) kind: [u8; 4],
    pub(crate) body: &'a [u8],
    /// Its offset in what was parsed.
    pub(crate) at: usize,
}

/// The boxes `data` is made of; they must cover it exactly.
pub(crate) fn boxes(data: &[u8]) -> Vec<Bx<'_>> {
    let mut out = Vec::new();
    let mut at = 0;
    while at < data.len() {
        let size = u32::from_be_bytes(data[at..at + 4].try_into().unwrap()) as usize;
        assert!(size >= 8, "box at {at} has size {size}");
        let kind: [u8; 4] = data[at + 4..at + 8].try_into().unwrap();
        out.push(Bx {
            kind,
            body: &data[at + 8..at + size],
            at,
        });
        at += size;
    }
    assert_eq!(at, data.len(), "boxes overrun their container");
    out
}

pub(crate) fn kinds(list: &[Bx<'_>]) -> Vec<String> {
    list.iter()
        .map(|b| String::from_utf8_lossy(&b.kind).into_owned())
        .collect()
}

pub(crate) fn child<'a>(data: &'a [u8], kind: &[u8; 4]) -> &'a [u8] {
    boxes(data)
        .into_iter()
        .find(|b| &b.kind == kind)
        .unwrap_or_else(|| panic!("no {}", String::from_utf8_lossy(kind)))
        .body
}

pub(crate) fn all<'a>(data: &'a [u8], kind: &[u8; 4]) -> Vec<&'a [u8]> {
    boxes(data)
        .into_iter()
        .filter(|b| &b.kind == kind)
        .map(|b| b.body)
        .collect()
}

/// Follow container boxes down `path`.
fn path<'a>(data: &'a [u8], path: &[&[u8; 4]]) -> &'a [u8] {
    path.iter().fold(data, |data, kind| child(data, kind))
}

pub(crate) fn be32(data: &[u8], at: usize) -> u32 {
    u32::from_be_bytes(data[at..at + 4].try_into().unwrap())
}

pub(crate) fn be64(data: &[u8], at: usize) -> u64 {
    u64::from_be_bytes(data[at..at + 8].try_into().unwrap())
}

/// The sample entry inside an `stsd` body (after version, flags and count).
fn sample_entry(stsd: &[u8]) -> Bx<'_> {
    assert_eq!(be32(stsd, 4), 1, "one sample entry");
    let entries = boxes(&stsd[8..]);
    assert_eq!(entries.len(), 1);
    entries[0]
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct TrunSample {
    pub(crate) duration: u32,
    pub(crate) size: u32,
    pub(crate) flags: Option<u32>,
    pub(crate) offset: Option<i32>,
}

pub(crate) struct Trun {
    pub(crate) version: u8,
    pub(crate) data_offset: i32,
    pub(crate) samples: Vec<TrunSample>,
}

pub(crate) fn trun(body: &[u8]) -> Trun {
    let flags = be32(body, 0) & 0x00ff_ffff;
    let count = be32(body, 4) as usize;
    assert!(flags & TRUN_DATA_OFFSET != 0);
    let data_offset = be32(body, 8) as i32;
    let mut at = 12;
    let mut samples = Vec::new();
    for _ in 0..count {
        let mut next = || {
            let value = be32(body, at);
            at += 4;
            value
        };
        let duration = next();
        let size = next();
        let flags_value = (flags & TRUN_FLAGS != 0).then(&mut next);
        let offset = (flags & TRUN_COMPOSITION_OFFSET != 0).then(|| next() as i32);
        samples.push(TrunSample {
            duration,
            size,
            flags: flags_value,
            offset,
        });
    }
    assert_eq!(at, body.len(), "trun length");
    Trun {
        version: body[0],
        data_offset,
        samples,
    }
}

/// (track id, base decode time, run) of each traf in a moof body.
pub(crate) fn trafs(moof: &[u8]) -> Vec<(u32, u64, Trun)> {
    all(moof, b"traf")
        .into_iter()
        .map(|traf| {
            let tfhd = child(traf, b"tfhd");
            let tfdt = child(traf, b"tfdt");
            assert_eq!(tfdt[0], 1, "64-bit tfdt");
            assert_eq!(
                be32(tfhd, 0) & TFHD_DEFAULT_BASE_IS_MOOF,
                TFHD_DEFAULT_BASE_IS_MOOF
            );
            (be32(tfhd, 4), be64(tfdt, 4), trun(child(traf, b"trun")))
        })
        .collect()
}

/// An access unit around `slice`. A NAL unit never ends in a zero byte
/// (H.264 and H.265 NAL unit semantics): zeros after one belong to the byte
/// stream and are not part of the sample.
pub(crate) fn video_unit(slice: &[u8], keyframe: bool) -> Vec<u8> {
    assert_ne!(slice.last(), Some(&0), "NAL units end in a non-zero byte");
    if keyframe {
        h264_keyframe(slice)
    } else {
        annexb(&[&[0x09, 0x30], slice])
    }
}

const MS: u64 = 1_000_000;
/// Where the test streams' clocks start.
const BASE: u64 = 10_000 * MS;

/// A keyframe decoded at `dts` and shown at `pts`.
fn keyframe_at(access_unit: &[u8], dts_ns: u64, pts_ns: u64) -> VideoSample<'_> {
    VideoSample {
        access_unit,
        dts_ns,
        pts_ns,
        keyframe: true,
    }
}

/// A writer that started with an H.264 keyframe decoded and shown at `BASE`.
fn h264_writer(audio: Option<AudioConfig>) -> (Fmp4Writer, Vec<u8>) {
    let key = h264_keyframe(&[0x65, 0x88, 0x84]);
    Fmp4Writer::new(h264_config(), audio, &keyframe_at(&key, BASE, BASE)).unwrap()
}

#[test]
fn h264_header_has_the_movie_tracks_and_avcc() {
    let audio = AudioConfig::from_audio_specific_config(&AAC_48K_STEREO).unwrap();
    let (writer, header) = h264_writer(Some(audio));
    // The first picture waits for the next one.
    assert_eq!(writer.position(), header.len() as u64);
    let top = boxes(&header);
    assert_eq!(kinds(&top), ["ftyp", "moov"]);
    assert_eq!(&top[0].body[..4], b"iso6");
    let moov = top[1].body;
    assert_eq!(kinds(&boxes(moov)), ["mvhd", "trak", "trak", "mvex"]);
    assert_eq!(be32(child(moov, b"mvhd"), 4 + 92), 3, "next_track_ID");
    let traks = all(moov, b"trak");
    // No edit list: the keyframe is decoded when it is shown.
    assert_eq!(kinds(&boxes(traks[0])), ["tkhd", "mdia"]);
    assert_eq!(kinds(&boxes(traks[1])), ["tkhd", "mdia"]);
    // Video: track 1, 1920x1080 in 16.16, 90 kHz.
    let tkhd = child(traks[0], b"tkhd");
    assert_eq!(be32(tkhd, 12), 1);
    assert_eq!((be32(tkhd, 76), be32(tkhd, 80)), (1920 << 16, 1080 << 16));
    let mdhd = path(traks[0], &[b"mdia", b"mdhd"]);
    assert_eq!(be32(mdhd, 12), VIDEO_TIMESCALE);
    assert_eq!(&path(traks[0], &[b"mdia", b"hdlr"])[8..12], b"vide");
    let stbl = path(traks[0], &[b"mdia", b"minf", b"stbl"]);
    assert_eq!(
        kinds(&boxes(stbl)),
        ["stsd", "stts", "stsc", "stsz", "stco"]
    );
    let avc1 = sample_entry(child(stbl, b"stsd"));
    assert_eq!(&avc1.kind, b"avc1");
    assert_eq!(
        (
            u16::from_be_bytes([avc1.body[24], avc1.body[25]]),
            u16::from_be_bytes([avc1.body[26], avc1.body[27]])
        ),
        (1920, 1080)
    );
    let avcc = child(&avc1.body[78..], b"avcC");
    let sps = unhex(H264_SPS);
    let pps = unhex(H264_PPS);
    assert_eq!(
        &avcc[..5],
        &[1, 0x64, 0x00, 0x28, 0xff],
        "High@4.0, 4-byte lengths"
    );
    assert_eq!(avcc[5], 0xe1, "one SPS");
    assert_eq!(u16::from_be_bytes([avcc[6], avcc[7]]) as usize, sps.len());
    let at = 8 + sps.len();
    assert_eq!(&avcc[8..at], &sps[..]);
    assert_eq!(avcc[at], 1, "one PPS");
    assert_eq!(&avcc[at + 3..at + 3 + pps.len()], &pps[..]);
    // High profile: 4:2:0, 8 bits, no SPS extensions.
    assert_eq!(&avcc[at + 3 + pps.len()..], &[0xfd, 0xf8, 0xf8, 0]);
    // Sound: track 2, 48 kHz, mp4a with the AudioSpecificConfig.
    assert_eq!(be32(child(traks[1], b"tkhd"), 12), 2);
    assert_eq!(be32(path(traks[1], &[b"mdia", b"mdhd"]), 12), 48_000);
    assert_eq!(&path(traks[1], &[b"mdia", b"hdlr"])[8..12], b"soun");
    let stsd = path(traks[1], &[b"mdia", b"minf", b"stbl", b"stsd"]);
    let mp4a = sample_entry(stsd);
    assert_eq!(&mp4a.kind, b"mp4a");
    assert_eq!(u16::from_be_bytes([mp4a.body[16], mp4a.body[17]]), 2);
    assert_eq!(be32(mp4a.body, 24), 48_000 << 16);
    let esds = child(&mp4a.body[28..], b"esds");
    assert_eq!(audio_specific_config(&esds[4..]), AAC_48K_STEREO);
    // mvex: a trex per track.
    let trex = all(child(moov, b"mvex"), b"trex");
    assert_eq!(trex.len(), 2);
    assert_eq!((be32(trex[0], 4), be32(trex[1], 4)), (1, 2));
}

/// Walk the ES descriptor down to the DecoderSpecificInfo.
fn audio_specific_config(es: &[u8]) -> Vec<u8> {
    fn descriptor(data: &[u8]) -> (u8, &[u8], &[u8]) {
        let tag = data[0];
        let mut size = 0usize;
        let mut at = 1;
        loop {
            let byte = data[at];
            at += 1;
            size = (size << 7) | usize::from(byte & 0x7f);
            if byte & 0x80 == 0 {
                break;
            }
        }
        (tag, &data[at..at + size], &data[at + size..])
    }
    let (tag, es_body, rest) = descriptor(es);
    assert_eq!((tag, rest.len()), (0x03, 0));
    let (tag, decoder_config, sl) = descriptor(&es_body[3..]);
    assert_eq!(tag, 0x04);
    assert_eq!(&decoder_config[..2], &[0x40, 0x15], "MPEG-4 audio stream");
    assert_eq!(descriptor(sl).0, 0x06);
    let (tag, specific, _) = descriptor(&decoder_config[13..]);
    assert_eq!(tag, 0x05);
    specific.to_vec()
}

#[test]
fn h265_header_has_hvcc_with_complete_arrays() {
    let keyframe = annexb(&[
        &[0x46, 0x01, 0x10],
        &unhex(H265_VPS),
        &unhex(H265_SPS),
        &unhex(H265_PPS),
        &[0x26, 0x01, 0xaf],
    ]);
    let config = VideoConfig::from_access_unit(Codec::H265, &keyframe).unwrap();
    assert_eq!((config.width(), config.height()), (1920, 1080));
    let (_, header) = Fmp4Writer::new(config, None, &keyframe_at(&keyframe, BASE, BASE)).unwrap();
    let moov = child(&header, b"moov");
    assert_eq!(kinds(&boxes(moov)), ["mvhd", "trak", "mvex"]);
    let stsd = path(moov, &[b"trak", b"mdia", b"minf", b"stbl", b"stsd"]);
    let hvc1 = sample_entry(stsd);
    assert_eq!(&hvc1.kind, b"hvc1");
    let hvcc = child(&hvc1.body[78..], b"hvcC");
    assert_eq!(hvcc[0], 1);
    // The general profile/tier/level bytes of the SPS (emulation prevention
    // bytes removed): Main, level 4.0.
    assert_eq!(
        &hvcc[1..13],
        &[0x01, 0x60, 0, 0, 0, 0x90, 0, 0, 0, 0, 0, 120]
    );
    assert_eq!(hvcc[16], 0xfd, "4:2:0");
    assert_eq!(hvcc[21] & 3, 3, "4-byte lengths");
    assert_eq!((hvcc[21] >> 3) & 7, 1, "one temporal layer");
    assert_eq!(hvcc[22], 3, "VPS, SPS and PPS arrays");
    let mut at = 23;
    for (kind, nal) in [(32, H265_VPS), (33, H265_SPS), (34, H265_PPS)] {
        let nal = unhex(nal);
        assert_eq!(hvcc[at], 0x80 | kind, "complete array of type {kind}");
        assert_eq!(u16::from_be_bytes([hvcc[at + 1], hvcc[at + 2]]), 1);
        assert_eq!(
            u16::from_be_bytes([hvcc[at + 3], hvcc[at + 4]]) as usize,
            nal.len()
        );
        assert_eq!(&hvcc[at + 5..at + 5 + nal.len()], &nal[..]);
        at += 5 + nal.len();
    }
    assert_eq!(at, hvcc.len());
}

#[test]
fn configs_need_every_parameter_set_and_a_video_codec() {
    let slice: &[u8] = &[0x65, 0x88, 0x84];
    let no_pps = annexb(&[&unhex(H264_SPS), slice]);
    assert_eq!(
        VideoConfig::from_access_unit(Codec::H264, &no_pps),
        Err(Mp4Error::MissingParameterSets)
    );
    assert_eq!(
        VideoConfig::from_access_unit(Codec::H264, &annexb(&[slice])),
        Err(Mp4Error::MissingParameterSets)
    );
    let no_vps = annexb(&[&unhex(H265_SPS), &unhex(H265_PPS)]);
    assert_eq!(
        VideoConfig::from_access_unit(Codec::H265, &no_vps),
        Err(Mp4Error::MissingParameterSets)
    );
    let broken = annexb(&[&[0x67, 0x64], &unhex(H264_PPS)]);
    assert_eq!(
        VideoConfig::from_access_unit(Codec::H264, &broken),
        Err(Mp4Error::BadParameterSets)
    );
    assert_eq!(
        VideoConfig::from_access_unit(Codec::Aac, &h264_keyframe(slice)),
        Err(Mp4Error::UnsupportedCodec(Codec::Aac))
    );
    // Main profile: no High-profile extension in the avcC.
    let main = "674d4028eca03c0113f2e022000003000200000300281e30632c";
    let config =
        VideoConfig::from_access_unit(Codec::H264, &annexb(&[&unhex(main), &unhex(H264_PPS)]))
            .unwrap();
    assert_eq!(config.record.len(), 6 + 2 + main.len() / 2 + 1 + 2 + 6);
}

#[test]
fn audio_specific_configs_are_read() {
    let lc = AudioConfig::from_audio_specific_config(&AAC_48K_STEREO).unwrap();
    assert_eq!(
        (lc.sample_rate(), lc.channels(), lc.frame_samples()),
        (48_000, 2, 1024)
    );
    // AAC-LC 8 kHz mono, as G.711 sound is converted to.
    let mono = AudioConfig::from_audio_specific_config(&[0x15, 0x88]).unwrap();
    assert_eq!((mono.sample_rate(), mono.channels()), (8_000, 1));
    // 960-sample frames.
    let short = AudioConfig::from_audio_specific_config(&[0x11, 0x94]).unwrap();
    assert_eq!(short.frame_samples(), 960);
    // ER AAC LD (23), 48 kHz mono: 512-sample frames, 480 with the flag.
    let ld = AudioConfig::from_audio_specific_config(&[0xb9, 0x88]).unwrap();
    assert_eq!(
        (ld.sample_rate(), ld.channels(), ld.frame_samples()),
        (48_000, 1, 512)
    );
    let ld_short = AudioConfig::from_audio_specific_config(&[0xb9, 0x8c]).unwrap();
    assert_eq!(ld_short.frame_samples(), 480);
    // HE-AAC signalled explicitly: SBR (5), 24 kHz core, 48 kHz out, LC core.
    let he = AudioConfig::from_audio_specific_config(&[0x2b, 0x11, 0x88, 0x00]).unwrap();
    assert_eq!(
        (he.sample_rate(), he.channels(), he.frame_samples()),
        (24_000, 2, 1024)
    );
    // Explicit 24-bit rate.
    let odd = AudioConfig::from_audio_specific_config(&[0x17, 0x80, 0x03, 0xe8, 0x10]).unwrap();
    assert_eq!((odd.sample_rate(), odd.channels()), (2000, 2));
    // Empty, cut short, rate index 13, channel configuration 15, rate 0, and
    // a non-AAC object type (8, CELP).
    let bad_configs: [&[u8]; 6] = [
        &[],
        &[0x11],
        &[0x16, 0x90],
        &[0x11, 0xf8],
        &[0x17, 0x80, 0x00, 0x00, 0x08],
        &[0x41, 0x90],
    ];
    for bad in bad_configs {
        assert_eq!(
            AudioConfig::from_audio_specific_config(bad),
            Err(Mp4Error::BadAudioConfig),
            "{bad:02x?}"
        );
    }
}

#[test]
fn samples_are_length_prefixed_without_delimiters_or_known_parameter_sets() {
    let config = h264_config();
    let sei: &[u8] = &[0x06, 0x05, 0x01, 0xaa, 0x80];
    let slice: &[u8] = &[0x65, 0x88, 0x84, 0x00, 0x03, 0x01];
    let filler: &[u8] = &[0x0c, 0xff, 0xff];
    let unit = annexb(&[
        &[0x09, 0xf0],
        &unhex(H264_SPS),
        &unhex(H264_PPS),
        sei,
        slice,
        filler,
    ]);
    let data = config.sample_data(&unit).unwrap();
    let mut expected = Vec::new();
    for nal in [sei, slice] {
        expected.extend_from_slice(&(nal.len() as u32).to_be_bytes());
        expected.extend_from_slice(nal);
    }
    assert_eq!(data, expected);
    // Trailing zeros after a NAL unit are not part of it.
    let mut padded = annexb(&[slice]);
    padded.extend_from_slice(&[0, 0]);
    assert_eq!(config.sample_data(&padded).unwrap().len(), 4 + slice.len());
    // A new SPS ends the file; a unit without a picture is refused.
    let mut other_sps = unhex(H264_SPS);
    *other_sps.last_mut().unwrap() ^= 0x10;
    assert_eq!(
        config.sample_data(&annexb(&[&other_sps, &unhex(H264_PPS), slice])),
        Err(Mp4Error::ParameterSetsChanged)
    );
    assert_eq!(
        config.sample_data(&annexb(&[&[0x09, 0xf0], sei])),
        Err(Mp4Error::EmptySample)
    );
}

/// Decoding order I0 P3 B1 B2 P6 B4 B5 at 25 pictures a second, presented
/// two pictures late (as an encoder with two B-frames sends them).
fn b_frame_stream() -> Vec<(u64, u64, bool)> {
    let order = [0, 3, 1, 2, 6, 4, 5];
    order
        .iter()
        .enumerate()
        .map(|(decode, &shown)| {
            let dts = BASE + decode as u64 * 40 * MS;
            let pts = BASE + (shown + 2) * 40 * MS;
            (dts, pts, shown == 0)
        })
        .collect()
}

#[test]
fn b_frames_get_composition_offsets_and_an_edit_list_shows_the_keyframe_at_zero() {
    let stream = b_frame_stream();
    let units: Vec<Vec<u8>> = stream
        .iter()
        .enumerate()
        .map(|(at, &(_, _, keyframe))| {
            let tag = at as u8 + 1;
            video_unit(&[if keyframe { 0x65 } else { 0x41 }, tag], keyframe)
        })
        .collect();
    let (dts, pts, _) = stream[0];
    let (mut writer, header) =
        Fmp4Writer::new(h264_config(), None, &keyframe_at(&units[0], dts, pts)).unwrap();
    for (unit, &(dts, pts, keyframe)) in units.iter().zip(&stream).skip(1) {
        writer
            .push_video(&VideoSample {
                access_unit: unit,
                dts_ns: dts,
                pts_ns: pts,
                keyframe,
            })
            .unwrap();
    }
    // The keyframe is shown two pictures after it is decoded: the video's
    // one edit starts its media there and lasts to its end.
    let elst = path(&header, &[b"moov", b"trak", b"edts", b"elst"]);
    assert_eq!(elst.len(), 4 + 4 + 12);
    assert_eq!((elst[0], be32(elst, 4)), (0, 1), "version 0, one entry");
    assert_eq!(be32(elst, 8), 0, "segment_duration: to the end");
    assert_eq!(be32(elst, 12), 7200, "media_time");
    assert_eq!(be32(elst, 16), 0x0001_0000, "media rate 1");
    let media_time = 7200;
    let first = writer.fragment();
    assert_eq!(writer.fragment(), Vec::<u8>::new(), "nothing new");
    let last = writer.finish();
    let first_boxes = boxes(&first);
    assert_eq!(kinds(&first_boxes), ["moof", "mdat"]);
    let moof = first_boxes[0].body;
    assert_eq!(be32(child(moof, b"mfhd"), 4), 1, "sequence 1");
    let runs = trafs(moof);
    assert_eq!(runs.len(), 1);
    let (track, base, run) = &runs[0];
    assert_eq!((*track, *base, run.version), (1, 0, 1));
    // The newest picture (B5) waits for the next fragment. Offsets are PTS
    // less DTS, never negative (ffmpeg would show the video late for those).
    let offsets: Vec<i32> = run.samples.iter().map(|s| s.offset.unwrap()).collect();
    assert_eq!(offsets, [7200, 14_400, 3600, 3600, 14_400, 3600]);
    assert!(run.samples.iter().all(|s| s.duration == 3600));
    // After the edit, each picture is shown at its PTS less the keyframe's.
    let shown: Vec<i64> = (0..)
        .zip(&offsets)
        .map(|(at, &offset)| at * 3600 + i64::from(offset) - media_time)
        .collect();
    let expected: Vec<i64> = stream[..6]
        .iter()
        .map(|&(_, pts, _)| (pts - stream[0].1) as i64 / 1000 * 90 / 1000)
        .collect();
    assert_eq!(shown, expected);
    assert_eq!(shown, [0, 10_800, 3600, 7200, 21_600, 14_400]);
    let flags: Vec<u32> = run.samples.iter().map(|s| s.flags.unwrap()).collect();
    assert_eq!(flags[0], SYNC_SAMPLE);
    assert!(flags[1..].iter().all(|&f| f == NON_SYNC_SAMPLE));
    // Each sample's size and the data offset (from the moof's start) find
    // its bytes in the mdat.
    let mdat = first_boxes[1];
    assert_eq!(run.data_offset as usize, mdat.at + 8);
    let total: u32 = run.samples.iter().map(|s| s.size).sum();
    assert_eq!(total as usize, mdat.body.len());
    // The keyframe: its parameter sets and delimiter left out.
    assert_eq!(run.samples[0].size, 4 + 2);
    assert_eq!(&mdat.body[..6], &[0, 0, 0, 2, 0x65, 1]);
    // The rest: B5, with the last known duration, then the index.
    let last_boxes = boxes(&last);
    assert_eq!(kinds(&last_boxes), ["moof", "mdat", "mfra"]);
    let runs = trafs(last_boxes[0].body);
    let (_, base, run) = &runs[0];
    assert_eq!(*base, 6 * 3600);
    assert_eq!(
        run.samples,
        [TrunSample {
            duration: 3600,
            size: 6,
            flags: Some(NON_SYNC_SAMPLE),
            offset: Some(3600),
        }]
    );
    assert_eq!(&last_boxes[1].body[4..], &[0x41, 7]);
    assert_eq!(be32(child(last_boxes[0].body, b"mfhd"), 4), 2);
}

#[test]
fn pictures_are_refused_without_changing_anything() {
    fn sample(unit: &[u8], dts: u64, keyframe: bool) -> VideoSample<'_> {
        VideoSample {
            access_unit: unit,
            dts_ns: dts,
            pts_ns: dts,
            keyframe,
        }
    }
    let delta = video_unit(&[0x41, 1], false);
    let key = video_unit(&[0x65, 1], true);
    assert_eq!(
        Fmp4Writer::new(h264_config(), None, &sample(&delta, BASE, false)).unwrap_err(),
        Mp4Error::NotKeyframe
    );
    // A keyframe shown 14 hours after it is decoded: no edit list holds that.
    let late = keyframe_at(&key, BASE, BASE + 14 * 3600 * 1000 * MS);
    assert_eq!(
        Fmp4Writer::new(h264_config(), None, &late).unwrap_err(),
        Mp4Error::TimeOutOfRange
    );
    let (mut writer, _) = Fmp4Writer::new(h264_config(), None, &sample(&key, BASE, true)).unwrap();
    for dts in [BASE, BASE - MS] {
        assert_eq!(
            writer.push_video(&sample(&delta, dts, false)),
            Err(Mp4Error::TimeWentBack)
        );
    }
    // Less than half a tick later rounds to the same tick.
    assert_eq!(
        writer.push_video(&sample(&delta, BASE + 5_000, false)),
        Err(Mp4Error::TimeWentBack)
    );
    assert_eq!(
        writer.push_video(&sample(&annexb(&[&[0x09, 0x30]]), BASE + 40 * MS, false)),
        Err(Mp4Error::EmptySample)
    );
    assert_eq!(
        writer.push_video(&sample(&delta, BASE + 14 * 3600 * 1000 * MS, false)),
        Err(Mp4Error::TimeOutOfRange)
    );
    assert_eq!(
        writer.push_audio(&[1, 2], BASE),
        Err(Mp4Error::NoAudioTrack)
    );
    writer
        .push_video(&sample(&delta, BASE + 40 * MS, false))
        .unwrap();
    let runs = trafs(boxes(&writer.fragment())[0].body);
    assert_eq!(runs[0].2.samples.len(), 1);
    assert_eq!(runs[0].2.samples[0].duration, 3600);
}

#[test]
fn a_fragment_has_a_size_limit() {
    let mut big = h264_keyframe(&[0x65]);
    big.resize(big.len() + MAX_FRAGMENT_BYTES / 2, 0x11);
    let (mut writer, _) =
        Fmp4Writer::new(h264_config(), None, &keyframe_at(&big, BASE, BASE)).unwrap();
    let push = |writer: &mut Fmp4Writer, at: u64| {
        let time = BASE + at * 40 * MS;
        writer.push_video(&keyframe_at(&big, time, time))
    };
    assert_eq!(push(&mut writer, 1), Err(Mp4Error::FragmentFull));
    assert_eq!(writer.fragment(), Vec::<u8>::new(), "the one picture waits");
    assert_eq!(push(&mut writer, 1), Err(Mp4Error::FragmentFull));
    // The size counts what is still waiting: finishing writes it out.
    let end = writer.finish();
    assert!(end.len() > MAX_FRAGMENT_BYTES / 2);
}

#[test]
fn sound_frames_are_back_to_back_from_the_first_picture() {
    let audio = AudioConfig::from_audio_specific_config(&AAC_48K_STEREO).unwrap();
    let frame_ns = 1024 * 1_000_000_000 / 48_000;
    let key = h264_keyframe(&[0x65, 1]);
    let (mut writer, _) = Fmp4Writer::new(
        h264_config(),
        Some(audio),
        &keyframe_at(&key, BASE, BASE + 80 * MS),
    )
    .unwrap();
    // Sound is timed against the keyframe's presentation time (where the
    // video's edit list puts it), not its decoding time.
    for early in [BASE, BASE + 79 * MS] {
        assert_eq!(writer.push_audio(&[1], early), Err(Mp4Error::BeforeStart));
    }
    assert_eq!(
        writer.push_audio(&[], BASE + 90 * MS),
        Err(Mp4Error::EmptySample)
    );
    let start = BASE + 85 * MS; // 5 ms = 240 samples in
    let jitter = [0, 3, -4, 2, 0, -1];
    for (at, ms) in jitter.iter().enumerate() {
        let time = (start + at as u64 * frame_ns).saturating_add_signed(ms * MS as i64);
        writer.push_audio(&[at as u8; 10], time).unwrap();
    }
    // Three frames lost, then one on time.
    writer.push_audio(&[9; 12], start + 9 * frame_ns).unwrap();
    let fragment = writer.fragment();
    let parts = boxes(&fragment);
    let runs = trafs(parts[0].body);
    // Only sound: the keyframe waits for the next picture.
    assert_eq!(runs.len(), 1);
    let (track, base, run) = &runs[0];
    assert_eq!((*track, *base, run.version), (2, 240, 0));
    let durations: Vec<u32> = run.samples.iter().map(|s| s.duration).collect();
    assert_eq!(durations, [1024, 1024, 1024, 1024, 1024, 4 * 1024, 1024]);
    assert!(run
        .samples
        .iter()
        .all(|s| s.flags.is_none() && s.offset.is_none()));
    let sizes: Vec<u32> = run.samples.iter().map(|s| s.size).collect();
    assert_eq!(sizes, [10, 10, 10, 10, 10, 10, 12]);
    let traf = child(parts[0].body, b"traf");
    let tfhd = child(traf, b"tfhd");
    assert_eq!(
        be32(tfhd, 8),
        SYNC_SAMPLE,
        "every sound frame is a sync sample"
    );
    assert_eq!(run.data_offset as usize, parts[1].at + 8);
    // The next fragment carries on where this one stopped.
    writer.push_audio(&[7; 5], start + 10 * frame_ns).unwrap();
    let delta = video_unit(&[0x41, 1], false);
    writer
        .push_video(&VideoSample {
            access_unit: &delta,
            dts_ns: BASE + 40 * MS,
            pts_ns: BASE + 120 * MS,
            keyframe: false,
        })
        .unwrap();
    let runs = trafs(boxes(&writer.fragment())[0].body);
    assert_eq!(runs.len(), 2);
    assert_eq!((runs[0].0, runs[0].1), (1, 0));
    assert_eq!((runs[1].0, runs[1].1), (2, 240 + 10 * 1024));
    // Video then sound in the mdat: the sound's offset is after the video.
    assert_eq!(
        runs[1].2.data_offset - runs[0].2.data_offset,
        runs[0].2.samples[0].size as i32
    );
}

#[test]
fn a_whole_file_parses_and_its_index_finds_every_keyframe() {
    let audio = AudioConfig::from_audio_specific_config(&AAC_48K_STEREO).unwrap();
    let unit_of = |picture: u64, keyframe: bool| {
        video_unit(
            &[if keyframe { 0x65 } else { 0x41 }, picture as u8 + 1],
            keyframe,
        )
    };
    let first = unit_of(0, true);
    let (mut writer, header) =
        Fmp4Writer::new(h264_config(), Some(audio), &keyframe_at(&first, BASE, BASE)).unwrap();
    let mut file = header;
    let frame_ns = 1024 * 1_000_000_000 / 48_000;
    let mut sound_at = 0;
    // 3 s at 25 pictures a second, a keyframe every second; a fragment
    // after each keyframe and halfway through each second.
    for picture in 1..75u64 {
        let keyframe = picture.is_multiple_of(25);
        let time = BASE + picture * 40 * MS;
        let unit = unit_of(picture, keyframe);
        writer
            .push_video(&VideoSample {
                access_unit: &unit,
                dts_ns: time,
                pts_ns: time,
                keyframe,
            })
            .unwrap();
        while BASE + sound_at * frame_ns < time {
            writer
                .push_audio(&[0x21; 20], BASE + sound_at * frame_ns)
                .unwrap();
            sound_at += 1;
        }
        if keyframe || picture % 25 == 12 {
            file.extend(writer.fragment());
        }
        if picture == 40 {
            let padding = writer.pad_to_multiple(4096);
            assert!(padding.len() >= MIN_BOX_BYTES);
            file.extend(padding);
            assert!(file.len().is_multiple_of(4096));
            assert_eq!(writer.position(), file.len() as u64);
            assert_eq!(writer.pad_to_multiple(4096), Vec::<u8>::new());
        }
    }
    assert_eq!(writer.position(), file.len() as u64);
    file.extend(writer.finish());
    let top = boxes(&file);
    let names = kinds(&top);
    assert_eq!(names.first().map(String::as_str), Some("ftyp"));
    assert_eq!(names.last().map(String::as_str), Some("mfra"));
    assert_eq!(names.iter().filter(|n| *n == "free").count(), 1);
    // Sequence numbers count up; every picture and sound frame is in a run.
    let moofs: Vec<&Bx> = top.iter().filter(|b| &b.kind == b"moof").collect();
    let (mut pictures, mut frames) = (0, 0);
    for (at, moof) in moofs.iter().enumerate() {
        assert_eq!(be32(child(moof.body, b"mfhd"), 4), at as u32 + 1);
        for (track, _, run) in trafs(moof.body) {
            if track == 1 {
                pictures += run.samples.len();
            } else {
                frames += run.samples.len();
            }
        }
    }
    assert_eq!((pictures, frames), (75, sound_at as usize));
    // mfra: tfra per track, then mfro with the mfra's size (also the file's
    // last 4 bytes, where a reader looks for it).
    let mfra = top.last().unwrap();
    let mfra_size = mfra.body.len() as u32 + 8;
    assert_eq!(be32(&file, file.len() - 4), mfra_size);
    let parts = boxes(mfra.body);
    assert_eq!(kinds(&parts), ["tfra", "tfra", "mfro"]);
    let mut keyframe_times = Vec::new();
    for (tfra, track) in parts[..2].iter().zip([1, 2]) {
        let body = tfra.body;
        assert_eq!((body[0], be32(body, 4), be32(body, 8)), (1, track, 0x3f));
        let count = be32(body, 12) as usize;
        assert_eq!(body.len(), 16 + count * 28);
        for entry in body[16..].chunks(28) {
            let (time, moof_offset) = (be64(entry, 0), be64(entry, 8) as usize);
            let (traf, trun, sample) = (be32(entry, 16), be32(entry, 20), be32(entry, 24));
            let moof = moofs
                .iter()
                .find(|m| m.at == moof_offset)
                .unwrap_or_else(|| panic!("no moof at {moof_offset}"));
            assert_eq!(trun, 1);
            let (found, base, run) = trafs(moof.body).remove(traf as usize - 1);
            assert_eq!(found, track);
            let sample_index = sample as usize - 1;
            let before: u64 = run.samples[..sample_index]
                .iter()
                .map(|s| u64::from(s.duration))
                .sum();
            assert_eq!(time, base + before, "presentation time of the entry");
            if track == 1 {
                assert_eq!(run.samples[sample_index].flags, Some(SYNC_SAMPLE));
                keyframe_times.push(time);
            }
        }
        let with_track = moofs
            .iter()
            .filter(|m| trafs(m.body).iter().any(|(t, _, _)| *t == track))
            .count();
        if track == 2 {
            assert_eq!(count, with_track, "an entry per fragment with sound");
        }
    }
    assert_eq!(keyframe_times, [0, 90_000, 180_000]);
    assert_eq!(be32(parts[2].body, 4), mfra_size);
}

#[test]
fn free_boxes_pad_to_a_multiple() {
    assert_eq!(free_box(7), None);
    let free = free_box(8).unwrap();
    assert_eq!(free, [0, 0, 0, 8, b'f', b'r', b'e', b'e']);
    assert_eq!(kinds(&boxes(&free_box(100).unwrap())), ["free"]);
    let (mut writer, header) = h264_writer(None);
    let mut file = header;
    // Too little room for a box: padding runs on to the following multiple.
    let tight = writer.position() + 3;
    let padding = writer.pad_to_multiple(tight);
    assert_eq!(padding.len() as u64, 3 + tight);
    file.extend(padding);
    assert!((file.len() as u64).is_multiple_of(tight));
    assert_eq!(writer.pad_to_multiple(0), Vec::<u8>::new());
    assert_eq!(kinds(&boxes(&file)), ["ftyp", "moov", "free"]);
}
