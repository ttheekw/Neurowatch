//! Where a recording segment sits in its run, read from the file itself.
//!
//! `splitmuxsink` keeps one timeline for a whole recording run: the second
//! segment's timestamps continue where the first stopped. A segment's place
//! is therefore its first cluster's timestamp, and its length the Matroska
//! `Duration` the muxer writes when the segment is finished. Assuming every
//! segment is exactly the configured length drifted (the muxer splits at a
//! keyframe: 59.111 s files on a camera with a 2 s keyframe interval), and
//! the file's modification time is not a reliable end (seconds early on
//! Windows).
//!
//! Only the start of the file is read (`HEAD_BYTES`): the EBML header, the
//! segment's `Info` and its first `Cluster` come first in what the muxer
//! writes. A segment still being written has no `Duration` yet.
//!
//! [`frame_interval_at_end`] reads how far apart a finished segment's last
//! pictures are: from the segment's head it goes to its last clusters (where
//! the index at the end, `Cues`, says they are; else stepping over the
//! elements by their sizes) and reads only their blocks' headers.

use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

/// How much of a segment is read: Info and the first cluster's timestamp
/// are within the first few kilobytes; tracks with large codec headers and a
/// first keyframe that fills a cluster still fit.
const HEAD_BYTES: u64 = 1 << 20;

const EBML_HEADER: u32 = 0x1A45_DFA3;
const SEGMENT: u32 = 0x1853_8067;
const INFO: u32 = 0x1549_A966;
const TIMESTAMP_SCALE: u32 = 0x2A_D7B1;
const DURATION: u32 = 0x4489;
const CLUSTER: u32 = 0x1F43_B675;
const CLUSTER_TIMESTAMP: u32 = 0xE7;
const SEEK_HEAD: u32 = 0x114D_9B74;
const SEEK: u32 = 0x4DBB;
const SEEK_ID: u32 = 0x53AB;
const SEEK_POSITION: u32 = 0x53AC;
const CUES: u32 = 0x1C53_BB6B;
const CUE_POINT: u32 = 0xBB;
const CUE_TRACK_POSITIONS: u32 = 0xB7;
const CUE_CLUSTER_POSITION: u32 = 0xF1;
const TRACKS: u32 = 0x1654_AE6B;
const TRACK_ENTRY: u32 = 0xAE;
const TRACK_NUMBER: u32 = 0xD7;
const TRACK_TYPE: u32 = 0x83;
/// `TrackType` of a video track.
const TRACK_TYPE_VIDEO: u64 = 1;
const SIMPLE_BLOCK: u32 = 0xA3;
const BLOCK_GROUP: u32 = 0xA0;
const BLOCK: u32 = 0xA1;
/// Matroska's default: timestamps in milliseconds.
const DEFAULT_SCALE_NS: u64 = 1_000_000;
/// The most of an `Info` or `Tracks` element read (codec headers included).
const HEADER_ELEMENT_BYTES: u64 = 1 << 20;
/// How many of a segment's last pictures [`frame_interval_at_end`] looks at.
const LAST_PICTURES: usize = 5;

/// A segment's timing on its run's timeline, in milliseconds.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SegmentTiming {
    /// The first cluster's timestamp: where the segment starts in its run.
    pub start_ms: i64,
    /// The finished segment's length; None while it is still being written.
    pub duration_ms: Option<i64>,
}

/// The timing of the Matroska file at `path`, or None if it cannot be read.
pub fn read(path: &Path) -> Option<SegmentTiming> {
    let mut head = Vec::new();
    std::fs::File::open(path)
        .ok()?
        .take(HEAD_BYTES)
        .read_to_end(&mut head)
        .ok()?;
    parse(&head)
}

