//! The forecast itself, from measured facts: no database, no drives, no
//! clock (all of it is passed in), so every rule here is unit-tested.
//!
//! **Daily write rate.** A camera's bytes per day are the average of its
//! most recent *complete* local days (up to [`RATE_DAYS`], in the recorder's
//! time zone): days that started after its oldest kept recording, so a day
//! cleanup has already trimmed at the old end never counts. Today (still
//! going) never counts. A day without footage counts as zero once the camera
//! has recorded for longer than that day, so a camera recording only on
//! events is measured by what it really writes, quiet days included. A
//! camera with no complete day yet is estimated from what it wrote since its
//! first recording, scaled to a day, once that is at least [`LEAST_SPAN_MS`]
//! old (`estimated`); before that there is not enough data.
//!
//! **Capacity.** Each recording drive may hold recordings up to the disk
//! threshold (or, with the threshold off, all but the free-space floor
//! below which nothing is recorded), less what other files use there: the
//! same rule the drive pool places cameras by (`recording::pool::Drive`).
//! Cameras that share drives form a group (the drive pool and the cameras
//! recording to it; a camera's own folder on its own drive is a group of its
//! own); a group's capacity is the sum over its drives, and cleanup keeps
//! the same days for every camera of a group, so its cameras are projected
//! together. A camera's quota caps its share: the others share what is left
//! ([`steady_days`]). The failover folder is not capacity: recordings go
//! there only while their location cannot be used. Bytes kept bookmarks
//! protect are taken out of the capacity, since cleanup never frees them.
//!
//! **Archive.** With an archive on a drive of its own, recordings spend
//! `after_days` on the recording drive, then as long in the archive as its
//! size limit (or its drive) allows: a camera keeps both together, unless its
//! recording drive cannot even hold `after_days` (then nothing reaches the
//! archive). An archive on a drive that also records adds no room: that
//! drive's capacity already holds both tiers, so nothing is counted twice.

use std::collections::BTreeMap;

use crate::recording::failover::free_floor;

pub const DAY_MS: i64 = 86_400_000;
pub const GIB: u64 = 1 << 30;

/// Complete days averaged for the daily write rate (the last week).
pub const RATE_DAYS: usize = 7;
/// Day buckets measured: the rate's week, and the week before it for
/// [`causes`]' comparison (plus today).
pub const DAY_BUCKETS: usize = 1 + RECENT_DAYS + EARLIER_DAYS;
/// Recent days compared against [`EARLIER_DAYS`] earlier ones to find a
/// grown bitrate.
pub const RECENT_DAYS: usize = 3;
pub const EARLIER_DAYS: usize = 7;
/// The least history a rate is estimated from (no complete day yet).
pub const LEAST_SPAN_MS: i64 = 6 * 3_600_000;
/// A recording dated this far after now means the clock is wrong.
const FUTURE_SLACK_MS: i64 = 10 * 60_000;

/// The recent average must be this much above the earlier one ...
const GROWTH_RATIO: f64 = 1.2;
/// ... and by at least this much a day, for a grown bitrate to be a cause.
const GROWTH_LEAST_BYTES: f64 = 512.0 * 1024.0 * 1024.0;
/// A camera whose first recording is this recent is new ...
const NEW_CAMERA_MS: i64 = 7 * DAY_MS;
/// ... when the oldest footage of the others is older by at least this.
const NEW_CAMERA_GAP_MS: i64 = 2 * DAY_MS;
/// A new camera must add at least this share of the daily total to count.
const NEW_CAMERA_SHARE: f64 = 0.05;
/// Other files are a cause from this many bytes, and this share of the
/// space recordings may use.
const OTHER_FILES_LEAST: u64 = 10 * GIB;
const OTHER_FILES_SHARE: f64 = 0.10;
/// Kept bookmarks are a cause from this many bytes, and this share of all
/// recordings.
const KEPT_LEAST: u64 = GIB;
const KEPT_SHARE: f64 = 0.05;
/// A camera holding this share of its quota is at its quota (cleanup trims
/// it every pass).
const QUOTA_FULL_SHARE: f64 = 0.97;

/// Where footage stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum State {
    /// The drive (or quota) still has room: nothing old is deleted yet.
    Filling,
    /// Cleanup already deletes the oldest footage to make room.
    Steady,
    /// Too little recorded to say anything.
    NoData,
}

impl State {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Filling => "filling",
            Self::Steady => "steady",
            Self::NoData => "no_data",
        }
    }
}

/// A daily write rate.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Rate {
    pub bytes_per_day: f64,
    /// Complete days averaged; `0` when estimated.
    pub days: usize,
    /// From less than a complete day.
    pub estimated: bool,
}

