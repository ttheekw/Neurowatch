//! Schedules against recordings: which stretches of the period a camera was
//! meant to record continuously, which of them it recorded, and the gaps.
//!
//! The period is cut into minutes on the recorder's local calendar (the same
//! weekday and minute of the day `recording::policy` decides by, read through
//! `crate::local_time`, so a DST change shortens or lengthens the day exactly
//! as it did for the recorder). Each minute takes the camera's mode from its
//! weekly schedule. Recordings closer than [`ROTATION_TOLERANCE_MS`] are one
//! (segment files rotate back to back); gaps shorter than [`MIN_GAP_MS`] are
//! not reported.
//!
//! Pure: no clock, no database, no files.

use nw_core::camera::{RecordingMode, ScheduleRule};

use super::{ScheduleKind, Verdict};

/// Recordings this close together count as one: a few seconds between one
/// segment file's end and the next one's start are a file rotation, not a gap.
pub const ROTATION_TOLERANCE_MS: i64 = 5_000;
/// Gaps shorter than this are not reported: a recording that starts when a
/// schedule turns it on takes a few seconds to write its first picture.
pub const MIN_GAP_MS: i64 = 30_000;
/// The longest period cut into minutes (three days; a check looks at one).
const MAX_SLOTS: usize = 3 * 1440;
const MINUTES_PER_DAY: usize = 1440;

/// `[start, end)` in milliseconds since the epoch.
pub type Span = (i64, i64);

/// One minute of the period: where it starts and ends, and the recorder's
/// local weekday (Monday = 0) and minute of the day then.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Slot {
    pub start_ms: i64,
    pub end_ms: i64,
    pub local: Option<(u8, usize)>,
}

/// The period `[start_ms, end_ms)` in minutes (the first and last may be
/// shorter), each with its local calendar from `calendar` (seconds since the
/// epoch → weekday and minute; `crate::local_time::calendar_at`).
pub fn calendar_slots(
    start_ms: i64,
    end_ms: i64,
    calendar: impl Fn(i64) -> Option<(u8, usize)>,
) -> Vec<Slot> {
    let mut slots = Vec::new();
    let mut at = start_ms;
    while at < end_ms && slots.len() < MAX_SLOTS {
        let next_minute = (at.div_euclid(60_000) + 1).saturating_mul(60_000);
        let end = next_minute.min(end_ms);
        slots.push(Slot {
            start_ms: at,
            end_ms: end,
            local: calendar(at.div_euclid(1000)),
        });
        at = end;
    }
    slots
}

/// What a camera was set to record, as spans of the period.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CameraPlan {
    /// Continuous recording.
    pub continuous: Vec<Span>,
    /// Recording around events only.
    pub events: Vec<Span>,
}

/// A camera's plan over `slots`: nothing when its recording is off
/// (`recording_on` false: neither its own recording nor "record all
/// cameras"), else its mode in each minute (`default` where no weekly rule
/// covers it; a schedule that does not validate counts as `default`, as the
/// recorder applies it).
pub fn plan(
    recording_on: bool,
    default: RecordingMode,
    rules: &[ScheduleRule],
    slots: &[Slot],
) -> CameraPlan {
    let mut plan = CameraPlan::default();
    if !recording_on {
        return plan;
    }
    let grid = if rules.is_empty() {
        None
    } else {
        crate::recording::policy::weekly_modes(default, rules).ok()
    };
    for slot in slots {
        let mode = match (slot.local, &grid) {
            (Some((day, minute)), Some(grid)) => grid
                .get(usize::from(day) * MINUTES_PER_DAY + minute)
                .copied()
                .unwrap_or(default),
            _ => default,
        };
        let spans = match mode {
            RecordingMode::Continuous => &mut plan.continuous,
            RecordingMode::Events => &mut plan.events,
            RecordingMode::Off => continue,
        };
        match spans.last_mut() {
            Some(last) if last.1 == slot.start_ms => last.1 = slot.end_ms,
            _ => spans.push((slot.start_ms, slot.end_ms)),
        }
    }
    plan
}

/// Total length of `spans`.
pub fn total_ms(spans: &[Span]) -> i64 {
    spans.iter().map(|(start, end)| (end - start).max(0)).sum()
}

/// `spans` sorted and joined where they overlap or are at most
/// `tolerance_ms` apart. Backwards spans are dropped.
pub fn merge(mut spans: Vec<Span>, tolerance_ms: i64) -> Vec<Span> {
    spans.retain(|(start, end)| end >= start);
    spans.sort_unstable();
    let mut merged: Vec<Span> = Vec::with_capacity(spans.len());
    for (start, end) in spans {
        match merged.last_mut() {
            Some(last) if start <= last.1.saturating_add(tolerance_ms) => {
                last.1 = last.1.max(end);
            }
            _ => merged.push((start, end)),
        }
    }
    merged
}