/// The timing in the first bytes of a Matroska file.
pub fn parse(data: &[u8]) -> Option<SegmentTiming> {
    let mut at = 0;
    let (id, size, body) = element(data, at)?;
    if id != EBML_HEADER {
        return None;
    }
    at = body.checked_add(size?)?;
    let (id, _segment_size, mut at_child) = element(data, at)?;
    if id != SEGMENT {
        return None;
    }
    let mut scale_ns = DEFAULT_SCALE_NS;
    let mut duration_units: Option<f64> = None;
    // The segment's children until the first cluster (a segment still being
    // written has an unknown size: read on until the data runs out).
    while let Some((id, size, body)) = element(data, at_child) {
        match id {
            INFO => {
                let end = body.checked_add(size?)?.min(data.len());
                let mut at_info = body;
                while let Some((id, size, value)) = element(data, at_info) {
                    let size = size?;
                    let bytes = data.get(value..value.checked_add(size)?)?;
                    match id {
                        TIMESTAMP_SCALE => scale_ns = unsigned(bytes)?.max(1),
                        DURATION => duration_units = float(bytes),
                        _ => {}
                    }
                    at_info = value.checked_add(size)?;
                    if at_info >= end {
                        break;
                    }
                }
            }
            CLUSTER => {
                // The cluster's own timestamp is its first child.
                let (id, size, value) = element(data, body)?;
                if id != CLUSTER_TIMESTAMP {
                    return None;
                }
                let bytes = data.get(value..value.checked_add(size?)?)?;
                let start_ns = unsigned(bytes)?.checked_mul(scale_ns)?;
                let duration_ms = duration_units
                    .filter(|units| units.is_finite() && *units > 0.0)
                    .map(|units| (units * scale_ns as f64 / 1_000_000.0).round() as i64);
                return Some(SegmentTiming {
                    start_ms: i64::try_from(start_ns / 1_000_000).ok()?,
                    duration_ms,
                });
            }
            _ => {}
        }
        at_child = body.checked_add(size?)?;
    }
    None
}

/// How far apart the last pictures of the finished Matroska segment at
/// `path` are, in milliseconds: the largest spacing between its video
/// track's last [`LAST_PICTURES`] pictures, in presentation order. None when
/// that cannot be read (no video track, fewer than two pictures, an element
/// of unknown size, not Matroska).
///
/// A camera whose video carries no frame timing gives its pictures no
/// duration, so a segment's recorded length stops at its last picture's
/// start, and the next segment of its run starts one such spacing later.
/// The largest of the last few spacings, not only the last one, covers a
/// camera that sends pictures irregularly (fewer while the scene is still).
pub fn frame_interval_at_end(path: &Path) -> Option<i64> {
    let mut file = std::fs::File::open(path).ok()?;
    let len = file.metadata().ok()?.len();
    let (id, size, body) = header_at(&mut file, 0)?;
    if id != EBML_HEADER {
        return None;
    }
    let (id, size, body) = header_at(&mut file, body.checked_add(size?)?)?;
    if id != SEGMENT {
        return None;
    }
    let end = size
        .and_then(|size| body.checked_add(size))
        .map_or(len, |end| end.min(len));
    let segment = body;
    let mut scale_ns = DEFAULT_SCALE_NS;
    let mut video = None;
    let mut cues: Option<u64> = None;
    let mut jumped = false;
    // The last two clusters: the last one may hold a single picture.
    let mut clusters: [Option<u64>; 2] = [None, None];
    let mut at = body;
    while at < end {
        let (id, size, body) = header_at(&mut file, at)?;
        let size = size?;
        match id {
            SEEK_HEAD => {
                let seek_head = read_at(&mut file, body, size, HEADER_ELEMENT_BYTES)?;
                cues = cues_position(&seek_head).and_then(|cues| segment.checked_add(cues));
            }
            INFO => {
                let info = read_at(&mut file, body, size, HEADER_ELEMENT_BYTES)?;
                if let Some(scale) = child_unsigned(&info, TIMESTAMP_SCALE) {
                    scale_ns = scale.max(1);
                }
            }
            TRACKS => {
                let tracks = read_at(&mut file, body, size, HEADER_ELEMENT_BYTES)?;
                video = video_track(&tracks);
            }
            CLUSTER => {
                clusters = [clusters[1], Some(at)];
                // At the first cluster, go on from the next-to-last one the
                // index names: a file holds a cluster a second or so.
                if !jumped {
                    jumped = true;
                    let late = cues
                        .and_then(|cues| next_to_last_cue(&mut file, cues, segment))
                        .filter(|late| (at + 1..end).contains(late));
                    if let Some(late) = late {
                        at = late;
                        continue;
                    }
                }
            }
            _ => {}
        }
        at = body.checked_add(size)?;
    }
    let video = video?;
    let mut times = Vec::new();
    for cluster in clusters.into_iter().flatten() {
        cluster_pictures(&mut file, cluster, video, scale_ns, &mut times);
    }
    times.sort_unstable();
    times.dedup();
    let last = times.get(times.len().saturating_sub(LAST_PICTURES)..)?;
    last.iter()
        .zip(last.iter().skip(1))
        .map(|(a, b)| b - a)
        .max()
}