/// Local day boundaries (UTC ms): `starts[0]` is today's local midnight,
/// `starts[i]` the midnight `i` days before. Day `i >= 1` spans
/// `starts[i]..starts[i - 1]`; day 0 is today so far.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DayGrid {
    pub starts: Vec<i64>,
}

impl DayGrid {
    /// `count` local midnights back from `now_ms`; `offset_secs` gives the
    /// recorder's UTC offset at an instant (`crate::local_time`).
    pub fn new(now_ms: i64, count: usize, offset_secs: &dyn Fn(i64) -> i64) -> Self {
        let mut starts = Vec::with_capacity(count);
        let mut at = now_ms;
        for _ in 0..count {
            let midnight = local_midnight(at, offset_secs);
            starts.push(midnight);
            at = midnight - 1;
        }
        Self { starts }
    }

    /// Start (UTC ms) of day `index`.
    pub fn start(&self, index: usize) -> Option<i64> {
        self.starts.get(index).copied()
    }
}

/// The local midnight at or before `at_ms`. Asked again at the midnight
/// found, so a day where the offset changes (summer time) is still right.
pub fn local_midnight(at_ms: i64, offset_secs: &dyn Fn(i64) -> i64) -> i64 {
    let local = at_ms + offset_secs(at_ms) * 1000;
    let day = local.div_euclid(DAY_MS) * DAY_MS;
    let guess = day - offset_secs(at_ms) * 1000;
    let midnight = day - offset_secs(guess) * 1000;
    if midnight > at_ms {
        // The offset grew between midnight and `at_ms`: one day back.
        local_midnight(midnight - 1, offset_secs).min(at_ms)
    } else {
        midnight
    }
}

/// "3 Dec 2026" in the recorder's time zone.
pub fn date_text(ms: i64, offset_secs: &dyn Fn(i64) -> i64) -> String {
    const MONTHS: [&str; 12] = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    let local_s = (ms + offset_secs(ms) * 1000).div_euclid(1000);
    let Ok(at) = time::OffsetDateTime::from_unix_timestamp(local_s) else {
        return String::new();
    };
    let month = MONTHS
        .get(usize::from(u8::from(at.month())).saturating_sub(1))
        .copied()
        .unwrap_or_default();
    format!("{} {month} {}", at.day(), at.year())
}

/// What the recording index says about one camera.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct CameraFacts {
    pub id: String,
    pub name: String,
    /// Start of its oldest recording kept (any tier).
    pub oldest_ms: Option<i64>,
    /// Indexed bytes in its recording location / in the archive.
    pub local_bytes: u64,
    pub archive_bytes: u64,
    /// Bytes of recordings that started in each local day of the
    /// [`DayGrid`] (`days[0]`: today so far).
    pub days: Vec<u64>,
    /// Bytes of its recordings a kept bookmark protects.
    pub kept_bytes: u64,
    /// Its quota, when set (recording location only).
    pub quota_bytes: Option<u64>,
    /// It keeps only footage with events: what it writes is not what it
    /// keeps, so its days are not compared for a grown bitrate.
    pub event_trimmed: bool,
    /// The drive group it records to (`Facts::groups`).
    pub group: Option<usize>,
}

impl CameraFacts {
    fn total_bytes(&self) -> u64 {
        self.local_bytes.saturating_add(self.archive_bytes)
    }

    /// The oldest recording, unless the clock makes it nonsense.
    fn oldest(&self, now_ms: i64) -> Option<i64> {
        self.oldest_ms.filter(|ms| *ms <= now_ms + FUTURE_SLACK_MS)
    }

    /// Complete days (1, 2, ...) that started after its oldest recording.
    fn complete_days(&self, grid: &DayGrid, now_ms: i64) -> usize {
        let Some(oldest) = self.oldest(now_ms) else {
            return 0;
        };
        (1..grid.starts.len())
            .take_while(|index| grid.start(*index).is_some_and(|start| start >= oldest))
            .count()
    }

    fn day(&self, index: usize) -> u64 {
        self.days.get(index).copied().unwrap_or(0)
    }

    fn quota_full(&self) -> bool {
        self.quota_bytes
            .is_some_and(|quota| self.local_bytes as f64 >= quota as f64 * QUOTA_FULL_SHARE)
    }
}

/// The daily write rate of a camera (see the module notes).
pub fn camera_rate(camera: &CameraFacts, grid: &DayGrid, now_ms: i64) -> Option<Rate> {
    let oldest = camera.oldest(now_ms)?;
    let complete = camera.complete_days(grid, now_ms).min(RATE_DAYS);
    if complete > 0 {
        let bytes: u64 = (1..=complete).map(|index| camera.day(index)).sum();
        return Some(Rate {
            bytes_per_day: bytes as f64 / complete as f64,
            days: complete,
            estimated: false,
        });
    }
    let span = now_ms.saturating_sub(oldest);
    if span < LEAST_SPAN_MS {
        return None;
    }
    let bytes: u64 = camera.days.iter().sum();
    Some(Rate {
        bytes_per_day: bytes as f64 * DAY_MS as f64 / span as f64,
        days: 0,
        estimated: true,
    })
}

