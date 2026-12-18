//! Fragmented MP4 (ISO BMFF) for backed-up minutes.
//!
//! A minute is written as a fragmented MP4 so it can be sealed in chunks while
//! it is still being recorded: a file cut short still holds every fragment
//! before the cut. Layout:
//!
//! ```text
//! ftyp moov (mvhd, trak video [, trak sound], mvex)  ← Fmp4Writer::new (with the first picture)
//! moof mdat                                         ← each fragment()
//! free                                              ← pad_to_multiple(), when asked
//! moof mdat mfra (tfra per track, mfro)             ← finish()
//! ```
//!
//! Video is H.264 (`avc1`/`avcC`) or H.265 (`hvc1`/`hvcC`) from Annex-B
//! access units that carry their parameter sets before every keyframe; sound
//! is AAC (`mp4a`/`esds`) from raw frames and their AudioSpecificConfig.
//!
//! Times: every time given to the writer is in nanoseconds on one timeline
//! shared by video and sound. The first picture must be a keyframe; players
//! present it at 0. Video decoding times count from its DTS (90 kHz), and each
//! picture's composition offset is its PTS less its DTS, never negative in a
//! valid stream, so the keyframe's composition time is its own PTS less DTS.
//! The video track's edit list starts there (`elst` media time; no edit list
//! when that is 0), which presents the keyframe at 0. Sound times count from
//! that keyframe's PTS, in samples, kept back to back unless a frame arrives
//! more than half a frame late (a gap).
//!
//! Not negative offsets with the keyframe at 0 and no edit list: valid too,
//! but ffmpeg presents such a track later by its most negative offset (one or
//! two pictures with B-frames) and the sound track not, so the sound plays
//! ahead of the pictures.
//!
//! Pure: no I/O. The caller decides when a fragment ends and seals the bytes.
use nw_backup_protocol::{messages::Codec, sps};

/// The video track's timescale (ticks a second).
pub const VIDEO_TIMESCALE: u32 = 90_000;
/// The most sample data one fragment holds; past it a push is refused with
/// [`Mp4Error::FragmentFull`] until [`Fmp4Writer::fragment`] writes it.
pub const MAX_FRAGMENT_BYTES: usize = 64 * 1024 * 1024;
/// The smallest box (a header alone), so the smallest padding.
pub const MIN_BOX_BYTES: usize = 8;

const VIDEO_TRACK: u32 = 1;
const AUDIO_TRACK: u32 = 2;
/// The last picture's duration when there was only one (25 a second).
const DEFAULT_FRAME_TICKS: u32 = VIDEO_TIMESCALE / 25;
const NS_PER_SECOND: i128 = 1_000_000_000;
/// `sample_depends_on` = 2: decodable alone.
const SYNC_SAMPLE: u32 = 0x0200_0000;
/// `sample_depends_on` = 1 and `sample_is_non_sync_sample`.
const NON_SYNC_SAMPLE: u32 = 0x0101_0000;
const TFHD_DEFAULT_SAMPLE_FLAGS: u32 = 0x0000_0020;
const TFHD_DEFAULT_BASE_IS_MOOF: u32 = 0x0002_0000;
const TRUN_DATA_OFFSET: u32 = 0x0000_0001;
const TRUN_DURATION: u32 = 0x0000_0100;
const TRUN_SIZE: u32 = 0x0000_0200;
const TRUN_FLAGS: u32 = 0x0000_0400;
const TRUN_COMPOSITION_OFFSET: u32 = 0x0000_0800;
const MATRIX: [u32; 9] = [0x0001_0000, 0, 0, 0, 0x0001_0000, 0, 0, 0, 0x4000_0000];
/// ISO 639-2 "und", packed.
const LANGUAGE_UNDETERMINED: u16 = 0x55c4;

const H264_SPS: u8 = 7;
const H264_PPS: u8 = 8;
const H265_VPS: u8 = 32;
const H265_SPS: u8 = 33;
const H265_PPS: u8 = 34;

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum Mp4Error {
    #[error("{0:?} cannot be written to an MP4 video track here")]
    UnsupportedCodec(Codec),
    #[error("the access unit does not carry the stream's parameter sets")]
    MissingParameterSets,
    #[error("the stream's parameter sets cannot be read")]
    BadParameterSets,
    #[error("the AAC AudioSpecificConfig cannot be read")]
    BadAudioConfig,
    #[error("a file starts with a keyframe")]
    NotKeyframe,
    #[error("the stream's parameter sets changed: start a new file")]
    ParameterSetsChanged,
    #[error("the unit holds no picture or sound")]
    EmptySample,
    #[error("the decoding time did not move forward")]
    TimeWentBack,
    #[error("a time is too far from the rest of the file")]
    TimeOutOfRange,
    #[error("sound from before the file's first picture")]
    BeforeStart,
    #[error("this file has no sound track")]
    NoAudioTrack,
    #[error("the fragment is full: write it first")]
    FragmentFull,
}

/// A video track's sample entry, from a keyframe's in-band parameter sets.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VideoConfig {
    codec: Codec,
    width: u32,
    height: u32,
    /// The `avcC` or `hvcC` box's contents.
    record: Vec<u8>,
    /// Every parameter set in `record`, as NAL units.
    parameter_sets: Vec<Vec<u8>>,
}

impl VideoConfig {
    /// Read the SPS and PPS (and the VPS for H.265) from an Annex-B access
    /// unit, normally a keyframe's.
    pub fn from_access_unit(codec: Codec, access_unit: &[u8]) -> Result<Self, Mp4Error> {
        match codec {
            Codec::H264 => Self::h264(access_unit),
            Codec::H265 => Self::h265(access_unit),
            other => Err(Mp4Error::UnsupportedCodec(other)),
        }
    }