/// Push the times (ms) of `video`'s pictures in the cluster at `at`. Stops
/// at the first element it cannot read.
fn cluster_pictures(
    file: &mut std::fs::File,
    at: u64,
    video: u64,
    scale_ns: u64,
    times: &mut Vec<i64>,
) {
    let Some((CLUSTER, Some(size), body)) = header_at(file, at) else {
        return;
    };
    let Some(end) = body.checked_add(size) else {
        return;
    };
    let mut cluster_ts: Option<u64> = None;
    let mut at = body;
    while at < end {
        let Some((id, Some(size), body)) = header_at(file, at) else {
            return;
        };
        match id {
            CLUSTER_TIMESTAMP => {
                cluster_ts = read_at(file, body, size, 8).and_then(|bytes| unsigned(&bytes));
            }
            SIMPLE_BLOCK => {
                if let Some(time) =
                    cluster_ts.and_then(|ts| block_time(file, body, video, ts, scale_ns))
                {
                    times.push(time);
                }
            }
            BLOCK_GROUP => {
                let group_end = body.saturating_add(size);
                let mut at_child = body;
                while at_child < group_end {
                    let Some((id, Some(size), child)) = header_at(file, at_child) else {
                        break;
                    };
                    if id == BLOCK {
                        if let Some(time) =
                            cluster_ts.and_then(|ts| block_time(file, child, video, ts, scale_ns))
                        {
                            times.push(time);
                        }
                    }
                    at_child = child.saturating_add(size);
                }
            }
            _ => {}
        }
        at = body.saturating_add(size);
    }
}

/// The time (ms) of the block whose data starts at `at`, if it is `video`'s.
fn block_time(
    file: &mut std::fs::File,
    at: u64,
    video: u64,
    cluster_ts: u64,
    scale_ns: u64,
) -> Option<i64> {
    let head = read_at(file, at, 11, 11)?;
    let (track, track_len) = vint(&head, 0, false)?;
    if track != video {
        return None;
    }
    let relative: [u8; 2] = head
        .get(track_len..track_len.checked_add(2)?)?
        .try_into()
        .ok()?;
    let relative = i16::from_be_bytes(relative);
    let units = i128::from(cluster_ts) + i128::from(relative);
    i64::try_from(units * i128::from(scale_ns) / 1_000_000).ok()
}

/// Where `Cues` is, from a `SeekHead` element's data (from the segment's data start).
fn cues_position(seek_head: &[u8]) -> Option<u64> {
    let mut at = 0;
    while let Some((id, size, body)) = element(seek_head, at) {
        let size = size?;
        let seek = seek_head.get(body..body.checked_add(size)?)?;
        if id == SEEK
            && children(seek, SEEK_ID).first().and_then(|id| unsigned(id)) == Some(u64::from(CUES))
        {
            return children(seek, SEEK_POSITION)
                .first()
                .and_then(|at| unsigned(at));
        }
        at = body.checked_add(size)?;
    }
    None
}

/// The file offset of the next-to-last cluster the `Cues` element at file
/// offset `at` names (the last one when it names one only).
fn next_to_last_cue(file: &mut std::fs::File, at: u64, segment: u64) -> Option<u64> {
    let (id, size, body) = header_at(file, at)?;
    if id != CUES {
        return None;
    }
    let cues = read_at(file, body, size?, HEADER_ELEMENT_BYTES)?;
    let mut positions: Vec<u64> = children(&cues, CUE_POINT)
        .into_iter()
        .flat_map(|point| children(point, CUE_TRACK_POSITIONS))
        .flat_map(|track| children(track, CUE_CLUSTER_POSITION))
        .filter_map(unsigned)
        .collect();
    positions.sort_unstable();
    positions.dedup();
    let position = positions.iter().rev().nth(1).or(positions.last())?;
    segment.checked_add(*position)
}