/// One physical drive NeuroWatch records (or archives) to.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct DriveFacts {
    /// NeuroWatch's folders on it.
    pub paths: Vec<String>,
    pub total: u64,
    pub available: u64,
    /// Indexed NeuroWatch recordings on it (every folder of it).
    pub recorded: u64,
    /// Over the threshold with nothing more cleanup may delete.
    pub stuck: bool,
}

impl DriveFacts {
    /// Most its recordings may use: the threshold, or all but the free-space
    /// floor with the threshold off.
    pub fn limit(&self, threshold_percent: u8) -> u64 {
        if threshold_percent == 0 || threshold_percent >= 100 {
            self.total.saturating_sub(free_floor(self.total))
        } else {
            u64::try_from(u128::from(self.total) * u128::from(threshold_percent) / 100)
                .unwrap_or(u64::MAX)
        }
    }

    /// Bytes of files that are not NeuroWatch recordings.
    pub fn other(&self) -> u64 {
        self.total
            .saturating_sub(self.available)
            .saturating_sub(self.recorded)
    }

    /// The space recordings may use: [`Self::limit`] less other files.
    pub fn capacity(&self, threshold_percent: u8) -> u64 {
        self.limit(threshold_percent).saturating_sub(self.other())
    }

    /// Room left before cleanup starts deleting.
    pub fn room(&self, threshold_percent: u8) -> u64 {
        self.limit(threshold_percent)
            .saturating_sub(self.total.saturating_sub(self.available))
    }

    /// Cleanup already deletes the oldest here: at the threshold (within a
    /// margin of a few minutes' writing), or stuck.
    pub fn full(&self, threshold_percent: u8) -> bool {
        let margin = (2 * GIB).max(self.total / 100);
        self.stuck || self.room(threshold_percent) <= margin
    }
}

/// The archive tier, when on.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ArchiveFacts {
    pub after_days: u32,
    /// Most it may hold: its size limit and its drive's capacity, whichever
    /// is less.
    pub capacity: u64,
    /// Indexed bytes in it.
    pub bytes: u64,
    /// Its drive also holds recording locations: it adds no room.
    pub shared_drive: bool,
}

/// Everything measured for one forecast.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Facts {
    pub now_ms: i64,
    pub threshold_percent: u8,
    pub grid: DayGrid,
    pub cameras: Vec<CameraFacts>,
    /// Drive groups: the drives (indexes into `drives`) each group records to.
    pub groups: Vec<Vec<usize>>,
    pub drives: Vec<DriveFacts>,
    pub archive: Option<ArchiveFacts>,
}

/// A camera's forecast.
#[derive(Debug, Clone, PartialEq)]
pub struct CameraForecast {
    pub id: String,
    pub name: String,
    pub oldest_ms: Option<i64>,
    pub oldest_text: Option<String>,
    pub days_kept: Option<f64>,
    pub bytes: u64,
    pub rate: Option<Rate>,
    pub share_percent: f64,
    pub projected_days: Option<f64>,
    pub fills_in_days: Option<f64>,
    pub quota_bytes: Option<u64>,
    /// Its projection is set by its quota, not by the drive.
    pub quota_limited: bool,
    pub state: State,
    /// Recording drives of its group.
    pub drive_count: usize,
}

/// The whole recorder's forecast.
#[derive(Debug, Clone, PartialEq)]
pub struct Overall {
    pub oldest_ms: Option<i64>,
    pub oldest_text: Option<String>,
    pub days_kept: Option<f64>,
    pub bytes: u64,
    pub rate: Option<Rate>,
    /// Space recordings may use on the recording drives.
    pub capacity: u64,
    /// Room left there before cleanup starts.
    pub room: u64,
    pub fills_in_days: Option<f64>,
    pub projected_days: Option<f64>,
    pub state: State,
    pub drive_count: usize,
    pub other_bytes: u64,
    pub kept_bytes: u64,
}

/// A computed forecast (targets are applied when it is read).
#[derive(Debug, Clone, PartialEq)]
pub struct Forecast {
    pub computed_at_ms: i64,
    pub overall: Overall,
    pub cameras: Vec<CameraForecast>,
    pub drives: Vec<DriveFacts>,
    pub threshold_percent: u8,
    pub archive: Option<ArchiveFacts>,
    /// Measured reasons retention is what it is (see [`causes`]); shown when
    /// retention is short of a target or shrinking.
    pub causes: Vec<String>,
    /// Caveats about the measurement (a clock in the future).
    pub notes: Vec<String>,
}