    pub fn codec(&self) -> Codec {
        self.codec
    }

    pub fn width(&self) -> u32 {
        self.width
    }

    pub fn height(&self) -> u32 {
        self.height
    }

    fn h264(access_unit: &[u8]) -> Result<Self, Mp4Error> {
        let (mut spss, mut ppss) = (Vec::new(), Vec::new());
        for nal in sps::nal_units(access_unit) {
            match nal_type(Codec::H264, nal) {
                Some(H264_SPS) => push_distinct(&mut spss, nal),
                Some(H264_PPS) => push_distinct(&mut ppss, nal),
                _ => {}
            }
        }
        let first = *spss.first().ok_or(Mp4Error::MissingParameterSets)?;
        if ppss.is_empty() {
            return Err(Mp4Error::MissingParameterSets);
        }
        let info = sps::avc_sps(first).ok_or(Mp4Error::BadParameterSets)?;
        let (Some(&profile), Some(&compatibility), Some(&level)) =
            (first.get(1), first.get(2), first.get(3))
        else {
            return Err(Mp4Error::BadParameterSets);
        };
        // ISO/IEC 14496-15 5.3.3.1: version, profile, compatibility, level,
        // 4-byte NAL lengths, then the parameter sets.
        let mut record = vec![1, profile, compatibility, level, 0xfc | 3];
        let sps_count = u8::try_from(spss.len())
            .ok()
            .filter(|&count| count <= 0x1f)
            .ok_or(Mp4Error::BadParameterSets)?;
        record.push(0xe0 | sps_count);
        put_parameter_sets(&mut record, &spss)?;
        record.push(u8::try_from(ppss.len()).map_err(|_| Mp4Error::BadParameterSets)?);
        put_parameter_sets(&mut record, &ppss)?;
        if !matches!(profile, 66 | 77 | 88) {
            record.push(0xfc | (info.chroma_format & 3) as u8);
            record.push(0xf8 | (info.bit_depth_luma_minus8 & 7) as u8);
            record.push(0xf8 | (info.bit_depth_chroma_minus8 & 7) as u8);
            record.push(0); // numOfSequenceParameterSetExt
        }
        Ok(Self {
            codec: Codec::H264,
            width: info.width,
            height: info.height,
            record,
            parameter_sets: spss.into_iter().chain(ppss).map(<[u8]>::to_vec).collect(),
        })
    }

    fn h265(access_unit: &[u8]) -> Result<Self, Mp4Error> {
        let (mut vpss, mut spss, mut ppss) = (Vec::new(), Vec::new(), Vec::new());
        for nal in sps::nal_units(access_unit) {
            match nal_type(Codec::H265, nal) {
                Some(H265_VPS) => push_distinct(&mut vpss, nal),
                Some(H265_SPS) => push_distinct(&mut spss, nal),
                Some(H265_PPS) => push_distinct(&mut ppss, nal),
                _ => {}
            }
        }
        let first = *spss.first().ok_or(Mp4Error::MissingParameterSets)?;
        if vpss.is_empty() || ppss.is_empty() {
            return Err(Mp4Error::MissingParameterSets);
        }
        let info = sps::hevc_sps(first).ok_or(Mp4Error::BadParameterSets)?;
        // ISO/IEC 14496-15 8.3.3.1.
        let mut record: Vec<u8> = vec![1];
        record.extend_from_slice(&info.general_ptl);
        record.put_u16(0xf000); // min_spatial_segmentation_idc 0
        record.push(0xfc); // parallelismType 0 (unknown)
        record.push(0xfc | (info.chroma_format & 3) as u8);
        record.push(0xf8 | (info.bit_depth_luma_minus8 & 7) as u8);
        record.push(0xf8 | (info.bit_depth_chroma_minus8 & 7) as u8);
        record.put_u16(0); // avgFrameRate unknown
        let temporal_layers = ((info.max_sub_layers_minus1 + 1) & 7) as u8;
        // constantFrameRate 0, numTemporalLayers, temporalIdNested, 4-byte lengths.
        record.push((temporal_layers << 3) | (u8::from(info.temporal_id_nesting) << 2) | 3);
        record.push(3); // numOfArrays
        for (kind, list) in [(H265_VPS, &vpss), (H265_SPS, &spss), (H265_PPS, &ppss)] {
            // array_completeness 1: these parameter sets are not in the samples.
            record.push(0x80 | kind);
            record.put_u16(u16::try_from(list.len()).map_err(|_| Mp4Error::BadParameterSets)?);
            put_parameter_sets(&mut record, list)?;
        }
        Ok(Self {
            codec: Codec::H265,
            width: info.width,
            height: info.height,
            record,
            parameter_sets: vpss
                .into_iter()
                .chain(spss)
                .chain(ppss)
                .map(<[u8]>::to_vec)
                .collect(),
        })
    }