/// The data of each child element `wanted` in an element's data.
fn children(data: &[u8], wanted: u32) -> Vec<&[u8]> {
    let mut found = Vec::new();
    let mut at = 0;
    while let Some((id, Some(size), body)) = element(data, at) {
        let Some(value) = body.checked_add(size).and_then(|end| data.get(body..end)) else {
            break;
        };
        if id == wanted {
            found.push(value);
        }
        at = body + size;
    }
    found
}

/// The number of the first video track in a `Tracks` element's data.
fn video_track(tracks: &[u8]) -> Option<u64> {
    let mut at = 0;
    while let Some((id, size, body)) = element(tracks, at) {
        let size = size?;
        let entry = tracks.get(body..body.checked_add(size)?)?;
        if id == TRACK_ENTRY && child_unsigned(entry, TRACK_TYPE) == Some(TRACK_TYPE_VIDEO) {
            return child_unsigned(entry, TRACK_NUMBER);
        }
        at = body.checked_add(size)?;
    }
    None
}

/// The unsigned value of the child element `wanted` in an element's data.
fn child_unsigned(data: &[u8], wanted: u32) -> Option<u64> {
    let mut at = 0;
    while let Some((id, size, body)) = element(data, at) {
        let size = size?;
        let value = data.get(body..body.checked_add(size)?)?;
        if id == wanted {
            return unsigned(value);
        }
        at = body.checked_add(size)?;
    }
    None
}

/// The element header at file offset `at`: its id, size (None when unknown)
/// and the offset its data starts at.
fn header_at(file: &mut std::fs::File, at: u64) -> Option<(u32, Option<u64>, u64)> {
    // An id takes at most 4 bytes and a size at most 8.
    let head = read_at(file, at, 12, 12)?;
    let (id, size, body) = element(&head, 0)?;
    let size = size.map(|size| size as u64);
    Some((id, size, at.checked_add(body as u64)?))
}

/// Up to `len` bytes at file offset `at`; None when `len` is over `limit`.
fn read_at(file: &mut std::fs::File, at: u64, len: u64, limit: u64) -> Option<Vec<u8>> {
    if len > limit {
        return None;
    }
    file.seek(SeekFrom::Start(at)).ok()?;
    let mut bytes = Vec::new();
    file.take(len).read_to_end(&mut bytes).ok()?;
    Some(bytes)
}

/// The element at `at`: its id, size (None when unknown) and where its data starts.
fn element(data: &[u8], at: usize) -> Option<(u32, Option<usize>, usize)> {
    let (id, id_len) = vint(data, at, true)?;
    let (size, size_len) = vint(data, at.checked_add(id_len)?, false)?;
    let id = u32::try_from(id).ok()?;
    let unknown = size_len > 0 && size == (1u64 << (7 * size_len)) - 1;
    let size = if unknown {
        None
    } else {
        Some(usize::try_from(size).ok()?)
    };
    Some((id, size, at + id_len + size_len))
}

/// An EBML variable-length integer at `at`: its value (with the length
/// marker kept for ids, removed for sizes) and its length in bytes.
fn vint(data: &[u8], at: usize, keep_marker: bool) -> Option<(u64, usize)> {
    let first = *data.get(at)?;
    let len = first.leading_zeros() as usize + 1;
    if len > 8 {
        return None;
    }
    let bytes = data.get(at..at.checked_add(len)?)?;
    let mut value = if keep_marker {
        u64::from(first)
    } else {
        u64::from(first) & (0xFF >> len)
    };
    for byte in bytes.get(1..).unwrap_or_default() {
        value = (value << 8) | u64::from(*byte);
    }
    Some((value, len))
}