/// The days every camera without a quota keeps once `capacity` is full,
/// when each camera writes `rate` a day and a quota caps its bytes: cleanup
/// deletes the oldest of any camera, so they all keep the same days `D`, and
/// a camera whose quota holds fewer keeps only those (`sum(min(quota,
/// rate * D)) = capacity`). `None` when nothing is written; infinite when
/// every camera stops at its quota first.
pub fn steady_days(capacity: f64, cameras: &[(f64, Option<f64>)]) -> Option<f64> {
    let mut writing: Vec<(f64, f64)> = cameras
        .iter()
        .filter(|(rate, _)| *rate > 0.0)
        .map(|(rate, quota)| (*rate, quota.map_or(f64::INFINITY, |quota| quota / rate)))
        .collect();
    if writing.is_empty() {
        return None;
    }
    writing.sort_by(|a, b| a.1.total_cmp(&b.1));
    let mut left = capacity.max(0.0);
    let mut rate: f64 = writing.iter().map(|(rate, _)| rate).sum();
    for (camera_rate, cap_days) in writing {
        if rate <= 0.0 {
            break;
        }
        let days = left / rate;
        if days <= cap_days {
            return Some(days);
        }
        // This camera stops at its quota: the others share what is left.
        left -= camera_rate * cap_days;
        rate -= camera_rate;
    }
    Some(f64::INFINITY)
}

struct Group {
    capacity: u64,
    room: u64,
    full: bool,
    /// Days a camera without quota keeps there once full.
    days: Option<f64>,
    fills_in: Option<f64>,
    drive_count: usize,
}