/// The parts of `wanted` that `have` does not cover (both sorted and
/// non-overlapping, as [`merge`] leaves them).
pub fn uncovered(wanted: &[Span], have: &[Span]) -> Vec<Span> {
    let mut out = Vec::new();
    let mut next = 0;
    for &(start, end) in wanted {
        let mut at = start;
        while let Some(&(have_start, have_end)) = have.get(next) {
            if have_end <= at {
                next += 1;
                continue;
            }
            if have_start >= end {
                break;
            }
            if have_start > at {
                out.push((at, have_start));
            }
            at = at.max(have_end);
            if at >= end {
                break;
            }
            next += 1;
        }
        if at < end {
            out.push((at, end));
        }
    }
    out
}

/// `spans` from `since` on.
fn from(spans: &[Span], since: i64) -> Vec<Span> {
    spans
        .iter()
        .filter(|(_, end)| *end > since)
        .map(|&(start, end)| (start.max(since), end))
        .collect()
}

/// One camera, assessed.
#[derive(Debug, Clone, PartialEq)]
pub struct Assessment {
    pub schedule: ScheduleKind,
    pub verdict: Verdict,
    pub scheduled_ms: i64,
    pub recorded_ms: i64,
    /// 0–100, one decimal.
    pub coverage_pct: f64,
    /// Reported gaps (at least [`MIN_GAP_MS`] long).
    pub gaps: Vec<Span>,
    /// Continuous recording was checked from here (the camera's oldest
    /// recording kept), not from the period's start.
    pub checked_from: Option<i64>,
}