    /// An Annex-B access unit as an MP4 sample: each NAL unit after a 4-byte
    /// length. Access unit delimiters and filler data are left out, and so are
    /// parameter sets the sample entry already holds; a different one ends the
    /// file ([`Mp4Error::ParameterSetsChanged`]).
    fn sample_data(&self, access_unit: &[u8]) -> Result<Vec<u8>, Mp4Error> {
        let mut out = Vec::with_capacity(access_unit.len() + 16);
        let mut picture = false;
        for nal in sps::nal_units(access_unit) {
            match nal_role(self.codec, nal) {
                NalRole::Dropped => continue,
                NalRole::ParameterSet => {
                    if self.parameter_sets.iter().any(|known| known == nal) {
                        continue;
                    }
                    return Err(Mp4Error::ParameterSetsChanged);
                }
                NalRole::Picture => picture = true,
                NalRole::Other => {}
            }
            out.put_u32(u32::try_from(nal.len()).map_err(|_| Mp4Error::FragmentFull)?);
            out.extend_from_slice(nal);
        }
        if picture {
            Ok(out)
        } else {
            Err(Mp4Error::EmptySample)
        }
    }
}

/// A sound track's sample entry, from AAC's AudioSpecificConfig.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AudioConfig {
    specific_config: Vec<u8>,
    sample_rate: u32,
    channels: u16,
    frame_samples: u32,
}

impl AudioConfig {
    /// Read an AudioSpecificConfig (ISO/IEC 14496-3 1.6.2.1), as a track's
    /// `codec_data` carries it.
    pub fn from_audio_specific_config(config: &[u8]) -> Result<Self, Mp4Error> {
        let mut bits = BitReader::new(config);
        let mut object_type = audio_object_type(&mut bits)?;
        let sample_rate = sampling_frequency(&mut bits)?;
        let channel_config = bits.read(4)?;
        if matches!(object_type, 5 | 29) {
            // SBR or PS signalled explicitly: the output rate, then the core.
            sampling_frequency(&mut bits)?;
            object_type = audio_object_type(&mut bits)?;
        }
        // GASpecificConfig's frameLengthFlag: 1024 or 960 samples, and 512
        // or 480 for ER AAC LD (23).
        let (long, short) = match object_type {
            23 => (512, 480),
            1..=4 | 6 | 7 | 17 | 19..=22 => (1024, 960),
            _ => return Err(Mp4Error::BadAudioConfig),
        };
        let frame_samples = if bits.read(1)? == 1 { short } else { long };
        let channels = match channel_config {
            // 0: described in a program config element; stereo is the usual.
            0 => 2,
            1..=6 => channel_config as u16,
            7 | 12 | 14 => 8,
            11 => 7,
            13 => 24,
            _ => return Err(Mp4Error::BadAudioConfig),
        };
        Ok(Self {
            specific_config: config.to_vec(),
            sample_rate,
            channels,
            frame_samples,
        })
    }

    pub fn sample_rate(&self) -> u32 {
        self.sample_rate
    }

    pub fn channels(&self) -> u16 {
        self.channels
    }

    /// Samples per AAC frame: 1024 or 960 (512 or 480 for AAC LD).
    pub fn frame_samples(&self) -> u32 {
        self.frame_samples
    }
}

/// One video access unit for [`Fmp4Writer::push_video`].
#[derive(Debug, Clone, Copy)]
pub struct VideoSample<'a> {
    /// Annex-B, as the camera sent it.
    pub access_unit: &'a [u8],
    pub dts_ns: u64,
    pub pts_ns: u64,
    pub keyframe: bool,
}

/// The file's first picture (a keyframe).
#[derive(Debug, Clone, Copy)]
struct Origin {
    dts_ns: u64,
    pts_ns: u64,
    /// Its composition time (PTS less DTS, in ticks, at least 0): where the
    /// video's edit list starts.
    delay: u32,
}

#[derive(Debug)]
struct Sample {
    data: Vec<u8>,
    /// Decoding time in the track's timescale, from the file's start.
    decode: u64,
    duration: u32,
    /// Presentation less decoding time (video only).
    offset: i32,
    keyframe: bool,
}

impl Sample {
    fn presentation(&self) -> u64 {
        let decode = i64::try_from(self.decode).unwrap_or(i64::MAX);
        u64::try_from(decode.saturating_add(i64::from(self.offset))).unwrap_or(0)
    }
}

/// One `tfra` entry: where a fragment with a sync sample of a track starts.
#[derive(Debug, Clone, Copy)]
struct IndexEntry {
    time: u64,
    moof_offset: u64,
    traf: u32,
    sample: u32,
}

#[derive(Debug)]
struct AudioTrack {
    config: AudioConfig,
    pending: Vec<Sample>,
    /// Where the next frame starts when it arrives on time.
    next: Option<u64>,
    index: Vec<IndexEntry>,
}

/// Writes one fragmented MP4 file, a piece at a time.
///
/// [`new`](Self::new) takes the first picture and gives the header;
/// [`fragment`](Self::fragment) writes
/// what was pushed since the last call as one `moof`+`mdat` (call it after
/// pushing a keyframe, or about once a second); [`finish`](Self::finish)
/// writes the rest and the seek index. The newest picture waits for the next
/// one (its duration is the gap between them), so it is always in the next
/// fragment.
#[derive(Debug)]
pub struct Fmp4Writer {
    video: VideoConfig,
    origin: Origin,
    /// Pictures whose duration is known.
    pending: Vec<Sample>,
    /// The newest picture.
    held: Option<Sample>,
    last_duration: u32,
    video_index: Vec<IndexEntry>,
    audio: Option<AudioTrack>,
    pending_bytes: usize,
    sequence: u32,
    position: u64,
}