/// The forecast from `facts`; `offset_secs` formats dates.
pub fn forecast(facts: &Facts, offset_secs: &dyn Fn(i64) -> i64) -> Forecast {
    let now = facts.now_ms;
    let threshold = facts.threshold_percent;
    let rates: Vec<Option<Rate>> = facts
        .cameras
        .iter()
        .map(|camera| camera_rate(camera, &facts.grid, now))
        .collect();
    let rate_of = |index: usize| -> f64 {
        rates
            .get(index)
            .copied()
            .flatten()
            .map_or(0.0, |rate| rate.bytes_per_day)
    };
    let total_rate: f64 = (0..facts.cameras.len()).map(rate_of).sum();

    let groups: Vec<Group> = facts
        .groups
        .iter()
        .enumerate()
        .map(|(group_index, drives)| {
            let drives: Vec<&DriveFacts> = drives
                .iter()
                .filter_map(|index| facts.drives.get(*index))
                .collect();
            let members: Vec<usize> = facts
                .cameras
                .iter()
                .enumerate()
                .filter(|(_, camera)| camera.group == Some(group_index))
                .map(|(index, _)| index)
                .collect();
            let kept: u64 = members
                .iter()
                .filter_map(|index| facts.cameras.get(*index))
                .map(|camera| camera.kept_bytes)
                .sum();
            let capacity: u64 = drives.iter().map(|drive| drive.capacity(threshold)).sum();
            let room: u64 = drives
                .iter()
                .filter(|drive| !drive.full(threshold))
                .map(|drive| drive.room(threshold))
                .sum();
            let full = !drives.is_empty() && drives.iter().all(|drive| drive.full(threshold));
            let writers: Vec<(f64, Option<f64>)> = members
                .iter()
                .filter_map(|index| {
                    let camera = facts.cameras.get(*index)?;
                    Some((
                        rate_of(*index),
                        camera.quota_bytes.map(|quota| quota as f64),
                    ))
                })
                .collect();
            let usable = capacity.saturating_sub(kept) as f64;
            let days = if drives.is_empty() {
                None
            } else {
                steady_days(usable, &writers)
            };
            // Cameras at their quota delete as much as they write.
            let growing: f64 = members
                .iter()
                .filter(|index| {
                    facts
                        .cameras
                        .get(**index)
                        .is_some_and(|camera| !camera.quota_full())
                })
                .map(|index| rate_of(*index))
                .sum();
            let fills_in = (!full && growing > 0.0).then_some(room as f64 / growing);
            Group {
                capacity,
                room,
                full,
                days,
                fills_in,
                drive_count: drives.len(),
            }
        })
        .collect();

    // The archive (on its own drive) adds its days after `after_days`.
    let archive = facts
        .archive
        .as_ref()
        .filter(|archive| !archive.shared_drive && total_rate > 0.0);
    let archive_days = archive.map(|archive| archive.capacity as f64 / total_rate);
    let archive_full = archive.is_some_and(|archive| {
        archive.capacity.saturating_sub(archive.bytes) <= (2 * GIB).max(archive.capacity / 100)
    });
    let with_archive = |local_days: f64| -> f64 {
        match (archive, archive_days) {
            (Some(archive), Some(extra)) if local_days > f64::from(archive.after_days) => {
                f64::from(archive.after_days) + extra
            }
            _ => local_days,
        }
    };
    // When recordings outlive `after_days` locally, the archive is what fills.
    let archive_takes_over = |local_days: Option<f64>| -> bool {
        archive.is_some_and(|archive| {
            local_days.is_some_and(|days| days > f64::from(archive.after_days))
        })
    };
    let archive_fills_in = archive.and_then(|archive| {
        (!archive_full && total_rate > 0.0)
            .then(|| archive.capacity.saturating_sub(archive.bytes) as f64 / total_rate)
    });

    let mut notes = Vec::new();
    if facts
        .cameras
        .iter()
        .any(|camera| camera.oldest_ms.is_some() && camera.oldest(now).is_none())
    {
        notes.push(
            "Some recordings are dated in the future; check the recorder's clock.".to_owned(),
        );
    }

    let all_bytes: u64 = facts.cameras.iter().map(CameraFacts::total_bytes).sum();
    let cameras: Vec<CameraForecast> = facts
        .cameras
        .iter()
        .enumerate()
        .map(|(index, camera)| {
            let rate = rates.get(index).copied().flatten();
            let oldest = camera.oldest(now);
            let group = camera.group.and_then(|group| groups.get(group));
            let quota_days = camera.quota_bytes.and_then(|quota| {
                rate.filter(|rate| rate.bytes_per_day > 0.0)
                    .map(|rate| quota as f64 / rate.bytes_per_day)
            });
            let drive_days = group.and_then(|group| group.days);
            let local_days = match (quota_days, drive_days) {
                (Some(quota), Some(drive)) => Some(quota.min(drive)),
                (quota, drive) => quota.or(drive),
            };
            let quota_limited =
                quota_days.is_some_and(|quota| drive_days.is_none_or(|d| quota < d));
            let projected = rate
                .filter(|rate| rate.bytes_per_day > 0.0)
                .and(local_days)
                .filter(|days| days.is_finite())
                .map(|days| {
                    if quota_limited {
                        days
                    } else {
                        with_archive(days)
                    }
                });
            let (state, fills_in) = if rate.is_none() {
                (State::NoData, None)
            } else if quota_limited {
                if camera.quota_full() {
                    (State::Steady, None)
                } else {
                    let left = camera
                        .quota_bytes
                        .unwrap_or(0)
                        .saturating_sub(camera.local_bytes) as f64;
                    let per_day = rate.map_or(0.0, |rate| rate.bytes_per_day);
                    let quota_in = (per_day > 0.0).then_some(left / per_day);
                    let drive_in = group.and_then(|group| group.fills_in);
                    let first = match (quota_in, drive_in) {
                        (Some(a), Some(b)) => Some(a.min(b)),
                        (a, b) => a.or(b),
                    };
                    (State::Filling, first)
                }
            } else if archive_takes_over(drive_days) {
                if archive_full {
                    (State::Steady, None)
                } else {
                    (State::Filling, archive_fills_in)
                }
            } else {
                match group {
                    Some(group) if group.full => (State::Steady, None),
                    Some(group) => (State::Filling, group.fills_in),
                    None => (State::Filling, None),
                }
            };
            CameraForecast {
                id: camera.id.clone(),
                name: camera.name.clone(),
                oldest_ms: oldest,
                oldest_text: oldest.map(|ms| date_text(ms, offset_secs)),
                days_kept: oldest.map(|ms| now.saturating_sub(ms).max(0) as f64 / DAY_MS as f64),
                bytes: camera.total_bytes(),
                rate,
                share_percent: if all_bytes == 0 {
                    0.0
                } else {
                    camera.total_bytes() as f64 * 100.0 / all_bytes as f64
                },
                projected_days: projected,
                fills_in_days: fills_in,
                quota_bytes: camera.quota_bytes,
                quota_limited,
                state,
                drive_count: group.map_or(0, |group| group.drive_count),
            }
        })
        .collect();

    let overall_oldest = cameras.iter().filter_map(|camera| camera.oldest_ms).min();
    let overall_rate = {
        let known: Vec<Rate> = cameras.iter().filter_map(|camera| camera.rate).collect();
        (!known.is_empty()).then(|| Rate {
            bytes_per_day: known.iter().map(|rate| rate.bytes_per_day).sum(),
            days: known.iter().map(|rate| rate.days).max().unwrap_or(0),
            estimated: known.iter().any(|rate| rate.estimated),
        })
    };
    // Groups something is written to; the overall projection is the
    // shortest of them (what every camera without a quota keeps at least).
    let writing_groups: Vec<(usize, &Group)> = groups
        .iter()
        .enumerate()
        .filter(|(index, _)| {
            facts
                .cameras
                .iter()
                .enumerate()
                .any(|(camera, member)| member.group == Some(*index) && rate_of(camera) > 0.0)
        })
        .collect();
    let projected = {
        let drive = writing_groups
            .iter()
            .filter_map(|(_, group)| group.days)
            .filter(|days| days.is_finite())
            .map(with_archive)
            .reduce(f64::min);
        // Every camera stops at its quota first: the longest any keeps.
        drive.or_else(|| {
            cameras
                .iter()
                .filter_map(|camera| camera.projected_days)
                .reduce(f64::max)
        })
    };
    let local_days = writing_groups
        .iter()
        .filter_map(|(_, group)| group.days)
        .reduce(f64::min);
    let (state, fills_in) = if overall_rate.is_none() {
        (State::NoData, None)
    } else if archive_takes_over(local_days) {
        if archive_full {
            (State::Steady, None)
        } else {
            (State::Filling, archive_fills_in)
        }
    } else if !writing_groups.is_empty() && writing_groups.iter().all(|(_, group)| group.full) {
        (State::Steady, None)
    } else {
        let first = writing_groups
            .iter()
            .filter_map(|(_, group)| group.fills_in)
            .reduce(f64::min);
        (State::Filling, first)
    };
    let recording_drives: Vec<usize> = {
        let mut all: Vec<usize> = facts.groups.iter().flatten().copied().collect();
        all.sort_unstable();
        all.dedup();
        all
    };
    let drive_facts = |index: &usize| facts.drives.get(*index);
    let overall = Overall {
        oldest_ms: overall_oldest,
        oldest_text: overall_oldest.map(|ms| date_text(ms, offset_secs)),
        days_kept: overall_oldest.map(|ms| now.saturating_sub(ms).max(0) as f64 / DAY_MS as f64),
        bytes: all_bytes,
        rate: overall_rate,
        capacity: groups.iter().map(|group| group.capacity).sum(),
        room: groups.iter().map(|group| group.room).sum(),
        fills_in_days: fills_in,
        projected_days: projected.filter(|_| overall_rate.is_some()),
        state,
        drive_count: recording_drives.len(),
        other_bytes: recording_drives
            .iter()
            .filter_map(drive_facts)
            .map(DriveFacts::other)
            .sum(),
        kept_bytes: facts.cameras.iter().map(|camera| camera.kept_bytes).sum(),
    };
    let limit: u64 = recording_drives
        .iter()
        .filter_map(drive_facts)
        .map(|drive| drive.limit(threshold))
        .sum();
    let causes = causes(facts, &rates, overall_oldest, &overall, limit, offset_secs);
    Forecast {
        computed_at_ms: now,
        overall,
        cameras,
        drives: recording_drives
            .iter()
            .filter_map(drive_facts)
            .cloned()
            .collect(),
        threshold_percent: threshold,
        archive: facts.archive.clone(),
        causes,
        notes,
    }
}