fn unsigned(bytes: &[u8]) -> Option<u64> {
    if bytes.is_empty() || bytes.len() > 8 {
        return None;
    }
    Some(bytes.iter().fold(0u64, |acc, b| (acc << 8) | u64::from(*b)))
}

fn float(bytes: &[u8]) -> Option<f64> {
    match bytes.len() {
        4 => Some(f64::from(f32::from_be_bytes(bytes.try_into().ok()?))),
        8 => Some(f64::from_be_bytes(bytes.try_into().ok()?)),
        _ => None,
    }
}

/// Finished segments laid out as `matroskamux` writes them, for tests that
/// run without an encoder.
#[cfg(test)]
pub(crate) mod testing {
    /// An element with an 8-byte size.
    fn el(id: &[u8], body: &[u8]) -> Vec<u8> {
        let mut out = id.to_vec();
        out.push(0x01);
        out.extend_from_slice(&(body.len() as u64).to_be_bytes()[1..]);
        out.extend_from_slice(body);
        out
    }

    /// A finished segment of `blocks` (`(track, ms on the run's timeline)`,
    /// in the order written), track 1 video and track 2 sound, millisecond
    /// timestamps, its `Duration` and a new cluster at the first video block
    /// a second or more after the cluster's start; with `indexed`, a
    /// `SeekHead` first and `Cues` (each cluster) at the end.
    pub(crate) fn segment_of_blocks(
        blocks: &[(u8, u64)],
        duration_ms: f64,
        indexed: bool,
    ) -> Vec<u8> {
        let mut info = el(&[0x2A, 0xD7, 0xB1], &[0x0F, 0x42, 0x40]);
        info.extend(el(&[0x44, 0x89], &duration_ms.to_be_bytes()));
        let mut tracks = Vec::new();
        for (number, kind) in [(1u8, 1u8), (2, 2)] {
            let mut entry = el(&[0xD7], &[number]);
            entry.extend(el(&[0x83], &[kind]));
            tracks.extend(el(&[0xAE], &entry));
        }
        let mut head = el(&[0x15, 0x49, 0xA9, 0x66], &info);
        head.extend(el(&[0x16, 0x54, 0xAE, 0x6B], &tracks));
        let mut clusters: Vec<(u64, Vec<u8>)> = Vec::new();
        let mut cluster: Option<(u64, Vec<u8>)> = None;
        for &(track, ms) in blocks {
            let starts_cluster = cluster
                .as_ref()
                .is_none_or(|(start, _)| track == 1 && ms >= start + 1_000);
            if starts_cluster {
                if let Some((start, body)) = cluster.take() {
                    clusters.push((start, cluster_el(start, &body)));
                }
                cluster = Some((ms, Vec::new()));
            }
            if let Some((start, body)) = cluster.as_mut() {
                let relative = i16::try_from(ms as i64 - *start as i64).expect("in a cluster");
                let mut block = vec![0x80 | track];
                block.extend_from_slice(&relative.to_be_bytes());
                block.extend_from_slice(&[0x80, 0x00]);
                body.extend(el(&[0xA3], &block));
            }
        }
        if let Some((start, body)) = cluster {
            clusters.push((start, cluster_el(start, &body)));
        }
        // The SeekHead's size does not depend on the position it holds.
        let seek_head = |cues_at: u64| {
            let mut seek = el(&[0x53, 0xAB], &[0x1C, 0x53, 0xBB, 0x6B]);
            seek.extend(el(&[0x53, 0xAC], &cues_at.to_be_bytes()));
            el(&[0x11, 0x4D, 0x9B, 0x74], &el(&[0x4D, 0xBB], &seek))
        };
        let lead = if indexed { seek_head(0).len() } else { 0 } + head.len();
        let mut segment = Vec::new();
        let mut cues = Vec::new();
        let mut at = lead as u64;
        for (start, bytes) in &clusters {
            let mut point = el(&[0xB3], &start.to_be_bytes());
            let mut position = el(&[0xF7], &[1]);
            position.extend(el(&[0xF1], &at.to_be_bytes()));
            point.extend(el(&[0xB7], &position));
            cues.extend(el(&[0xBB], &point));
            at += bytes.len() as u64;
            segment.extend_from_slice(bytes);
        }
        let segment = if indexed {
            let mut indexed = seek_head(at);
            indexed.extend(head);
            indexed.extend(segment);
            indexed.extend(el(&[0x1C, 0x53, 0xBB, 0x6B], &cues));
            indexed
        } else {
            head.extend(segment);
            head
        };
        let mut file = el(&[0x1A, 0x45, 0xDF, 0xA3], &el(&[0x42, 0x86], &[1]));
        file.extend(el(&[0x18, 0x53, 0x80, 0x67], &segment));
        file
    }