impl Fmp4Writer {
    /// A writer with the file's first picture, which must be a keyframe, and
    /// the file's header (`ftyp` and `moov`; the video's edit list depends on
    /// that keyframe's times). Refused like [`push_video`](Self::push_video),
    /// or with [`Mp4Error::NotKeyframe`].
    pub fn new(
        video: VideoConfig,
        audio: Option<AudioConfig>,
        first: &VideoSample<'_>,
    ) -> Result<(Self, Vec<u8>), Mp4Error> {
        if !first.keyframe {
            return Err(Mp4Error::NotKeyframe);
        }
        // A keyframe shown before it is decoded is no valid stream: no edit
        // then, and its offset is negative.
        let delay = ticks(since(first.pts_ns, first.dts_ns), VIDEO_TIMESCALE).max(0);
        let delay = i32::try_from(delay)
            .ok()
            .and_then(|delay| u32::try_from(delay).ok())
            .ok_or(Mp4Error::TimeOutOfRange)?;
        let header = init_segment(&video, audio.as_ref(), delay);
        let mut writer = Self {
            video,
            origin: Origin {
                dts_ns: first.dts_ns,
                pts_ns: first.pts_ns,
                delay,
            },
            pending: Vec::new(),
            held: None,
            last_duration: DEFAULT_FRAME_TICKS,
            video_index: Vec::new(),
            audio: audio.map(|config| AudioTrack {
                config,
                pending: Vec::new(),
                next: None,
                index: Vec::new(),
            }),
            pending_bytes: 0,
            sequence: 0,
            position: header.len() as u64,
        };
        writer.push_video(first)?;
        Ok((writer, header))
    }

    /// Bytes handed out so far.
    pub fn position(&self) -> u64 {
        self.position
    }

    pub fn video_config(&self) -> &VideoConfig {
        &self.video
    }

    /// Add a picture; decoding times must increase. Nothing changes when it
    /// is refused.
    pub fn push_video(&mut self, sample: &VideoSample<'_>) -> Result<(), Mp4Error> {
        let origin = self.origin;
        let decode = ticks(since(sample.dts_ns, origin.dts_ns), VIDEO_TIMESCALE);
        // On the media timeline, where the edit list puts the first keyframe
        // (its PTS) at the start of the presentation.
        let presentation =
            ticks(since(sample.pts_ns, origin.pts_ns), VIDEO_TIMESCALE) + i128::from(origin.delay);
        let decode = u64::try_from(decode).map_err(|_| Mp4Error::TimeWentBack)?;
        let held_duration = match &self.held {
            Some(held) if decode <= held.decode => return Err(Mp4Error::TimeWentBack),
            Some(held) => {
                Some(u32::try_from(decode - held.decode).map_err(|_| Mp4Error::TimeOutOfRange)?)
            }
            None => None,
        };
        let offset = i32::try_from(presentation - i128::from(decode))
            .map_err(|_| Mp4Error::TimeOutOfRange)?;
        let data = self.video.sample_data(sample.access_unit)?;
        if self.pending_bytes + data.len() > MAX_FRAGMENT_BYTES {
            return Err(Mp4Error::FragmentFull);
        }
        if let (Some(mut held), Some(duration)) = (self.held.take(), held_duration) {
            held.duration = duration;
            self.last_duration = duration;
            self.pending.push(held);
        }
        self.pending_bytes += data.len();
        self.held = Some(Sample {
            data,
            decode,
            duration: 0,
            offset,
            keyframe: sample.keyframe,
        });
        Ok(())
    }

    /// Add one raw AAC frame (no ADTS header) that starts at `time_ns`.
    pub fn push_audio(&mut self, frame: &[u8], time_ns: u64) -> Result<(), Mp4Error> {
        let audio = self.audio.as_mut().ok_or(Mp4Error::NoAudioTrack)?;
        let origin = self.origin;
        if frame.is_empty() {
            return Err(Mp4Error::EmptySample);
        }
        let rate = audio.config.sample_rate;
        let time = u64::try_from(ticks(since(time_ns, origin.pts_ns), rate))
            .map_err(|_| Mp4Error::BeforeStart)?;
        let frame_samples = u64::from(audio.config.frame_samples);
        // On time (within half a frame), early or overlapping: straight after
        // the last one. Later: a gap the previous frame's duration covers.
        let decode = match audio.next {
            Some(next) if time <= next + frame_samples / 2 => next,
            _ => time,
        };
        // The previous frame's duration must fit its trun field.
        let too_far = |previous: &Sample| decode - previous.decode > u64::from(u32::MAX);
        if audio.pending.last().is_some_and(too_far) {
            return Err(Mp4Error::TimeOutOfRange);
        }
        if self.pending_bytes + frame.len() > MAX_FRAGMENT_BYTES {
            return Err(Mp4Error::FragmentFull);
        }
        self.pending_bytes += frame.len();
        audio.pending.push(Sample {
            data: frame.to_vec(),
            decode,
            duration: audio.config.frame_samples,
            offset: 0,
            keyframe: true,
        });
        audio.next = Some(decode + frame_samples);
        Ok(())
    }

    /// One `moof`+`mdat` with everything pushed since the last fragment but
    /// the newest picture; empty when there is nothing to write.
    pub fn fragment(&mut self) -> Vec<u8> {
        let video = std::mem::take(&mut self.pending);
        let audio = match self.audio.as_mut() {
            Some(audio) => {
                let mut samples = std::mem::take(&mut audio.pending);
                set_durations(&mut samples, audio.config.frame_samples);
                samples
            }
            None => Vec::new(),
        };
        self.write_fragment(&video, &audio)
    }