/// Measured reasons retention is short: a grown bitrate, new cameras, other
/// files on the recording drives, kept bookmarks. Each only when the
/// numbers show it (thresholds above); nothing is guessed.
pub fn causes(
    facts: &Facts,
    rates: &[Option<Rate>],
    overall_oldest: Option<i64>,
    overall: &Overall,
    limit: u64,
    offset_secs: &dyn Fn(i64) -> i64,
) -> Vec<String> {
    let now = facts.now_ms;
    let mut found = Vec::new();

    // A grown bitrate: cameras recording through both periods, recent days
    // against the week before.
    let span = RECENT_DAYS + EARLIER_DAYS;
    let mut recent_total = 0.0;
    let mut earlier_total = 0.0;
    let mut grown_by: Vec<(&str, f64)> = Vec::new();
    for camera in &facts.cameras {
        if camera.event_trimmed || camera.complete_days(&facts.grid, now) < span {
            continue;
        }
        let recent =
            (1..=RECENT_DAYS).map(|day| camera.day(day)).sum::<u64>() as f64 / RECENT_DAYS as f64;
        let earlier = (RECENT_DAYS + 1..=span)
            .map(|day| camera.day(day))
            .sum::<u64>() as f64
            / EARLIER_DAYS as f64;
        recent_total += recent;
        earlier_total += earlier;
        grown_by.push((camera.name.as_str(), recent - earlier));
    }
    if earlier_total > 0.0
        && recent_total >= earlier_total * GROWTH_RATIO
        && recent_total - earlier_total >= GROWTH_LEAST_BYTES
    {
        let mut text = format!(
            "Recordings grew from about {}/day to {}/day over the last few days.",
            size_text(earlier_total),
            size_text(recent_total)
        );
        let growth = recent_total - earlier_total;
        if grown_by.len() > 1 {
            if let Some((name, by)) = grown_by.iter().max_by(|a, b| a.1.total_cmp(&b.1)) {
                if *by >= growth * 0.6 {
                    text.push_str(&format!(" Most of the increase is from {name}."));
                }
            }
        }
        found.push(text);
    }

    // New cameras: first recorded recently, while the others' footage goes
    // further back (in steady state every camera's oldest footage is recent).
    let total_rate: f64 = rates.iter().flatten().map(|rate| rate.bytes_per_day).sum();
    let new: Vec<(&CameraFacts, i64, f64)> = facts
        .cameras
        .iter()
        .zip(rates)
        .filter_map(|(camera, rate)| {
            let first = camera.oldest(now)?;
            let rate = (*rate)?.bytes_per_day;
            let oldest = overall_oldest?;
            (first >= now - NEW_CAMERA_MS
                && first >= oldest + NEW_CAMERA_GAP_MS
                && !camera.quota_full()
                && total_rate > 0.0
                && rate >= total_rate * NEW_CAMERA_SHARE)
                .then_some((camera, first, rate))
        })
        .collect();
    match new.as_slice() {
        [] => {}
        [(camera, first, rate)] => found.push(format!(
            "{} started recording on {} and adds about {}/day.",
            camera.name,
            date_text(*first, offset_secs),
            size_text(*rate)
        )),
        several => {
            let names: Vec<&str> = several
                .iter()
                .map(|(camera, _, _)| camera.name.as_str())
                .collect();
            let rate: f64 = several.iter().map(|(_, _, rate)| rate).sum();
            found.push(format!(
                "{} cameras started recording in the last week ({}) and add about {}/day.",
                several.len(),
                names.join(", "),
                size_text(rate)
            ));
        }
    }

    // Other files on the recording drives.
    if overall.other_bytes >= OTHER_FILES_LEAST
        && overall.other_bytes as f64 >= limit as f64 * OTHER_FILES_SHARE
    {
        let place = if overall.drive_count > 1 {
            "the recording drives"
        } else {
            "the recording drive"
        };
        found.push(format!(
            "Other files use about {} on {place}; recordings cannot use that space.",
            size_text(overall.other_bytes as f64)
        ));
    }

    // Kept bookmarks.
    if overall.kept_bytes >= KEPT_LEAST
        && overall.kept_bytes as f64 >= overall.bytes as f64 * KEPT_SHARE
    {
        found.push(format!(
            "Kept bookmarks hold about {} of recordings that cleanup never deletes.",
            size_text(overall.kept_bytes as f64)
        ));
    }
    found
}

