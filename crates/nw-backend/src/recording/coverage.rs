//! Recording coverage: the gaps in a camera's recordings, why each happened,
//! and how much of each local day was recorded.
//!
//! Pure: no I/O, no clock, no locks. The caller reads the segments, events,
//! schedule and time zone, and passes them in ([`Inputs`]). Every list is
//! capped, so a huge range costs bounded time and memory.

use std::collections::BTreeMap;

use nw_core::coverage::{CameraCoverage, CoverageGap, DayCoverage, GapCause};
use nw_core::event::EventKind;

use crate::recording::policy::RecordingMode;

/// Segments this close together are one recording (segment rollover takes a
/// second or two); a gap at least this long is reported.
pub const ROLLOVER_THRESHOLD_MS: i64 = 15_000;
/// A start this soon after a gap's end still explains the gap.
pub const STARTUP_SLACK_MS: i64 = 5_000;
/// An event going on this soon after the recordings stop is why they did.
const ONSET_MS: i64 = 2 * MINUTE_MS;
/// The newest recording is indexed a little behind: a gap up to now this much
/// longer than a file is not one yet.
const INDEX_LAG_MS: i64 = MINUTE_MS;
/// Share of a gap's minutes that must be outside the recording schedule for
/// the schedule to explain it.
pub const SCHEDULE_SHARE: f64 = 0.95;
/// Most gaps returned (and attributed); more mark the result incomplete.
pub const MAX_GAPS: usize = 5_000;
/// Most days returned; more mark the result incomplete.
pub const MAX_DAYS: usize = 400;
/// What a stale open segment is assumed to have lasted when no segment
/// duration is known.
const DEFAULT_MAX_SEGMENT_MS: i64 = 15 * 60_000;
const MINUTE_MS: i64 = 60_000;
const DAY_MS: i64 = 24 * 60 * MINUTE_MS;
const DAY_MINUTES: usize = 1_440;
const WEEK_MINUTES: usize = 7 * DAY_MINUTES;
const WEEK_MS: i64 = 7 * DAY_MS;
/// Longest stretch of the schedule read from one calendar lookup, so a
/// change of UTC offset shifts at most this much.
const SCHEDULE_RUN_MINUTES: usize = 15;
/// What a gap's detail says when the recorder restarted itself.
pub const SELF_RESTART_DETAIL: &str = "NeuroWatch restarted itself";

/// What the gap up to now says for a camera the camera limit stopped.
pub const OVER_LIMIT_DETAIL: &str = "This camera is stopped: over the camera limit";

/// A recorded segment (ms since 1970); an open one has no end yet.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Span {
    pub start_ms: i64,
    pub end_ms: Option<i64>,
}

/// An event that may explain a gap. `camera_id` is `None` for events about
/// the whole recorder (a missing drive, the recorder starting).
#[derive(Debug, Clone, PartialEq)]
pub struct CauseEvent {
    pub kind: EventKind,
    pub camera_id: Option<String>,
    pub start_ms: i64,
    /// `None` while the event is still going on.
    pub end_ms: Option<i64>,
    pub detail: Option<String>,
}

/// The camera's recording schedule as it is now.
#[derive(Debug, Clone, Copy)]
pub struct Schedule<'a> {
    /// The camera records locally at all.
    pub enabled: bool,
    /// The mode at every minute of the week, Monday 00:00 first
    /// ([`crate::recording::policy::weekly_modes`]); `None` when the schedule
    /// could not be read, which leaves the schedule out.
    pub weekly: Option<&'a [RecordingMode]>,
    /// Since when it is as it is now (ms); 0: always, as far as known. What
    /// was to be recorded before is not known.
    pub since_ms: i64,
}

/// Everything [`compute`] reads.
pub struct Inputs<'a> {
    pub camera_id: &'a str,
    pub start_ms: i64,
    pub end_ms: i64,
    pub now_ms: i64,
    /// How long one segment lasts at most (a stale open segment is assumed
    /// to have lasted this long); 0 for the default.
    pub max_segment_ms: i64,
    pub segments: &'a [Span],
    pub events: &'a [CauseEvent],
    /// The start of the camera's oldest kept recording; `None` without any.
    pub oldest_kept_ms: Option<i64>,
    /// The camera limit stopped this camera: a gap up to now is that.
    pub over_limit: bool,
    pub schedule: Schedule<'a>,
    /// The recorder's UTC offset (seconds) at a time (seconds since 1970).
    pub offset_s: &'a dyn Fn(i64) -> i32,
    /// The recorder's weekday (Monday = 0) and minute of the day at a time
    /// (seconds since 1970).
    pub calendar: &'a dyn Fn(i64) -> Option<(u8, usize)>,
}

/// The schedule reduced to what coverage needs.
enum Plan<'a> {
    /// Every minute should be recorded (or the schedule is unknown).
    All,
    /// No minute should be recorded continuously.
    Nothing,
    /// Some minutes should; `true` per minute of the week that should.
    Weekly(&'a [RecordingMode]),
}

impl<'a> Plan<'a> {
    fn of(schedule: &Schedule<'a>) -> Self {
        if !schedule.enabled {
            return Self::Nothing;
        }
        let Some(weekly) = schedule.weekly.filter(|w| w.len() == WEEK_MINUTES) else {
            return Self::All;
        };
        let wanted = weekly.iter().filter(|m| wanted(**m)).count();
        if wanted == WEEK_MINUTES {
            Self::All
        } else if wanted == 0 {
            Self::Nothing
        } else {
            Self::Weekly(weekly)
        }
    }