    /// A `free` box that brings [`position`](Self::position) to a multiple of
    /// `multiple` (a sealing chunk's size); empty when it is one already. At
    /// least [`MIN_BOX_BYTES`], so it may run on into the next multiple.
    pub fn pad_to_multiple(&mut self, multiple: u64) -> Vec<u8> {
        let rest = self.position.checked_rem(multiple).unwrap_or(0);
        if rest == 0 {
            return Vec::new();
        }
        let mut gap = multiple - rest;
        while gap < MIN_BOX_BYTES as u64 {
            gap += multiple;
        }
        let Some(padding) = usize::try_from(gap).ok().and_then(free_box) else {
            return Vec::new();
        };
        self.position += gap;
        padding
    }

    /// The last fragment (with the newest picture) and the seek index
    /// (`mfra`): the end of the file.
    pub fn finish(mut self) -> Vec<u8> {
        if let Some(mut held) = self.held.take() {
            held.duration = self.last_duration;
            self.pending.push(held);
        }
        let mut out = self.fragment();
        let mut index = Vec::new();
        tfra(&mut index, VIDEO_TRACK, &self.video_index);
        if let Some(audio) = &self.audio {
            tfra(&mut index, AUDIO_TRACK, &audio.index);
        }
        let mfra_bytes = u32::try_from(8 + index.len() + 16).unwrap_or(u32::MAX);
        out.put_u32(mfra_bytes);
        out.extend_from_slice(b"mfra");
        out.extend_from_slice(&index);
        put_full_box(&mut out, b"mfro", 0, 0, |out| out.put_u32(mfra_bytes));
        out
    }

    fn write_fragment(&mut self, video: &[Sample], audio: &[Sample]) -> Vec<u8> {
        let tracks: Vec<Run<'_>> = [(VIDEO_TRACK, video, true), (AUDIO_TRACK, audio, false)]
            .into_iter()
            .filter(|(_, samples, _)| !samples.is_empty())
            .map(|(track, samples, is_video)| Run {
                track,
                samples,
                is_video,
            })
            .collect();
        if tracks.is_empty() {
            return Vec::new();
        }
        self.sequence += 1;
        // The moof's size does not depend on the offsets it holds.
        let moof_bytes = moof(self.sequence, &tracks, &vec![0; tracks.len()]).len();
        let mut offsets = Vec::with_capacity(tracks.len());
        let mut at = moof_bytes + 8;
        for run in &tracks {
            offsets.push(i32::try_from(at).unwrap_or(i32::MAX));
            at += run.samples.iter().map(|s| s.data.len()).sum::<usize>();
        }
        let mut out = moof(self.sequence, &tracks, &offsets);
        let moof_offset = self.position;
        for (traf, run) in (1..).zip(&tracks) {
            let entry = |(at, sample): (usize, &Sample)| IndexEntry {
                time: sample.presentation(),
                moof_offset,
                traf,
                sample: u32::try_from(at + 1).unwrap_or(u32::MAX),
            };
            if run.is_video {
                let first_key = run.samples.iter().enumerate().find(|(_, s)| s.keyframe);
                self.video_index.extend(first_key.map(entry));
            } else if let Some(audio) = self.audio.as_mut() {
                let first = run.samples.first().map(|s| entry((0, s)));
                audio.index.extend(first);
            }
        }
        out.put_u32(u32::try_from(at - moof_bytes).unwrap_or(u32::MAX));
        out.extend_from_slice(b"mdat");
        for run in &tracks {
            for sample in run.samples {
                out.extend_from_slice(&sample.data);
            }
        }
        self.position += out.len() as u64;
        self.pending_bytes = self.held.as_ref().map_or(0, |held| held.data.len());
        out
    }
}

/// A `free` box `len` bytes long (header included), or `None` when that is
/// below [`MIN_BOX_BYTES`] or above a 32-bit size.
pub fn free_box(len: usize) -> Option<Vec<u8>> {
    if len < MIN_BOX_BYTES {
        return None;
    }
    let mut out = Vec::with_capacity(len);
    out.put_u32(u32::try_from(len).ok()?);
    out.extend_from_slice(b"free");
    out.resize(len, 0);
    Some(out)
}

/// One track's samples in a fragment.
struct Run<'a> {
    track: u32,
    samples: &'a [Sample],
    is_video: bool,
}