/// "40 GB", "1.5 GB", "800 MB", "1.2 TB" (powers of 1024, as the drive list
/// shows sizes).
pub fn size_text(bytes: f64) -> String {
    let gib = bytes.max(0.0) / GIB as f64;
    if gib >= 1024.0 {
        format!("{:.1} TB", gib / 1024.0)
    } else if gib >= 10.0 {
        format!("{gib:.0} GB")
    } else if gib >= 1.0 {
        format!("{gib:.1} GB")
    } else {
        format!("{:.0} MB", gib * 1024.0)
    }
}

/// Whole days, rounded down ("about 21 days"), or "less than a day".
pub fn days_text(days: f64) -> String {
    if !days.is_finite() || days < 1.0 {
        return "less than a day".to_owned();
    }
    let whole = days.floor() as u64;
    if whole == 1 {
        "1 day".to_owned()
    } else {
        format!("{whole} days")
    }
}

/// "about 21 days", or "less than a day".
pub fn about(days: f64) -> String {
    if !days.is_finite() || days < 1.0 {
        "less than a day".to_owned()
    } else {
        format!("about {}", days_text(days))
    }
}

fn days_number(days: f64) -> String {
    if !days.is_finite() || days < 1.0 {
        "less than a day".to_owned()
    } else {
        format!("{}", days.floor() as u64)
    }
}

/// What holds a projection: the recording drive(s), or a camera's quota.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Holder {
    Drives(usize),
    Quota(u64),
}

impl Holder {
    fn fills_in(self, days: f64) -> String {
        let when = about(days);
        match self {
            Self::Drives(count) if count > 1 => format!("The recording drives fill in {when}"),
            Self::Drives(_) => format!("Drive fills in {when}"),
            Self::Quota(bytes) => {
                format!("Its {} limit is reached in {when}", size_text(bytes as f64))
            }
        }
    }
}