    /// The part of `[start, end)` that should be recorded (ms).
    fn expected_ms(
        &self,
        start: i64,
        end: i64,
        calendar: &dyn Fn(i64) -> Option<(u8, usize)>,
    ) -> i64 {
        if end <= start {
            return 0;
        }
        match self {
            Self::All => end - start,
            Self::Nothing => 0,
            Self::Weekly(grid) => weekly_expected_ms(grid, start, end, calendar),
        }
    }

    /// Whether the schedule explains (nearly) all of a gap.
    fn explains(&self, gap: (i64, i64), calendar: &dyn Fn(i64) -> Option<(u8, usize)>) -> bool {
        let length = gap.1 - gap.0;
        if length <= 0 {
            return false;
        }
        let unscheduled_share = match self {
            Self::All => return false,
            Self::Nothing => return true,
            Self::Weekly(grid) if length > WEEK_MS => {
                let off = grid.iter().filter(|m| !wanted(**m)).count();
                off as f64 / WEEK_MINUTES as f64
            }
            Self::Weekly(_) => {
                let off = length - self.expected_ms(gap.0, gap.1, calendar);
                off as f64 / length as f64
            }
        };
        unscheduled_share >= SCHEDULE_SHARE
    }
}

/// A minute in this mode should be recorded continuously.
fn wanted(mode: RecordingMode) -> bool {
    mode == RecordingMode::Continuous
}

/// The part of `[start, end)` in minutes `grid` wants recorded. A time the
/// calendar cannot place counts as wanted (never blames the schedule).
fn weekly_expected_ms(
    grid: &[RecordingMode],
    start: i64,
    end: i64,
    calendar: &dyn Fn(i64) -> Option<(u8, usize)>,
) -> i64 {
    let mut total = 0;
    let mut at = start;
    while at < end {
        let minute_start = at - at.rem_euclid(MINUTE_MS);
        let slot = calendar(at.div_euclid(1000))
            .filter(|(day, minute)| *day < 7 && *minute < DAY_MINUTES)
            .map(|(day, minute)| usize::from(day) * DAY_MINUTES + minute);
        let Some(slot) = slot else {
            let next = (minute_start + MINUTE_MS).min(end);
            total += next - at;
            at = next;
            continue;
        };
        let want = grid.get(slot).copied().is_none_or(wanted);
        let mut run = 1;
        while run < SCHEDULE_RUN_MINUTES
            && grid
                .get((slot + run) % WEEK_MINUTES)
                .copied()
                .is_none_or(wanted)
                == want
        {
            run += 1;
        }
        let next = minute_start
            .saturating_add(i64::try_from(run).unwrap_or(1) * MINUTE_MS)
            .min(end);
        if want {
            total += next - at;
        }
        at = next;
    }
    total
}

/// How long one recorded file lasts at most.
fn file_ms(max_segment_ms: i64) -> i64 {
    if max_segment_ms > 0 {
        max_segment_ms
    } else {
        DEFAULT_MAX_SEGMENT_MS
    }
}

/// Segments as recorded stretches: sorted, overlaps merged, and segments
/// less than `threshold_ms` apart joined (normal rollover is no gap). An
/// open segment runs to `now_ms` when it is the newest one; an older open
/// segment (left by a stop that did not close it) is assumed to have lasted
/// `max_segment_ms`.
pub fn merge_bridged(
    segments: &[Span],
    now_ms: i64,
    max_segment_ms: i64,
    threshold_ms: i64,
) -> Vec<(i64, i64)> {
    let max_segment_ms = file_ms(max_segment_ms);
    let newest_start = segments.iter().map(|s| s.start_ms).max();
    let mut spans: Vec<(i64, i64)> = segments
        .iter()
        .map(|segment| {
            let end = match segment.end_ms {
                Some(end) => end,
                None if Some(segment.start_ms) == newest_start => now_ms,
                None => segment.start_ms.saturating_add(max_segment_ms),
            };
            (segment.start_ms, end.max(segment.start_ms))
        })
        .collect();
    spans.sort_unstable();
    let mut merged: Vec<(i64, i64)> = Vec::with_capacity(spans.len());
    for (start, end) in spans {
        match merged.last_mut() {
            Some(last) if start.saturating_sub(last.1) < threshold_ms => {
                last.1 = last.1.max(end);
            }
            _ => merged.push((start, end)),
        }
    }
    merged
}

/// The stretches of `[start_ms, window_end_ms)` that `merged` (sorted, from
/// [`merge_bridged`]) leaves uncovered, at least `threshold_ms` long; the
/// edges of the window count.
pub fn find_gaps(
    merged: &[(i64, i64)],
    start_ms: i64,
    window_end_ms: i64,
    threshold_ms: i64,
) -> Vec<(i64, i64)> {
    let mut gaps = Vec::new();
    if window_end_ms <= start_ms {
        return gaps;
    }
    let mut cursor = start_ms;
    for &(start, end) in merged {
        if start >= window_end_ms {
            break;
        }
        if end <= cursor {
            continue;
        }
        if start > cursor && start - cursor >= threshold_ms {
            gaps.push((cursor, start));
        }
        cursor = cursor.max(end);
        if cursor >= window_end_ms {
            break;
        }
    }
    if window_end_ms - cursor >= threshold_ms {
        gaps.push((cursor, window_end_ms));
    }
    gaps
}

/// The recorder started after a stop it did not make itself: its start
/// event says so ([`crate::run_marker::UNCLEAN_NOTE`]), or the supervisor
/// started it again after a crash ([`crate::supervise::UNEXPECTED_STOP_PHRASE`],
/// which older history has too).
pub fn startup_was_unclean(detail: Option<&str>) -> bool {
    detail.is_some_and(|detail| {
        detail.contains(crate::run_marker::UNCLEAN_NOTE)
            || detail.contains(crate::supervise::UNEXPECTED_STOP_PHRASE)
    })
}