fn moof(sequence: u32, tracks: &[Run<'_>], data_offsets: &[i32]) -> Vec<u8> {
    let mut out = Vec::new();
    put_box(&mut out, b"moof", |out| {
        put_full_box(out, b"mfhd", 0, 0, |out| out.put_u32(sequence));
        for (run, &data_offset) in tracks.iter().zip(data_offsets) {
            put_box(out, b"traf", |out| traf(out, run, data_offset));
        }
    });
    out
}

fn traf(out: &mut Vec<u8>, run: &Run<'_>, data_offset: i32) {
    let base_decode = run.samples.first().map_or(0, |s| s.decode);
    let count = u32::try_from(run.samples.len()).unwrap_or(u32::MAX);
    if run.is_video {
        put_full_box(out, b"tfhd", 0, TFHD_DEFAULT_BASE_IS_MOOF, |out| {
            out.put_u32(run.track);
        });
        put_full_box(out, b"tfdt", 1, 0, |out| out.put_u64(base_decode));
        let flags =
            TRUN_DATA_OFFSET | TRUN_DURATION | TRUN_SIZE | TRUN_FLAGS | TRUN_COMPOSITION_OFFSET;
        put_full_box(out, b"trun", 1, flags, |out| {
            out.put_u32(count);
            out.put_i32(data_offset);
            for sample in run.samples {
                out.put_u32(sample.duration);
                out.put_u32(u32::try_from(sample.data.len()).unwrap_or(u32::MAX));
                out.put_u32(if sample.keyframe {
                    SYNC_SAMPLE
                } else {
                    NON_SYNC_SAMPLE
                });
                out.put_i32(sample.offset);
            }
        });
    } else {
        let tfhd_flags = TFHD_DEFAULT_BASE_IS_MOOF | TFHD_DEFAULT_SAMPLE_FLAGS;
        put_full_box(out, b"tfhd", 0, tfhd_flags, |out| {
            out.put_u32(run.track);
            out.put_u32(SYNC_SAMPLE);
        });
        put_full_box(out, b"tfdt", 1, 0, |out| out.put_u64(base_decode));
        let flags = TRUN_DATA_OFFSET | TRUN_DURATION | TRUN_SIZE;
        put_full_box(out, b"trun", 0, flags, |out| {
            out.put_u32(count);
            out.put_i32(data_offset);
            for sample in run.samples {
                out.put_u32(sample.duration);
                out.put_u32(u32::try_from(sample.data.len()).unwrap_or(u32::MAX));
            }
        });
    }
}

fn tfra(out: &mut Vec<u8>, track: u32, entries: &[IndexEntry]) {
    put_full_box(out, b"tfra", 1, 0, |out| {
        out.put_u32(track);
        // traf, trun and sample numbers each 4 bytes long.
        out.put_u32(0x3f);
        out.put_u32(u32::try_from(entries.len()).unwrap_or(u32::MAX));
        for entry in entries {
            out.put_u64(entry.time);
            out.put_u64(entry.moof_offset);
            out.put_u32(entry.traf);
            out.put_u32(1); // the traf's one trun
            out.put_u32(entry.sample);
        }
    });
}

/// Each sample lasts until the next one starts; the last one `last` long.
fn set_durations(samples: &mut [Sample], last: u32) {
    let starts: Vec<u64> = samples.iter().skip(1).map(|s| s.decode).collect();
    let mut next = starts.into_iter();
    for sample in samples {
        sample.duration = match next.next() {
            Some(start) => u32::try_from(start.saturating_sub(sample.decode)).unwrap_or(u32::MAX),
            None => last,
        };
    }
}

/// The header; `delay`: where the video's edit list starts its media.
fn init_segment(video: &VideoConfig, audio: Option<&AudioConfig>, delay: u32) -> Vec<u8> {
    let mut out = Vec::with_capacity(1024);
    put_box(&mut out, b"ftyp", |out| {
        out.extend_from_slice(b"iso6");
        out.put_u32(0);
        for brand in [b"iso6", b"iso5", b"iso4", b"mp41"] {
            out.extend_from_slice(brand);
        }
    });
    put_box(&mut out, b"moov", |out| {
        let next_track = if audio.is_some() { 3 } else { 2 };
        put_full_box(out, b"mvhd", 0, 0, |out| {
            out.put_u32(0); // creation time
            out.put_u32(0); // modification time
            out.put_u32(1000);
            out.put_u32(0); // duration: in the fragments
            out.put_u32(0x0001_0000); // rate 1.0
            out.put_u16(0x0100); // volume 1.0
            out.put_zeros(2 + 8);
            put_matrix(out);
            out.put_zeros(24); // pre_defined
            out.put_u32(next_track);
        });
        put_box(out, b"trak", |out| video_trak(out, video, delay));
        if let Some(audio) = audio {
            put_box(out, b"trak", |out| audio_trak(out, audio));
        }
        put_box(out, b"mvex", |out| {
            trex(out, VIDEO_TRACK);
            if audio.is_some() {
                trex(out, AUDIO_TRACK);
            }
        });
    });
    out
}

fn video_trak(out: &mut Vec<u8>, video: &VideoConfig, delay: u32) {
    let (width, height) = (
        u16::try_from(video.width).unwrap_or(u16::MAX),
        u16::try_from(video.height).unwrap_or(u16::MAX),
    );
    tkhd(out, VIDEO_TRACK, 0, (width, height));
    if delay > 0 {
        edts(out, delay);
    }
    put_box(out, b"mdia", |out| {
        mdhd(out, VIDEO_TIMESCALE);
        hdlr(out, b"vide", b"VideoHandler");
        put_box(out, b"minf", |out| {
            put_full_box(out, b"vmhd", 0, 1, |out| out.put_zeros(8));
            dinf(out);
            stbl(out, |out| {
                let (entry, record) = match video.codec {
                    Codec::H265 => (b"hvc1", b"hvcC"),
                    _ => (b"avc1", b"avcC"),
                };
                put_box(out, entry, |out| {
                    out.put_zeros(6);
                    out.put_u16(1); // data_reference_index
                    out.put_zeros(16); // pre_defined, reserved
                    out.put_u16(width);
                    out.put_u16(height);
                    out.put_u32(0x0048_0000); // 72 dpi
                    out.put_u32(0x0048_0000);
                    out.put_u32(0);
                    out.put_u16(1); // frame_count
                    out.put_zeros(32); // compressorname
                    out.put_u16(0x0018); // depth
                    out.put_u16(0xffff); // pre_defined -1
                    put_box(out, record, |out| out.extend_from_slice(&video.record));
                });
            });
        });
    });
}

fn audio_trak(out: &mut Vec<u8>, audio: &AudioConfig) {
    tkhd(out, AUDIO_TRACK, 0x0100, (0, 0));
    put_box(out, b"mdia", |out| {
        mdhd(out, audio.sample_rate);
        hdlr(out, b"soun", b"SoundHandler");
        put_box(out, b"minf", |out| {
            put_full_box(out, b"smhd", 0, 0, |out| out.put_zeros(4));
            dinf(out);
            stbl(out, |out| {
                put_box(out, b"mp4a", |out| {
                    out.put_zeros(6);
                    out.put_u16(1); // data_reference_index
                    out.put_zeros(8);
                    out.put_u16(audio.channels);
                    out.put_u16(16); // samplesize
                    out.put_zeros(4);
                    // 16.16; rates above 65535 Hz only in the mdhd.
                    let rate = u16::try_from(audio.sample_rate).map_or(0, |r| u32::from(r) << 16);
                    out.put_u32(rate);
                    esds(out, &audio.specific_config);
                });
            });
        });
    });
}

fn tkhd(out: &mut Vec<u8>, track: u32, volume: u16, (width, height): (u16, u16)) {
    // Enabled, in the movie.
    put_full_box(out, b"tkhd", 0, 3, |out| {
        out.put_u32(0); // creation time
        out.put_u32(0); // modification time
        out.put_u32(track);
        out.put_u32(0);
        out.put_u32(0); // duration
        out.put_zeros(8);
        out.put_u16(0); // layer
        out.put_u16(0); // alternate_group
        out.put_u16(volume);
        out.put_u16(0);
        put_matrix(out);
        out.put_u32(u32::from(width) << 16);
        out.put_u32(u32::from(height) << 16);
    });
}

/// One edit: the presentation starts at `media_time` (the track's ticks) of
/// the media and runs to its end. Its duration is 0 because a fragmented
/// file's length is not known when its header is written.
fn edts(out: &mut Vec<u8>, media_time: u32) {
    put_box(out, b"edts", |out| {
        put_full_box(out, b"elst", 0, 0, |out| {
            out.put_u32(1); // entry_count
            out.put_u32(0); // segment_duration
            out.put_u32(media_time); // media_time, below 2^31
            out.put_u16(1); // media_rate 1.0
            out.put_u16(0);
        });
    });
}

fn mdhd(out: &mut Vec<u8>, timescale: u32) {
    put_full_box(out, b"mdhd", 0, 0, |out| {
        out.put_u32(0); // creation time
        out.put_u32(0); // modification time
        out.put_u32(timescale);
        out.put_u32(0); // duration
        out.put_u16(LANGUAGE_UNDETERMINED);
        out.put_u16(0);
    });
}

fn hdlr(out: &mut Vec<u8>, handler: &[u8; 4], name: &[u8]) {
    put_full_box(out, b"hdlr", 0, 0, |out| {
        out.put_u32(0);
        out.extend_from_slice(handler);
        out.put_zeros(12);
        out.extend_from_slice(name);
        out.push(0);
    });
}

fn dinf(out: &mut Vec<u8>) {
    put_box(out, b"dinf", |out| {
        put_full_box(out, b"dref", 0, 0, |out| {
            out.put_u32(1);
            // Flag 1: the media is in this file.
            put_full_box(out, b"url ", 0, 1, |_| {});
        });
    });
}

/// A sample table with one sample entry and no samples (they are in the
/// fragments).
fn stbl(out: &mut Vec<u8>, entry: impl FnOnce(&mut Vec<u8>)) {
    put_box(out, b"stbl", |out| {
        put_full_box(out, b"stsd", 0, 0, |out| {
            out.put_u32(1);
            entry(out);
        });
        put_full_box(out, b"stts", 0, 0, |out| out.put_u32(0));
        put_full_box(out, b"stsc", 0, 0, |out| out.put_u32(0));
        put_full_box(out, b"stsz", 0, 0, |out| out.put_zeros(8));
        put_full_box(out, b"stco", 0, 0, |out| out.put_u32(0));
    });
}

fn trex(out: &mut Vec<u8>, track: u32) {
    put_full_box(out, b"trex", 0, 0, |out| {
        out.put_u32(track);
        out.put_u32(1); // default_sample_description_index
        out.put_zeros(12); // default duration, size and flags: in each trun
    });
}

/// ISO/IEC 14496-1 descriptors: ES_Descriptor ⊃ DecoderConfigDescriptor ⊃
/// DecoderSpecificInfo (the AudioSpecificConfig), and SLConfigDescriptor.
fn esds(out: &mut Vec<u8>, specific_config: &[u8]) {
    put_full_box(out, b"esds", 0, 0, |out| {
        let mut decoder_config: Vec<u8> = vec![
            0x40, // objectTypeIndication: MPEG-4 Audio
            0x15, // streamType 5 (audio) << 2 | upStream 0 | reserved 1
            0, 0, 0, // bufferSizeDB
        ];
        decoder_config.put_u32(0); // maxBitrate
        decoder_config.put_u32(0); // avgBitrate
        put_descriptor(&mut decoder_config, 0x05, specific_config);
        let mut es: Vec<u8> = Vec::new();
        es.put_u16(0); // ES_ID
        es.push(0); // no dependency, URL or OCR stream
        put_descriptor(&mut es, 0x04, &decoder_config);
        put_descriptor(&mut es, 0x06, &[0x02]); // predefined: MP4
        put_descriptor(out, 0x03, &es);
    });
}

fn put_descriptor(out: &mut Vec<u8>, tag: u8, body: &[u8]) {
    out.push(tag);
    // Size in 7-bit groups, most significant first.
    let mut groups = Vec::with_capacity(4);
    let mut size = body.len();
    loop {
        groups.push((size & 0x7f) as u8);
        size >>= 7;
        if size == 0 {
            break;
        }
    }
    let last = groups.len() - 1;
    for (at, group) in groups.into_iter().rev().enumerate() {
        out.push(if at < last { group | 0x80 } else { group });
    }
    out.extend_from_slice(body);
}

fn put_matrix(out: &mut Vec<u8>) {
    for value in MATRIX {
        out.put_u32(value);
    }
}

fn put_parameter_sets(out: &mut Vec<u8>, nals: &[&[u8]]) -> Result<(), Mp4Error> {
    for nal in nals {
        out.put_u16(u16::try_from(nal.len()).map_err(|_| Mp4Error::BadParameterSets)?);
        out.extend_from_slice(nal);
    }
    Ok(())
}

fn push_distinct<'a>(list: &mut Vec<&'a [u8]>, nal: &'a [u8]) {
    if !list.contains(&nal) {
        list.push(nal);
    }
}