/// The warning for a retention `target` (days) that is not met, or `None`.
/// `camera`: a camera's name (else the whole recorder). Short means: the
/// projected days once full are below the target, or (cleanup already
/// deleting) the days kept now are. A recorder still filling that has kept
/// fewer days only because it has not recorded longer is not short.
pub fn shortfall(
    target: u32,
    camera: Option<&str>,
    kept: Option<f64>,
    projected: Option<f64>,
    state: State,
    fills_in: Option<f64>,
    holder: Holder,
) -> Option<String> {
    let target_days = f64::from(target);
    let projected_short = projected.is_some_and(|days| days < target_days);
    let kept_short = state == State::Steady && kept.is_some_and(|days| days < target_days);
    if state == State::NoData || !(projected_short || kept_short) {
        return None;
    }
    let (asked, you, keep) = match camera {
        Some(name) => (
            format!("{name}: you asked for {target} days"),
            "it",
            "keeps",
        ),
        None => (format!("You asked for {target} days"), "you", "keep"),
    };
    let fit = projected.map(|days| format!("{} fit", about(days)));
    let text = match (state, kept) {
        (State::Filling, Some(kept)) if kept < target_days => {
            let mut text = format!("{asked}; {you} currently {keep} {}.", days_number(kept));
            match (fills_in, &fit) {
                (Some(days), Some(fit)) => {
                    text.push_str(&format!(
                        " {} at this rate, and then {fit}.",
                        holder.fills_in(days)
                    ));
                }
                (None, Some(fit)) => text.push_str(&format!(" At this rate only {fit}.")),
                _ => {}
            }
            text
        }
        (State::Filling, kept) => {
            let so_far = kept
                .map(|kept| format!("{you} {keep} {} so far, but ", days_number(kept)))
                .unwrap_or_default();
            match (fills_in, &fit) {
                (Some(days), Some(fit)) => format!(
                    "{asked}; {so_far}{} at this rate, and then only {fit}.",
                    lower_first(&holder.fills_in(days))
                ),
                (_, Some(fit)) => format!("{asked}; {so_far}at this rate only {fit}."),
                _ => format!("{asked}."),
            }
        }
        (_, Some(kept)) if kept < target_days => {
            let mut text = format!(
                "{asked}; {you} currently {keep} {}. Older footage is already being deleted to make room",
                days_number(kept)
            );
            match &fit {
                Some(fit) => text.push_str(&format!("; at this rate {fit}.")),
                None => text.push('.'),
            }
            text
        }
        (_, kept) => {
            let now = kept
                .map(|kept| format!("{you} {keep} {} now, but ", days_number(kept)))
                .unwrap_or_default();
            match &fit {
                Some(fit) => format!("{asked}; {now}at this rate only {fit}."),
                None => format!("{asked}."),
            }
        }
    };
    Some(text)
}

fn lower_first(text: &str) -> String {
    let mut chars = text.chars();
    match chars.next() {
        Some(first) => first.to_lowercase().chain(chars).collect(),
        None => String::new(),
    }
}

/// The retention targets: the whole recorder's and each camera's.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Targets {
    pub days: Option<u32>,
    pub cameras: BTreeMap<String, u32>,
}

/// Which warning a scope has.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Scope {
    Overall,
    Camera(String),
}

/// The warnings `forecast` gives for `targets`, the whole recorder first.
pub fn warnings(forecast: &Forecast, targets: &Targets) -> Vec<(Scope, String)> {
    let mut found = Vec::new();
    if let Some(target) = targets.days {
        let overall = &forecast.overall;
        if let Some(text) = shortfall(
            target,
            None,
            overall.days_kept,
            overall.projected_days,
            overall.state,
            overall.fills_in_days,
            Holder::Drives(overall.drive_count),
        ) {
            found.push((Scope::Overall, text));
        }
    }
    for camera in &forecast.cameras {
        let Some(target) = targets.cameras.get(&camera.id).copied() else {
            continue;
        };
        let holder = match camera.quota_bytes {
            Some(quota) if camera.quota_limited => Holder::Quota(quota),
            _ => Holder::Drives(camera.drive_count),
        };
        if let Some(text) = shortfall(
            target,
            Some(&camera.name),
            camera.days_kept,
            camera.projected_days,
            camera.state,
            camera.fills_in_days,
            holder,
        ) {
            found.push((Scope::Camera(camera.id.clone()), text));
        }
    }
    found
}

/// Retention is shrinking: the projection is well below what is kept now.
pub fn shrinking(forecast: &Forecast) -> bool {
    let overall = &forecast.overall;
    match (overall.days_kept, overall.projected_days) {
        (Some(kept), Some(projected)) => kept >= 1.0 && projected < kept * 0.85,
        _ => false,
    }
}

/// The overall line: "Oldest footage: 3 Dec 2026 · about 21 days kept · at
/// this rate about 25 days".
pub fn summary(forecast: &Forecast) -> String {
    let overall = &forecast.overall;
    let (Some(oldest), Some(kept)) = (&overall.oldest_text, overall.days_kept) else {
        return "No recordings yet.".to_owned();
    };
    let mut parts = vec![
        format!("Oldest footage: {oldest}"),
        format!("{} kept", about(kept)),
    ];
    match (overall.state, overall.projected_days) {
        (State::NoData, _) => parts.push("not enough data yet for a forecast".to_owned()),
        (_, Some(days)) => parts.push(format!("at this rate {}", about(days))),
        (_, None) => {}
    }
    parts.join(" · ")
}