/// What a camera's `plan` over `period` was, against its `recordings`
/// (start and end of each segment in or around the period). `oldest_kept`:
/// the start of the camera's oldest recording in the index; before it the
/// camera was not there yet, or its recordings were already cleaned up, so
/// continuous recording is checked from then. `None`: it has none at all.
pub fn assess(
    plan: &CameraPlan,
    period: Span,
    recordings: &[Span],
    oldest_kept: Option<i64>,
) -> Assessment {
    let period_ms = (period.1 - period.0).max(0);
    let continuous_ms = total_ms(&plan.continuous);
    let schedule = if continuous_ms > 0 {
        if continuous_ms >= period_ms {
            ScheduleKind::Continuous
        } else {
            ScheduleKind::Scheduled
        }
    } else if !plan.events.is_empty() {
        ScheduleKind::EventOnly
    } else {
        ScheduleKind::Off
    };
    let not_held = |verdict| Assessment {
        schedule,
        verdict,
        scheduled_ms: 0,
        recorded_ms: 0,
        coverage_pct: 100.0,
        gaps: Vec::new(),
        checked_from: None,
    };
    match schedule {
        ScheduleKind::EventOnly => return not_held(Verdict::EventOnly),
        ScheduleKind::Off => return not_held(Verdict::NotScheduled),
        ScheduleKind::Continuous | ScheduleKind::Scheduled => {}
    }
    let checked_from = oldest_kept.filter(|since| *since > period.0);
    let wanted = match checked_from {
        Some(since) => from(&plan.continuous, since),
        None => plan.continuous.clone(),
    };
    let scheduled_ms = total_ms(&wanted);
    if scheduled_ms == 0 {
        // Its first recording came after the hours it was meant to record.
        return Assessment {
            checked_from,
            ..not_held(Verdict::NotScheduled)
        };
    }
    let recorded = merge(recordings.to_vec(), ROTATION_TOLERANCE_MS);
    let missing = uncovered(&wanted, &recorded);
    let recorded_ms = scheduled_ms - total_ms(&missing);
    let gaps: Vec<Span> = missing
        .into_iter()
        .filter(|(start, end)| end - start >= MIN_GAP_MS)
        .collect();
    let verdict = if recorded_ms <= 0 {
        Verdict::NoFootage
    } else if gaps.is_empty() {
        Verdict::Full
    } else {
        Verdict::Gaps
    };
    let pct = (recorded_ms.max(0) as f64 * 1000.0 / scheduled_ms as f64).round() / 10.0;
    Assessment {
        schedule,
        verdict,
        scheduled_ms,
        recorded_ms: recorded_ms.max(0),
        coverage_pct: pct,
        gaps,
        checked_from,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use time::format_description::well_known::Rfc3339;

    const MIN: i64 = 60_000;
    const HOUR: i64 = 60 * MIN;

    fn ms(utc: &str) -> i64 {
        (time::OffsetDateTime::parse(utc, &Rfc3339)
            .unwrap()
            .unix_timestamp_nanos()
            / 1_000_000) as i64
    }

    /// The calendar in UTC: tests that are not about time zones.
    fn utc_calendar(unix_s: i64) -> Option<(u8, usize)> {
        let at = time::OffsetDateTime::from_unix_timestamp(unix_s).ok()?;
        Some((
            at.weekday().number_days_from_monday(),
            usize::from(at.hour()) * 60 + usize::from(at.minute()),
        ))
    }

    /// Back-to-back segments of `length` over `[start, end)`, each ending
    /// `hole` before the next starts.
    fn segments(start: i64, end: i64, length: i64, hole: i64) -> Vec<Span> {
        let mut out = Vec::new();
        let mut at = start;
        while at < end {
            out.push((at, (at + length - hole).min(end)));
            at += length;
        }
        out
    }

    /// Thursday 2026-12-24, UTC.
    fn day() -> Span {
        (ms("2026-12-24T00:00:00Z"), ms("2026-12-25T00:00:00Z"))
    }

    fn continuous_plan(period: Span) -> CameraPlan {
        let slots = calendar_slots(period.0, period.1, utc_calendar);
        plan(true, RecordingMode::Continuous, &[], &slots)
    }

    #[test]
    fn a_camera_recording_all_day_recorded_fully() {
        let period = day();
        let plan = continuous_plan(period);
        assert_eq!(plan.continuous, vec![period]);
        // Segments from before midnight to after the next one.
        let recordings = segments(period.0 - 5 * MIN, period.1 + 5 * MIN, MIN, 0);
        let assessed = assess(&plan, period, &recordings, Some(period.0 - 30 * 86_400_000));
        assert_eq!(assessed.schedule, ScheduleKind::Continuous);
        assert_eq!(assessed.verdict, Verdict::Full);
        assert_eq!(assessed.scheduled_ms, 24 * HOUR);
        assert_eq!(assessed.recorded_ms, 24 * HOUR);
        assert_eq!(assessed.coverage_pct, 100.0);
        assert!(assessed.gaps.is_empty());
        assert_eq!(assessed.checked_from, None);
    }

    #[test]
    fn segment_rotation_is_never_a_gap() {
        let period = day();
        // Each minute's file ends 3 s before the next starts (a rotation),
        // and some arrive out of order and overlap.
        let mut recordings = segments(period.0, period.1, MIN, 3_000);
        recordings.reverse();
        recordings.push((period.0 + 10 * MIN - 500, period.0 + 11 * MIN + 500));
        let assessed = assess(&continuous_plan(period), period, &recordings, None);
        assert_eq!(assessed.verdict, Verdict::Full, "{:?}", assessed.gaps);
        assert!(assessed.gaps.is_empty());
        // A hole a little over the tolerance is real, but too short to list.
        let mut holed = segments(period.0, period.1, MIN, 0);
        holed[100].1 -= ROTATION_TOLERANCE_MS + 2_000;
        let assessed = assess(&continuous_plan(period), period, &holed, None);
        assert_eq!(assessed.verdict, Verdict::Full);
        assert_eq!(
            assessed.recorded_ms,
            24 * HOUR - ROTATION_TOLERANCE_MS - 2_000
        );
        assert!(assessed.coverage_pct > 99.9 && assessed.coverage_pct <= 100.0);
    }

    #[test]
    fn gaps_are_reported_with_their_exact_times() {
        let period = day();
        let gap_a = (ms("2026-12-24T03:11:00Z"), ms("2026-12-24T03:40:00Z"));
        let gap_b = (ms("2026-12-24T14:02:00Z"), ms("2026-12-24T14:09:00Z"));
        let recordings: Vec<Span> = segments(period.0, period.1, MIN, 0)
            .into_iter()
            .filter(|(start, _)| {
                !(gap_a.0..gap_a.1).contains(start) && !(gap_b.0..gap_b.1).contains(start)
            })
            .collect();
        let assessed = assess(&continuous_plan(period), period, &recordings, None);
        assert_eq!(assessed.verdict, Verdict::Gaps);
        assert_eq!(assessed.gaps, vec![gap_a, gap_b]);
        assert_eq!(assessed.recorded_ms, 24 * HOUR - 36 * MIN);
        assert_eq!(assessed.coverage_pct, 97.5);
    }

    #[test]
    fn nothing_recorded_is_no_footage() {
        let period = day();
        let assessed = assess(&continuous_plan(period), period, &[], None);
        assert_eq!(assessed.verdict, Verdict::NoFootage);
        assert_eq!(assessed.recorded_ms, 0);
        assert_eq!(assessed.coverage_pct, 0.0);
        assert_eq!(assessed.gaps, vec![period]);
        // Recordings outside the period do not count.
        let outside = vec![(period.0 - HOUR, period.0), (period.1, period.1 + HOUR)];
        let assessed = assess(&continuous_plan(period), period, &outside, None);
        assert_eq!(assessed.verdict, Verdict::NoFootage);
    }

    #[test]
    fn a_partial_day_schedule_is_held_to_its_hours_only() {
        let period = day();
        // Thursday is day 3: continuous 08:00–18:00, off otherwise.
        let rules = [ScheduleRule {
            days: vec![3],
            start: "08:00".into(),
            end: "18:00".into(),
            mode: RecordingMode::Continuous,
        }];
        let slots = calendar_slots(period.0, period.1, utc_calendar);
        let plan = plan(true, RecordingMode::Off, &rules, &slots);
        let hours = (ms("2026-12-24T08:00:00Z"), ms("2026-12-24T18:00:00Z"));
        assert_eq!(plan.continuous, vec![hours]);
        let recordings = segments(hours.0 - 2_000, hours.1 + 1_000, MIN, 0);
        let assessed = assess(&plan, period, &recordings, None);
        assert_eq!(assessed.schedule, ScheduleKind::Scheduled);
        assert_eq!(assessed.verdict, Verdict::Full);
        assert_eq!(assessed.scheduled_ms, 10 * HOUR);
        // Nothing recorded off-hours is fine; missing the evening is not.
        let short = segments(hours.0, hours.1 - HOUR, MIN, 0);
        let assessed = assess(&plan, period, &short, None);
        assert_eq!(assessed.verdict, Verdict::Gaps);
        assert_eq!(assessed.gaps, vec![(hours.1 - HOUR, hours.1)]);
        // Events in the evening after continuous days: both kinds of hours.
        let rules = [ScheduleRule {
            days: vec![3],
            start: "18:00".into(),
            end: "23:00".into(),
            mode: RecordingMode::Events,
        }];
        let mixed = super::plan(true, RecordingMode::Continuous, &rules, &slots);
        assert_eq!(mixed.events.len(), 1);
        assert_eq!(total_ms(&mixed.continuous), 19 * HOUR);
    }

    #[test]
    fn event_only_and_disabled_cameras_are_not_held_to_a_schedule() {
        let period = day();
        let slots = calendar_slots(period.0, period.1, utc_calendar);
        let events = plan(true, RecordingMode::Events, &[], &slots);
        let assessed = assess(&events, period, &[(period.0, period.0 + MIN)], None);
        assert_eq!(assessed.schedule, ScheduleKind::EventOnly);
        assert_eq!(assessed.verdict, Verdict::EventOnly);
        assert!(assessed.gaps.is_empty());
        assert_eq!(assessed.scheduled_ms, 0);
        // Recording turned off for the camera, whatever its mode.
        let off = plan(false, RecordingMode::Continuous, &[], &slots);
        assert_eq!(off, CameraPlan::default());
        let assessed = assess(&off, period, &[], None);
        assert_eq!(
            (assessed.schedule, assessed.verdict),
            (ScheduleKind::Off, Verdict::NotScheduled)
        );
        // Mode off.
        let assessed = assess(
            &plan(true, RecordingMode::Off, &[], &slots),
            period,
            &[],
            None,
        );
        assert_eq!(assessed.verdict, Verdict::NotScheduled);
    }

    #[test]
    fn a_segment_across_midnight_counts_for_both_days() {
        let period = day();
        let next = (period.1, period.1 + 24 * HOUR);
        let mut recordings = segments(period.0, period.1 - 2 * MIN, MIN, 0);
        // 23:58 → 00:02, one file.
        recordings.push((period.1 - 2 * MIN, period.1 + 2 * MIN));
        recordings.extend(segments(period.1 + 2 * MIN, next.1, MIN, 0));
        for span in [period, next] {
            let assessed = assess(&continuous_plan(span), span, &recordings, None);
            assert_eq!(assessed.verdict, Verdict::Full, "{span:?}");
            assert_eq!(assessed.recorded_ms, 24 * HOUR);
        }
    }

    #[test]
    fn a_camera_that_started_recording_during_the_period_is_checked_from_then() {
        let period = day();
        let first = ms("2026-12-24T13:30:00Z");
        let recordings = segments(first, period.1, MIN, 0);
        let assessed = assess(&continuous_plan(period), period, &recordings, Some(first));
        assert_eq!(assessed.verdict, Verdict::Full);
        assert_eq!(assessed.checked_from, Some(first));
        assert_eq!(assessed.scheduled_ms, period.1 - first);
        // Added after the period: nothing to hold it to.
        let later = assess(&continuous_plan(period), period, &[], Some(period.1 + HOUR));
        assert_eq!(later.verdict, Verdict::NotScheduled);
        // No recording at all, ever: no footage, from the period's start.
        let never = assess(&continuous_plan(period), period, &[], None);
        assert_eq!(never.verdict, Verdict::NoFootage);
        assert_eq!(never.scheduled_ms, 24 * HOUR);
    }

    /// The recorder's own calendar through a DST change: the day DST starts
    /// in New York has 23 hours, the day it ends 25, and a schedule follows
    /// the wall clock.
    #[test]
    fn days_with_a_dst_change_follow_the_recorders_time_zone() {
        let _zone = crate::local_time::testing::change_blocking();
        crate::local_time::set_zone(Some("America/New_York")).unwrap();
        let start_of = |y: i32, m: u8, d: u8| {
            let date =
                time::Date::from_calendar_date(y, time::Month::try_from(m).unwrap(), d).unwrap();
            (crate::local_time::start_of_day(date)
                .unwrap()
                .unix_timestamp_nanos()
                / 1_000_000) as i64
        };
        for ((from, to), hours) in [
            ((start_of(2026, 3, 8), start_of(2026, 3, 9)), 23),
            ((start_of(2026, 11, 1), start_of(2026, 11, 2)), 25),
        ] {
            let slots = calendar_slots(from, to, crate::local_time::calendar_at);
            let continuous = plan(true, RecordingMode::Continuous, &[], &slots);
            let recordings = segments(from, to, MIN, 1_000);
            let assessed = assess(&continuous, (from, to), &recordings, None);
            assert_eq!(assessed.scheduled_ms, hours * HOUR);
            assert_eq!(assessed.verdict, Verdict::Full);
            // Continuous 01:00–03:00 on that Sunday: one hour on the wall
            // clock is skipped in March and repeated in November.
            let rules = [ScheduleRule {
                days: vec![6],
                start: "01:00".into(),
                end: "03:00".into(),
                mode: RecordingMode::Continuous,
            }];
            let scheduled = plan(true, RecordingMode::Off, &rules, &slots);
            let expected = if hours == 23 { HOUR } else { 3 * HOUR };
            assert_eq!(total_ms(&scheduled.continuous), expected, "{hours} h day");
        }
    }

    #[test]
    fn slots_are_minutes_with_shorter_ends() {
        let slots = calendar_slots(30_000, 150_000, utc_calendar);
        let bounds: Vec<Span> = slots.iter().map(|s| (s.start_ms, s.end_ms)).collect();
        assert_eq!(
            bounds,
            vec![(30_000, 60_000), (60_000, 120_000), (120_000, 150_000)]
        );
        assert_eq!(slots[1].local, Some((3, 1)), "1970-01-01 was a Thursday");
        assert!(calendar_slots(10, 10, utc_calendar).is_empty());
        // Without a calendar a minute takes the camera's mode.
        let blind = calendar_slots(0, 120_000, |_| None);
        let rules = [ScheduleRule {
            days: vec![3],
            start: "00:00".into(),
            end: "00:00".into(),
            mode: RecordingMode::Off,
        }];
        let planned = plan(true, RecordingMode::Continuous, &rules, &blind);
        assert_eq!(planned.continuous, vec![(0, 120_000)]);
    }

    #[test]
    fn merging_and_uncovering_spans() {
        let spans = vec![(10, 20), (0, 5), (7, 9), (30, 40), (19, 25), (50, 40)];
        // Overlaps join; a backwards span is dropped.
        assert_eq!(
            merge(spans.clone(), 0),
            vec![(0, 5), (7, 9), (10, 25), (30, 40)]
        );
        // Breaks up to the tolerance join too (2 between 5 and 7, 1 before 10).
        assert_eq!(merge(spans, 2), vec![(0, 25), (30, 40)]);
        assert_eq!(
            uncovered(&[(0, 100), (200, 300)], &[(10, 20), (50, 250), (290, 400)]),
            vec![(0, 10), (20, 50), (250, 290)]
        );
        assert_eq!(uncovered(&[(0, 100)], &[]), vec![(0, 100)]);
        assert!(uncovered(&[(0, 100)], &[(-5, 105)]).is_empty());
        assert_eq!(total_ms(&[(0, 10), (20, 25)]), 15);
    }
}