fn nal_type(codec: Codec, nal: &[u8]) -> Option<u8> {
    let first = *nal.first()?;
    match codec {
        Codec::H265 => Some((first >> 1) & 0x3f),
        _ => Some(first & 0x1f),
    }
}

enum NalRole {
    Picture,
    ParameterSet,
    /// Access unit delimiters and filler data.
    Dropped,
    Other,
}

fn nal_role(codec: Codec, nal: &[u8]) -> NalRole {
    match (codec, nal_type(codec, nal)) {
        (_, None) => NalRole::Dropped,
        (Codec::H265, Some(0..=31)) => NalRole::Picture,
        (Codec::H265, Some(H265_VPS | H265_SPS | H265_PPS)) => NalRole::ParameterSet,
        (Codec::H265, Some(35 | 38)) => NalRole::Dropped,
        (Codec::H265, Some(_)) => NalRole::Other,
        (_, Some(1..=5)) => NalRole::Picture,
        (_, Some(H264_SPS | H264_PPS)) => NalRole::ParameterSet,
        (_, Some(9 | 12)) => NalRole::Dropped,
        (_, Some(_)) => NalRole::Other,
    }
}

/// `time - origin` in ns, signed.
fn since(time: u64, origin: u64) -> i128 {
    i128::from(time) - i128::from(origin)
}