/// Why nothing was recorded during `gap`: the first cause that matches by
/// [`GapCause::PRIORITY`], the others that match too, and a detail.
pub fn attribute(gap: (i64, i64), inputs: &Inputs) -> (GapCause, Vec<GapCause>, Option<String>) {
    attribute_with(gap, inputs, &Plan::of(&inputs.schedule))
}

/// Whether something going on during `event` explains `gap`: it lasted for
/// most of the gap, or was going on when the recordings stopped. A camera
/// offline for a minute does not explain the five hours around it.
fn covers(gap: (i64, i64), event: (i64, i64)) -> bool {
    if event.0 > gap.1 || event.1 < gap.0 {
        return false;
    }
    let shared = event.1.min(gap.1) - event.0.max(gap.0);
    event.0 <= gap.0.saturating_add(ONSET_MS) || shared.saturating_mul(2) >= gap.1 - gap.0
}

fn attribute_with(
    gap: (i64, i64),
    inputs: &Inputs,
    plan: &Plan,
) -> (GapCause, Vec<GapCause>, Option<String>) {
    let (gap_start, gap_end) = gap;
    let mut matched = [false; GapCause::PRIORITY.len()];
    let mut mark = |cause: GapCause| {
        if let Some(hit) = GapCause::PRIORITY
            .iter()
            .position(|c| *c == cause)
            .and_then(|i| matched.get_mut(i))
        {
            *hit = true;
        }
    };
    let mut self_restart = false;
    for event in inputs.events {
        let this_camera = event.camera_id.as_deref() == Some(inputs.camera_id);
        let recorder_or_this_camera = event.camera_id.is_none() || this_camera;
        let event_end = event.end_ms.unwrap_or(inputs.now_ms).max(event.start_ms);
        let overlaps = covers(gap, (event.start_ms, event_end));
        match event.kind {
            EventKind::CameraOffline if this_camera && overlaps => mark(GapCause::CameraOffline),
            EventKind::StorageMissing if recorder_or_this_camera && overlaps => {
                mark(GapCause::DriveMissing)
            }
            EventKind::RecordingFailed if this_camera && overlaps => {
                mark(GapCause::RecordingFailed)
            }
            EventKind::IndexFailed if recorder_or_this_camera && overlaps => {
                mark(GapCause::RecordingFailed)
            }
            EventKind::BackendStarted
                if recorder_or_this_camera
                    && gap_start <= event.start_ms
                    && event.start_ms <= gap_end.saturating_add(STARTUP_SLACK_MS)
                    // Nothing recorded until it started; hours without
                    // recordings after that have another reason.
                    && (gap_end - event.start_ms <= ONSET_MS
                        || covers(gap, (gap_start + ONSET_MS + 1, event.start_ms))) =>
            {
                let detail = event.detail.as_deref();
                if startup_was_unclean(detail) {
                    mark(GapCause::StoppedUnexpectedly);
                } else {
                    mark(GapCause::RecorderStopped);
                    self_restart |= detail
                        .is_some_and(|d| d.contains(crate::events::health::SELF_RESTART_PHRASE));
                }
            }
            _ => {}
        }
    }
    if gap_start >= inputs.schedule.since_ms && plan.explains(gap, inputs.calendar) {
        mark(GapCause::ScheduleOff);
    }
    let mut causes = GapCause::PRIORITY
        .iter()
        .zip(matched)
        .filter(|(_, hit)| *hit)
        .map(|(cause, _)| *cause);
    let Some(cause) = causes.next() else {
        let detail =
            (inputs.over_limit && gap_end >= inputs.now_ms).then(|| OVER_LIMIT_DETAIL.to_owned());
        return (GapCause::Unknown, Vec::new(), detail);
    };
    let also = causes.collect();
    let detail = (cause == GapCause::RecorderStopped && self_restart)
        .then(|| SELF_RESTART_DETAIL.to_owned());
    (cause, also, detail)
}

/// The local day holding `ts_ms`: its midnight and the next (ms since 1970).
/// Each midnight uses the offset in force at it, so a day the clocks change
/// lasts 23 or 25 hours.
pub fn local_day_bounds(ts_ms: i64, offset_s: &dyn Fn(i64) -> i32) -> (i64, i64) {
    let offset_ms = |at_ms: i64| i64::from(offset_s(at_ms.div_euclid(1000))) * 1000;
    let local = ts_ms.saturating_add(offset_ms(ts_ms));
    let local_midnight = local - local.rem_euclid(DAY_MS);
    // The instant a local midnight falls on: probe the offset near it, then
    // read the offset at the instant that gives.
    let midnight_at = |local_midnight: i64| {
        let guess = local_midnight - offset_ms(local_midnight);
        local_midnight - offset_ms(guess)
    };
    let start = midnight_at(local_midnight);
    let end = midnight_at(local_midnight + DAY_MS);
    if start <= ts_ms && ts_ms < end {
        (start, end)
    } else {
        // An offset that jumps around: the plain day at the offset of `ts_ms`.
        let start = local_midnight - offset_ms(ts_ms);
        (start, start + DAY_MS)
    }
}