    fn cluster_el(start: u64, blocks: &[u8]) -> Vec<u8> {
        let mut body = el(&[0xE7], &start.to_be_bytes());
        body.extend_from_slice(blocks);
        el(&[0x1F, 0x43, 0xB6, 0x75], &body)
    }

    /// A finished segment of a camera sending `pictures` (ms on the run's
    /// timeline), with a sound block 10 ms after each picture. Its
    /// `Duration` ends at the last picture's start (`frame_ms` None: video
    /// without frame timing) or one `frame_ms` after it.
    pub(crate) fn recorded_segment(pictures: &[u64], frame_ms: Option<u64>) -> Vec<u8> {
        let blocks: Vec<(u8, u64)> = pictures
            .iter()
            .flat_map(|&ms| [(1, ms), (2, ms + 10)])
            .collect();
        let first = pictures.first().copied().unwrap_or(0);
        let last = pictures.last().copied().unwrap_or(0);
        segment_of_blocks(&blocks, (last - first + frame_ms.unwrap_or(0)) as f64, true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn written(name: &str, bytes: &[u8]) -> std::path::PathBuf {
        let now_ns = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path = std::env::temp_dir().join(format!("nw-mkv-{name}-{now_ns}.mkv"));
        std::fs::write(&path, bytes).unwrap();
        path
    }

    #[test]
    fn the_spacing_of_the_last_pictures_is_read_from_the_video_track() {
        // 25 fps for 3 s, sound blocks between the pictures.
        let pictures: Vec<u64> = (0..75).map(|k| 120_000 + k * 40).collect();
        let path = written("25fps", &testing::recorded_segment(&pictures, None));
        assert_eq!(frame_interval_at_end(&path), Some(40));
        assert_eq!(read(&path).unwrap().duration_ms, Some(2_960));
        let _ = std::fs::remove_file(&path);

        // Pictures stored out of order (B-frames): read in presentation order.
        let blocks = [
            (1, 0),
            (1, 120),
            (1, 40),
            (1, 80),
            (1, 240),
            (1, 160),
            (1, 200),
        ];
        let path = written("bframes", &testing::segment_of_blocks(&blocks, 240.0, true));
        assert_eq!(frame_interval_at_end(&path), Some(40));
        let _ = std::fs::remove_file(&path);

        // Irregular pictures: the largest of the last spacings.
        let pictures = [0, 40, 80, 120, 200, 240, 440, 520, 560];
        let path = written("irregular", &testing::recorded_segment(&pictures, None));
        assert_eq!(frame_interval_at_end(&path), Some(200));
        let _ = std::fs::remove_file(&path);
    }

    /// The index at the end leads to the last clusters, so a long file is
    /// not stepped through; without it the clusters are stepped through.
    #[test]
    fn the_last_pictures_are_found_with_or_without_the_index() {
        let pictures: Vec<u64> = (0..300).map(|k| k * 200).collect(); // 5 fps, 60 s
        let blocks: Vec<(u8, u64)> = pictures.iter().map(|&ms| (1, ms)).collect();
        let plain = written(
            "plain",
            &testing::segment_of_blocks(&blocks, 59_800.0, false),
        );
        assert_eq!(frame_interval_at_end(&plain), Some(200));
        let _ = std::fs::remove_file(&plain);

        let mut indexed = testing::segment_of_blocks(&blocks, 59_800.0, true);
        // Damage the second cluster's size: only a jump past it reads the end.
        let clusters: Vec<usize> = indexed
            .windows(4)
            .enumerate()
            .filter(|(_, id)| *id == [0x1F, 0x43, 0xB6, 0x75])
            .map(|(at, _)| at)
            .collect();
        indexed[clusters[1] + 4..clusters[1] + 12]
            .copy_from_slice(&[0x01, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF]);
        let path = written("indexed", &indexed);
        assert_eq!(frame_interval_at_end(&path), Some(200));
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn a_segment_without_two_pictures_has_no_frame_interval() {
        let path = written("one", &testing::recorded_segment(&[5_000], None));
        assert_eq!(frame_interval_at_end(&path), None);
        let _ = std::fs::remove_file(&path);
        // Sound only.
        let blocks = [(2, 0), (2, 20), (2, 40)];
        let path = written("sound", &testing::segment_of_blocks(&blocks, 60.0, true));
        assert_eq!(frame_interval_at_end(&path), None);
        let _ = std::fs::remove_file(&path);
        let path = written("junk", b"not matroska at all");
        assert_eq!(frame_interval_at_end(&path), None);
        let _ = std::fs::remove_file(&path);
    }

    /// An element with a one-byte size.
    fn el(id: &[u8], body: &[u8]) -> Vec<u8> {
        let mut out = id.to_vec();
        out.push(0x80 | u8::try_from(body.len()).unwrap());
        out.extend_from_slice(body);
        out
    }

    fn file(info: &[u8], cluster_ts: u64, segment_size_known: bool) -> Vec<u8> {
        let mut segment_body = el(&[0x15, 0x49, 0xA9, 0x66], info);
        let ts = cluster_ts.to_be_bytes();
        let first = ts.iter().position(|b| *b != 0).unwrap_or(7);
        let cluster_body = el(&[0xE7], &ts[first..]);
        segment_body.extend(el(&[0x1F, 0x43, 0xB6, 0x75], &cluster_body));
        let mut out = el(&[0x1A, 0x45, 0xDF, 0xA3], &el(&[0x42, 0x86], &[1]));
        out.extend_from_slice(&[0x18, 0x53, 0x80, 0x67]);
        if segment_size_known {
            out.extend_from_slice(&[0x40, u8::try_from(segment_body.len()).unwrap()]);
        } else {
            out.push(0xFF); // unknown size: still being written
        }
        out.extend(segment_body);
        out
    }

    #[test]
    fn a_finished_segment_has_its_place_and_length() {
        let mut info = el(&[0x2A, 0xD7, 0xB1], &[0x0F, 0x42, 0x40]); // 1 ms scale
        info.extend(el(&[0x44, 0x89], &59_110.8_f64.to_be_bytes()));
        let timing = parse(&file(&info, 59_111, true)).unwrap();
        assert_eq!(
            timing,
            SegmentTiming {
                start_ms: 59_111,
                duration_ms: Some(59_111)
            }
        );
    }

    #[test]
    fn a_segment_being_written_has_no_length_yet() {
        let info = el(&[0x2A, 0xD7, 0xB1], &[0x0F, 0x42, 0x40]);
        let timing = parse(&file(&info, 118_221, false)).unwrap();
        assert_eq!(timing.start_ms, 118_221);
        assert_eq!(timing.duration_ms, None);
    }

    #[test]
    fn other_timestamp_scales_are_honoured() {
        // 100 µs units: 2 s start, 1.5 s long.
        let mut info = el(&[0x2A, 0xD7, 0xB1], &[0x01, 0x86, 0xA0]);
        info.extend(el(&[0x44, 0x89], &15_000.0_f32.to_be_bytes()));
        let timing = parse(&file(&info, 20_000, true)).unwrap();
        assert_eq!(timing.start_ms, 2_000);
        assert_eq!(timing.duration_ms, Some(1_500));
    }

    #[test]
    fn anything_else_is_not_read() {
        assert_eq!(parse(b""), None);
        assert_eq!(parse(b"\0\0\0\x18ftypmp42"), None);
        let info = el(&[0x2A, 0xD7, 0xB1], &[0x0F, 0x42, 0x40]);
        let whole = file(&info, 5, true);
        assert_eq!(
            parse(&whole[..whole.len() - 3]),
            None,
            "cut before the cluster time"
        );
    }
}