/// Nanoseconds in a timescale, rounded to the nearest tick.
fn ticks(ns: i128, timescale: u32) -> i128 {
    (ns * i128::from(timescale) + NS_PER_SECOND / 2).div_euclid(NS_PER_SECOND)
}

fn audio_object_type(bits: &mut BitReader<'_>) -> Result<u32, Mp4Error> {
    match bits.read(5)? {
        31 => Ok(32 + bits.read(6)?),
        object_type => Ok(object_type),
    }
}

fn sampling_frequency(bits: &mut BitReader<'_>) -> Result<u32, Mp4Error> {
    const RATES: [u32; 13] = [
        96_000, 88_200, 64_000, 48_000, 44_100, 32_000, 24_000, 22_050, 16_000, 12_000, 11_025,
        8_000, 7_350,
    ];
    let rate = match bits.read(4)? {
        15 => bits.read(24)?,
        index => *RATES.get(index as usize).ok_or(Mp4Error::BadAudioConfig)?,
    };
    if rate == 0 {
        return Err(Mp4Error::BadAudioConfig);
    }
    Ok(rate)
}

struct BitReader<'a> {
    data: &'a [u8],
    at: usize,
}

impl<'a> BitReader<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self { data, at: 0 }
    }

    fn read(&mut self, count: u32) -> Result<u32, Mp4Error> {
        let mut value = 0;
        for _ in 0..count {
            let byte = self.data.get(self.at / 8).ok_or(Mp4Error::BadAudioConfig)?;
            value = (value << 1) | u32::from((byte >> (7 - self.at % 8)) & 1);
            self.at += 1;
        }
        Ok(value)
    }
}

/// Appends a box; its size is filled in once `body` has written it.
fn put_box(out: &mut Vec<u8>, kind: &[u8; 4], body: impl FnOnce(&mut Vec<u8>)) {
    let start = out.len();
    out.put_u32(0);
    out.extend_from_slice(kind);
    body(out);
    let size = u32::try_from(out.len() - start).unwrap_or(u32::MAX);
    if let Some(slot) = out.get_mut(start..start + 4) {
        slot.copy_from_slice(&size.to_be_bytes());
    }
}

fn put_full_box(
    out: &mut Vec<u8>,
    kind: &[u8; 4],
    version: u8,
    flags: u32,
    body: impl FnOnce(&mut Vec<u8>),
) {
    put_box(out, kind, |out| {
        let [_, high, middle, low] = flags.to_be_bytes();
        out.extend_from_slice(&[version, high, middle, low]);
        body(out);
    });
}

/// Big-endian writes.
trait Put {
    fn put_u16(&mut self, value: u16);
    fn put_u32(&mut self, value: u32);
    fn put_u64(&mut self, value: u64);
    fn put_i32(&mut self, value: i32);
    fn put_zeros(&mut self, count: usize);
}

impl Put for Vec<u8> {
    fn put_u16(&mut self, value: u16) {
        self.extend_from_slice(&value.to_be_bytes());
    }
    fn put_u32(&mut self, value: u32) {
        self.extend_from_slice(&value.to_be_bytes());
    }
    fn put_u64(&mut self, value: u64) {
        self.extend_from_slice(&value.to_be_bytes());
    }
    fn put_i32(&mut self, value: i32) {
        self.extend_from_slice(&value.to_be_bytes());
    }
    fn put_zeros(&mut self, count: usize) {
        self.resize(self.len() + count, 0);
    }
}

/// Also the MP4 readers and test streams of `minute`'s tests.
#[cfg(test)]
pub(crate) mod tests;