/// The camera's gaps (each with its cause) and per-day coverage over
/// `[start_ms, end_ms]`, up to `now_ms`: nothing after now is a gap, and
/// today counts only its hours so far.
pub fn compute(inputs: &Inputs) -> CameraCoverage {
    let threshold = ROLLOVER_THRESHOLD_MS;
    let window_end = inputs.end_ms.min(inputs.now_ms);
    let plan = Plan::of(&inputs.schedule);
    let mut merged = merge_bridged(
        inputs.segments,
        window_end.max(inputs.start_ms),
        inputs.max_segment_ms,
        threshold,
    );
    // Where the camera's recordings begin: nothing can be said before.
    let known_from = inputs
        .oldest_kept_ms
        .unwrap_or(inputs.start_ms)
        .clamp(inputs.start_ms, window_end.max(inputs.start_ms));
    let mut all_gaps = find_gaps(&merged, known_from, window_end, threshold);
    // The file being recorded now is indexed a little behind: up to now it is
    // no gap, unless something says that recording stopped.
    if window_end == inputs.now_ms {
        if let (Some(&gap), Some(last)) = (all_gaps.last(), merged.last_mut()) {
            if gap.1 == window_end
                && gap.0 == last.1
                && gap.1 - gap.0 <= file_ms(inputs.max_segment_ms) + INDEX_LAG_MS
                && !inputs.over_limit
                && attribute_with(gap, inputs, &plan).0 == GapCause::Unknown
            {
                all_gaps.pop();
                last.1 = window_end;
            }
        }
    }
    if known_from - inputs.start_ms >= threshold {
        all_gaps.insert(0, (inputs.start_ms, known_from));
    }
    let mut complete = all_gaps.len() <= MAX_GAPS;
    let gaps: Vec<CoverageGap> = all_gaps
        .iter()
        .take(MAX_GAPS)
        .map(|&gap| {
            let (cause, also, detail) = if gap.1 <= known_from {
                (GapCause::NotKept, Vec::new(), None)
            } else {
                attribute_with(gap, inputs, &plan)
            };
            CoverageGap {
                start_ms: gap.0,
                end_ms: gap.1,
                cause,
                also,
                detail,
            }
        })
        .collect();
    let cause_of = |i: usize| gaps.get(i).map_or(GapCause::Unknown, |g| g.cause);

    // The share recorded counts from here.
    let judged_from = known_from.max(inputs.schedule.since_ms);
    let mut days = Vec::new();
    if window_end > inputs.start_ms {
        let mut bounds = local_day_bounds(inputs.start_ms, inputs.offset_s);
        let mut first_gap = 0;
        while bounds.0 < window_end {
            if days.len() >= MAX_DAYS {
                complete = false;
                break;
            }
            let window = (bounds.0.max(inputs.start_ms), bounds.1.min(window_end));
            let elapsed_ms = (window.1 - window.0).max(0);
            let expected_ms =
                plan.expected_ms(judged_from.max(window.0), window.1, inputs.calendar);
            let mut unrecorded_expected = 0;
            let mut causes: BTreeMap<GapCause, i64> = BTreeMap::new();
            while all_gaps.get(first_gap).is_some_and(|g| g.1 <= window.0) {
                first_gap += 1;
            }
            for (i, gap) in all_gaps.iter().enumerate().skip(first_gap) {
                if gap.0 >= window.1 {
                    break;
                }
                let piece = (gap.0.max(window.0), gap.1.min(window.1));
                if piece.1 <= piece.0 {
                    continue;
                }
                unrecorded_expected +=
                    plan.expected_ms(judged_from.max(piece.0), piece.1, inputs.calendar);
                *causes.entry(cause_of(i)).or_insert(0) += piece.1 - piece.0;
            }
            let recorded_ms = if merged.is_empty() {
                0
            } else {
                (expected_ms - unrecorded_expected).clamp(0, expected_ms.max(0))
            };
            let percent = (expected_ms > 0).then(|| {
                let share = recorded_ms as f64 / expected_ms as f64 * 100.0;
                (share.clamp(0.0, 100.0) * 100.0).round() / 100.0
            });
            days.push(DayCoverage {
                start_ms: bounds.0,
                end_ms: bounds.1,
                elapsed_ms,
                expected_ms,
                recorded_ms,
                percent,
                causes,
            });
            let next = local_day_bounds(bounds.1, inputs.offset_s);
            if next.0 <= bounds.0 {
                break;
            }
            bounds = next;
        }
    }

    CameraCoverage {
        camera_id: inputs.camera_id.to_owned(),
        threshold_ms: threshold,
        now_ms: inputs.now_ms,
        complete,
        gaps,
        days,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const H: i64 = 3_600_000;
    const M: i64 = MINUTE_MS;
    const S: i64 = 1_000;
    /// 2024-01-01 00:00 UTC, a Monday.
    const MONDAY: i64 = 1_704_067_200_000;

    fn utc(_: i64) -> i32 {
        0
    }

    /// Weekday and minute in UTC.
    fn utc_calendar(unix_s: i64) -> Option<(u8, usize)> {
        let days = unix_s.div_euclid(86_400);
        let day = u8::try_from((days + 3).rem_euclid(7)).ok()?;
        let minute = usize::try_from(unix_s.rem_euclid(86_400) / 60).ok()?;
        Some((day, minute))
    }

    fn closed(start: i64, end: i64) -> Span {
        Span {
            start_ms: start,
            end_ms: Some(end),
        }
    }

    fn event(kind: EventKind, camera: Option<&str>, start: i64, end: Option<i64>) -> CauseEvent {
        CauseEvent {
            kind,
            camera_id: camera.map(str::to_owned),
            start_ms: start,
            end_ms: end,
            detail: None,
        }
    }

    fn started(at: i64, detail: &str) -> CauseEvent {
        CauseEvent {
            detail: Some(detail.to_owned()),
            ..event(EventKind::BackendStarted, None, at, Some(at))
        }
    }

    fn inputs<'a>(
        segments: &'a [Span],
        events: &'a [CauseEvent],
        start: i64,
        end: i64,
        now: i64,
    ) -> Inputs<'a> {
        Inputs {
            camera_id: "cam-1",
            start_ms: start,
            end_ms: end,
            now_ms: now,
            max_segment_ms: 60 * S,
            segments,
            events,
            oldest_kept_ms: None,
            over_limit: false,
            schedule: Schedule {
                enabled: true,
                weekly: None,
                since_ms: 0,
            },
            offset_s: &utc,
            calendar: &utc_calendar,
        }
    }

    fn gaps_of(segments: &[Span], start: i64, end: i64) -> Vec<(i64, i64)> {
        let merged = merge_bridged(segments, end, 60 * S, ROLLOVER_THRESHOLD_MS);
        find_gaps(&merged, start, end, ROLLOVER_THRESHOLD_MS)
    }

    // ------------------------------------------------------------------
    // Merging and gaps
    // ------------------------------------------------------------------

    #[test]
    fn contiguous_and_rollover_boundaries_are_no_gaps() {
        let t = MONDAY;
        let segments = [
            closed(t, t + M),
            closed(t + M, t + 2 * M),
            closed(t + 2 * M + S, t + 3 * M),
            closed(t + 3 * M + 2 * S, t + 4 * M),
            closed(t + 4 * M + 14_900, t + 5 * M),
        ];
        assert!(gaps_of(&segments, t, t + 5 * M).is_empty());
        let coverage = compute(&inputs(&segments, &[], t, t + 5 * M, t + 5 * M));
        assert!(coverage.gaps.is_empty());
        assert_eq!(coverage.days[0].percent, Some(100.0));
    }

    #[test]
    fn a_fifteen_second_gap_is_a_gap() {
        let t = MONDAY;
        let segments = [closed(t, t + M), closed(t + M + 15 * S, t + 2 * M)];
        assert_eq!(
            gaps_of(&segments, t, t + 2 * M),
            vec![(t + M, t + M + 15 * S)]
        );
    }

    #[test]
    fn overlapping_and_unordered_segments_never_exceed_full_coverage() {
        let t = MONDAY;
        let segments = [
            closed(t + 30 * M, t + 60 * M),
            closed(t, t + 40 * M),
            closed(t + 10 * M, t + 20 * M),
            closed(t + 55 * M, t + 60 * M),
        ];
        assert_eq!(
            merge_bridged(&segments, t + H, 60 * S, ROLLOVER_THRESHOLD_MS),
            vec![(t, t + 60 * M)]
        );
        let coverage = compute(&inputs(&segments, &[], t, t + H, t + H));
        assert!(coverage.gaps.is_empty());
        let day = &coverage.days[0];
        assert_eq!(day.recorded_ms, H);
        assert_eq!(day.expected_ms, H);
        assert_eq!(day.percent, Some(100.0));
    }

    #[test]
    fn the_edges_of_the_range_count_as_gaps() {
        let t = MONDAY;
        let segments = [closed(t + 10 * M, t + 20 * M)];
        assert_eq!(
            gaps_of(&segments, t, t + 30 * M),
            vec![(t, t + 10 * M), (t + 20 * M, t + 30 * M)]
        );
        // Edges shorter than the threshold are not gaps.
        let segments = [closed(t + 5 * S, t + 30 * M - 5 * S)];
        assert!(gaps_of(&segments, t, t + 30 * M).is_empty());
        // No segments at all: one gap over the whole range.
        assert_eq!(gaps_of(&[], t, t + H), vec![(t, t + H)]);
    }

    #[test]
    fn the_newest_open_segment_runs_to_now_and_an_older_one_is_capped() {
        let t = MONDAY;
        let segments = [
            Span {
                start_ms: t,
                end_ms: None,
            },
            closed(t + 30 * M, t + 40 * M),
            Span {
                start_ms: t + 40 * M,
                end_ms: None,
            },
        ];
        let merged = merge_bridged(&segments, t + 50 * M, 60 * S, ROLLOVER_THRESHOLD_MS);
        assert_eq!(merged, vec![(t, t + M), (t + 30 * M, t + 50 * M)]);
        let coverage = compute(&inputs(&segments, &[], t, t + 2 * H, t + 50 * M));
        let gaps: Vec<_> = coverage
            .gaps
            .iter()
            .map(|g| (g.start_ms, g.end_ms))
            .collect();
        assert_eq!(gaps, vec![(t + M, t + 30 * M)], "nothing after now");
        // No duration known: the default.
        let merged = merge_bridged(&segments[..2], t + 50 * M, 0, ROLLOVER_THRESHOLD_MS);
        assert_eq!(merged[0], (t, t + DEFAULT_MAX_SEGMENT_MS));
    }

    #[test]
    fn nothing_after_now_and_nothing_for_a_future_range() {
        let t = MONDAY;
        let coverage = compute(&inputs(&[], &[], t + H, t + 2 * H, t));
        assert!(coverage.gaps.is_empty());
        assert!(coverage.days.is_empty());
    }

    // ------------------------------------------------------------------
    // Causes
    // ------------------------------------------------------------------

    fn cause_of(events: &[CauseEvent]) -> (GapCause, Vec<GapCause>, Option<String>) {
        let t = MONDAY;
        let segments = [closed(t, t + 10 * M), closed(t + 20 * M, t + 30 * M)];
        let coverage = compute(&inputs(&segments, events, t, t + 30 * M, t + H));
        assert_eq!(coverage.gaps.len(), 1);
        let gap = &coverage.gaps[0];
        assert_eq!((gap.start_ms, gap.end_ms), (t + 10 * M, t + 20 * M));
        (gap.cause, gap.also.clone(), gap.detail.clone())
    }

    #[test]
    fn a_camera_offline_event_explains_the_gap_only_for_its_camera() {
        let t = MONDAY;
        let offline = event(
            EventKind::CameraOffline,
            Some("cam-1"),
            t + 9 * M,
            Some(t + 21 * M),
        );
        assert_eq!(cause_of(&[offline.clone()]).0, GapCause::CameraOffline);
        let other = CauseEvent {
            camera_id: Some("cam-2".into()),
            ..offline
        };
        assert_eq!(cause_of(&[other]).0, GapCause::Unknown);
    }

    #[test]
    fn a_missing_drive_explains_the_gap_for_every_camera() {
        let t = MONDAY;
        let missing = event(
            EventKind::StorageMissing,
            None,
            t + 12 * M,
            Some(t + 15 * M),
        );
        assert_eq!(cause_of(&[missing]).0, GapCause::DriveMissing);
    }

    #[test]
    fn failed_recordings_and_a_failing_index_explain_the_gap() {
        let t = MONDAY;
        let failed = event(
            EventKind::RecordingFailed,
            Some("cam-1"),
            t + 11 * M,
            Some(t + 12 * M),
        );
        assert_eq!(cause_of(&[failed.clone()]).0, GapCause::RecordingFailed);
        let elsewhere = CauseEvent {
            camera_id: Some("cam-2".into()),
            ..failed
        };
        assert_eq!(cause_of(&[elsewhere]).0, GapCause::Unknown);
        let index = event(EventKind::IndexFailed, None, t + 5 * M, Some(t + 11 * M));
        assert_eq!(cause_of(&[index]).0, GapCause::RecordingFailed);
    }

    #[test]
    fn an_unclean_start_after_the_gap_is_a_stopped_unexpectedly() {
        let t = MONDAY;
        let note = format!("NeuroWatch 1.0; {}", crate::run_marker::UNCLEAN_NOTE);
        assert_eq!(
            cause_of(&[started(t + 19 * M, &note)]).0,
            GapCause::StoppedUnexpectedly
        );
        // The supervisor's wording, as older history has it.
        let supervised = format!(
            "NeuroWatch 1.0; {}: exit status 139",
            crate::supervise::UNEXPECTED_STOP_PHRASE
        );
        assert_eq!(
            cause_of(&[started(t + 20 * M, &supervised)]).0,
            GapCause::StoppedUnexpectedly
        );
        // A start just after the gap ended still explains it.
        assert_eq!(
            cause_of(&[started(t + 20 * M + 4 * S, &note)]).0,
            GapCause::StoppedUnexpectedly
        );
        // One long after does not.
        assert_eq!(cause_of(&[started(t + 25 * M, &note)]).0, GapCause::Unknown);
        // Nor one before the gap.
        assert_eq!(cause_of(&[started(t + 5 * M, &note)]).0, GapCause::Unknown);
    }

    #[test]
    fn a_clean_start_after_the_gap_is_a_stopped_recorder() {
        let t = MONDAY;
        let (cause, also, detail) = cause_of(&[started(t + 19 * M, "NeuroWatch 1.0")]);
        assert_eq!(
            (cause, also, detail),
            (GapCause::RecorderStopped, vec![], None)
        );
        let restarted = format!(
            "NeuroWatch 1.0; {}: memory",
            crate::events::health::SELF_RESTART_PHRASE
        );
        let (cause, _, detail) = cause_of(&[started(t + 19 * M, &restarted)]);
        assert_eq!(cause, GapCause::RecorderStopped);
        assert_eq!(detail.as_deref(), Some(SELF_RESTART_DETAIL));
    }

    #[test]
    fn startup_detail_wording_is_recognised() {
        assert!(startup_was_unclean(Some(crate::run_marker::UNCLEAN_NOTE)));
        assert!(startup_was_unclean(Some(
            "NeuroWatch 0.2.4; started again after the backend stopped unexpectedly: signal 9"
        )));
        assert!(!startup_was_unclean(Some("NeuroWatch 0.2.4")));
        assert!(!startup_was_unclean(None));
    }

    #[test]
    fn the_schedule_explains_gaps_outside_continuous_hours() {
        let t = MONDAY;
        // Off 00:00-06:00 every day, events-only 06:00-07:00.
        let mut grid = vec![RecordingMode::Continuous; WEEK_MINUTES];
        for day in 0..7 {
            for minute in 0..360 {
                grid[day * DAY_MINUTES + minute] = RecordingMode::Off;
            }
            for minute in 360..420 {
                grid[day * DAY_MINUTES + minute] = RecordingMode::Events;
            }
        }
        let segments = [closed(t + 7 * H, t + 8 * H)];
        let mut input = inputs(&segments, &[], t, t + 8 * H, t + 8 * H);
        input.schedule.weekly = Some(&grid);
        let coverage = compute(&input);
        assert_eq!(coverage.gaps.len(), 1);
        assert_eq!(coverage.gaps[0].cause, GapCause::ScheduleOff);
        let day = &coverage.days[0];
        assert_eq!(day.elapsed_ms, 8 * H);
        assert_eq!(day.expected_ms, H, "only 07:00-08:00 was to be recorded");
        assert_eq!(day.recorded_ms, H);
        assert_eq!(day.percent, Some(100.0));

        // A gap mostly inside scheduled hours is not the schedule's.
        let segments = [closed(t + 5 * H, t + 5 * H + M)];
        let mut input = inputs(&segments, &[], t + 5 * H, t + 9 * H, t + 9 * H);
        input.schedule.weekly = Some(&grid);
        let coverage = compute(&input);
        assert_eq!(coverage.gaps[0].cause, GapCause::Unknown);

        // A camera that does not record locally: every gap, nothing expected.
        let mut input = inputs(&[], &[], t, t + H, t + H);
        input.schedule.enabled = false;
        let coverage = compute(&input);
        assert_eq!(coverage.gaps[0].cause, GapCause::ScheduleOff);
        assert_eq!(coverage.days[0].expected_ms, 0);
        assert_eq!(coverage.days[0].percent, None);

        // Events only all week: also explained.
        let events_only = vec![RecordingMode::Events; WEEK_MINUTES];
        let mut input = inputs(&[], &[], t, t + H, t + H);
        input.schedule.weekly = Some(&events_only);
        assert_eq!(compute(&input).gaps[0].cause, GapCause::ScheduleOff);
    }

    #[test]
    fn a_gap_with_no_known_reason_is_not_recorded() {
        assert_eq!(cause_of(&[]), (GapCause::Unknown, vec![], None));
    }

    #[test]
    fn causes_follow_their_priority_and_list_the_others() {
        let t = MONDAY;
        let note = format!("NeuroWatch 1.0; {}", crate::run_marker::UNCLEAN_NOTE);
        let events = [
            started(t + 19 * M, &note),
            event(
                EventKind::CameraOffline,
                Some("cam-1"),
                t + 10 * M,
                Some(t + 20 * M),
            ),
        ];
        let (cause, also, _) = cause_of(&events);
        assert_eq!(cause, GapCause::CameraOffline);
        assert_eq!(also, vec![GapCause::StoppedUnexpectedly]);
    }

    #[test]
    fn an_event_still_open_runs_to_now() {
        let t = MONDAY;
        let open = event(EventKind::CameraOffline, Some("cam-1"), t + 2 * M, None);
        assert_eq!(cause_of(&[open]).0, GapCause::CameraOffline);
        // One that ended before the gap does not.
        let ended = event(
            EventKind::CameraOffline,
            Some("cam-1"),
            t + 2 * M,
            Some(t + 3 * M),
        );
        assert_eq!(cause_of(&[ended]).0, GapCause::Unknown);
    }

    #[test]
    fn a_short_trouble_does_not_explain_hours_without_recordings() {
        let t = MONDAY;
        let segments = [closed(t, t + 10 * M), closed(t + 10 * H, t + 11 * H)];
        let cause = |event: CauseEvent| {
            let events = [event];
            let coverage = compute(&inputs(&segments, &events, t, t + 11 * H, t + 12 * H));
            coverage.gaps[0].cause
        };
        let offline = |from: i64, to: i64| {
            event(
                EventKind::CameraOffline,
                Some("cam-1"),
                t + from,
                Some(t + to),
            )
        };
        assert_eq!(cause(offline(5 * H, 5 * H + M)), GapCause::Unknown);
        assert_eq!(cause(offline(2 * H, 9 * H)), GapCause::CameraOffline);
        // Going on when the recordings stopped: the reason, however short.
        assert_eq!(cause(offline(9 * M, 12 * M)), GapCause::CameraOffline);
        // Restarted soon after the recordings stopped: nine hours more
        // without any are not its doing. Started again at their end: they are.
        assert_eq!(
            cause(started(t + 40 * M, "NeuroWatch 1.0")),
            GapCause::Unknown
        );
        assert_eq!(
            cause(started(t + 10 * H - M, "NeuroWatch 1.0")),
            GapCause::RecorderStopped
        );
    }

    #[test]
    fn recordings_no_longer_kept_are_not_counted_as_missed() {
        // Recorded from Tuesday noon; Monday's recordings were deleted, or
        // the camera was added then.
        let from = MONDAY + 36 * H;
        let segments = [closed(from, MONDAY + 48 * H)];
        let mut input = inputs(&segments, &[], MONDAY, MONDAY + 48 * H, MONDAY + 60 * H);
        input.oldest_kept_ms = Some(from);
        let coverage = compute(&input);
        assert_eq!(coverage.gaps.len(), 1);
        let gap = &coverage.gaps[0];
        assert_eq!((gap.start_ms, gap.end_ms), (MONDAY, from));
        assert_eq!(gap.cause, GapCause::NotKept);
        assert_eq!(coverage.days[0].percent, None, "nothing to judge");
        assert_eq!(coverage.days[1].percent, Some(100.0));
        assert_eq!(coverage.days[1].expected_ms, 12 * H);
        // A range wholly before it.
        let mut input = inputs(&[], &[], MONDAY, MONDAY + 24 * H, MONDAY + 60 * H);
        input.oldest_kept_ms = Some(from);
        let coverage = compute(&input);
        assert_eq!(coverage.gaps[0].cause, GapCause::NotKept);
        assert_eq!(coverage.days[0].percent, None);
    }

    #[test]
    fn the_schedule_is_not_applied_to_the_time_before_it_changed() {
        // Turned to "off" on Tuesday; Monday has a gap and recordings.
        let segments = [closed(MONDAY, MONDAY + 12 * H)];
        let off = vec![RecordingMode::Off; WEEK_MINUTES];
        let mut input = inputs(&segments, &[], MONDAY, MONDAY + 48 * H, MONDAY + 72 * H);
        input.schedule.weekly = Some(&off);
        input.schedule.since_ms = MONDAY + 24 * H;
        let coverage = compute(&input);
        assert_eq!(coverage.gaps[0].cause, GapCause::Unknown);
        assert_eq!(coverage.days[0].percent, None);
        // Turned on on Tuesday: Monday is no 0 %.
        let mut input = inputs(&[], &[], MONDAY, MONDAY + 24 * H, MONDAY + 72 * H);
        input.schedule.since_ms = MONDAY + 24 * H;
        assert_eq!(compute(&input).days[0].percent, None);
    }

    #[test]
    fn the_file_being_recorded_is_no_gap_until_something_says_so() {
        let t = MONDAY;
        let segments = [closed(t, t + 30 * M)];
        let now = t + 31 * M + 30 * S;
        let coverage = compute(&inputs(&segments, &[], t, t + H, now));
        assert!(coverage.gaps.is_empty(), "{:?}", coverage.gaps);
        assert_eq!(coverage.days[0].percent, Some(100.0));
        // Longer than a file and the index's lag, or explained: a gap.
        let late = compute(&inputs(&segments, &[], t, t + H, t + 33 * M));
        assert_eq!(late.gaps.len(), 1);
        let offline = [event(
            EventKind::CameraOffline,
            Some("cam-1"),
            t + 30 * M,
            None,
        )];
        let down = compute(&inputs(&segments, &offline, t, t + H, now));
        assert_eq!(down.gaps[0].cause, GapCause::CameraOffline);
        // A camera the camera limit stopped says so.
        let mut input = inputs(&segments, &[], t, t + H, now);
        input.over_limit = true;
        assert_eq!(
            compute(&input).gaps[0].detail.as_deref(),
            Some(OVER_LIMIT_DETAIL)
        );
    }

    // ------------------------------------------------------------------
    // Days
    // ------------------------------------------------------------------

    #[test]
    fn days_follow_the_local_offset() {
        let plus_two = |_: i64| 7_200;
        let t = MONDAY + 12 * H;
        assert_eq!(
            local_day_bounds(t, &plus_two),
            (MONDAY - 2 * H, MONDAY + 22 * H)
        );
        assert_eq!(local_day_bounds(t, &utc), (MONDAY, MONDAY + 24 * H));
    }

    /// +1 h until `switch`, +2 h from it (or the other way round).
    fn switching(switch_ms: i64, before: i32, after: i32) -> impl Fn(i64) -> i32 {
        move |unix_s| {
            if unix_s * 1000 < switch_ms {
                before
            } else {
                after
            }
        }
    }

    #[test]
    fn a_day_the_clocks_change_lasts_23_or_25_hours() {
        // Clocks go forward at 02:00 local (+1 h) on Monday.
        let forward = switching(MONDAY + H, 3_600, 7_200);
        let (start, end) = local_day_bounds(MONDAY + 12 * H, &forward);
        assert_eq!(start, MONDAY - H);
        assert_eq!(end - start, 23 * H);
        // Clocks go back at 03:00 local (+2 h) on Monday.
        let back = switching(MONDAY + H, 7_200, 3_600);
        let (start, end) = local_day_bounds(MONDAY + 12 * H, &back);
        assert_eq!(start, MONDAY - 2 * H);
        assert_eq!(end - start, 25 * H);

        let segments = [closed(MONDAY - 2 * H, MONDAY + 23 * H)];
        let mut input = inputs(
            &segments,
            &[],
            MONDAY - 2 * H,
            MONDAY + 23 * H,
            MONDAY + 30 * H,
        );
        input.offset_s = &back;
        let coverage = compute(&input);
        assert_eq!(coverage.days.len(), 1);
        assert_eq!(coverage.days[0].elapsed_ms, 25 * H);
        assert_eq!(coverage.days[0].percent, Some(100.0));
    }

    #[test]
    fn coverage_spans_several_days() {
        // Monday fully recorded, Tuesday half, Wednesday (today) until noon
        // with its first six hours recorded.
        let segments = [
            closed(MONDAY, MONDAY + 24 * H),
            closed(MONDAY + 24 * H, MONDAY + 36 * H),
            closed(MONDAY + 48 * H, MONDAY + 54 * H),
        ];
        let now = MONDAY + 60 * H;
        let coverage = compute(&inputs(&segments, &[], MONDAY, MONDAY + 72 * H, now));
        assert!(coverage.complete);
        let percents: Vec<_> = coverage.days.iter().map(|d| d.percent).collect();
        assert_eq!(percents, vec![Some(100.0), Some(50.0), Some(50.0)]);
        let today = &coverage.days[2];
        assert_eq!(today.elapsed_ms, 12 * H, "future hours are not counted");
        assert_eq!(today.causes.get(&GapCause::Unknown), Some(&(6 * H)));
        let tuesday = &coverage.days[1];
        assert_eq!(tuesday.causes.get(&GapCause::Unknown), Some(&(12 * H)));
    }

    #[test]
    fn no_segments_is_no_coverage() {
        let coverage = compute(&inputs(&[], &[], MONDAY, MONDAY + 48 * H, MONDAY + 48 * H));
        assert_eq!(coverage.days.len(), 2);
        for day in &coverage.days {
            assert_eq!(day.recorded_ms, 0);
            assert_eq!(day.percent, Some(0.0));
        }
        // Even a range shorter than the threshold.
        let short = compute(&inputs(&[], &[], MONDAY, MONDAY + 5 * S, MONDAY + H));
        assert!(short.gaps.is_empty());
        assert_eq!(short.days[0].percent, Some(0.0));
    }

    #[test]
    fn limits_mark_the_result_incomplete() {
        // One segment a minute for over five thousand minutes, each 30 s
        // apart: more gaps than returned.
        let segments: Vec<Span> = (0..(MAX_GAPS as i64 + 10))
            .map(|i| closed(MONDAY + i * M, MONDAY + i * M + 30 * S))
            .collect();
        let end = MONDAY + (MAX_GAPS as i64 + 10) * M;
        let coverage = compute(&inputs(&segments, &[], MONDAY, end, end));
        assert_eq!(coverage.gaps.len(), MAX_GAPS);
        assert!(!coverage.complete);
        // Day totals still count every gap.
        let unrecorded: i64 = coverage
            .days
            .iter()
            .map(|d| d.causes.values().sum::<i64>())
            .sum();
        // (After the last one, the next is being recorded: no gap yet.)
        assert_eq!(unrecorded, (MAX_GAPS as i64 + 9) * 30 * S);

        let long = compute(&inputs(
            &[],
            &[],
            MONDAY,
            MONDAY + (MAX_DAYS as i64 + 5) * 24 * H,
            MONDAY + (MAX_DAYS as i64 + 5) * 24 * H,
        ));
        assert_eq!(long.days.len(), MAX_DAYS);
        assert!(!long.complete);
    }
}
