"""Recording coverage model: local gaps, tolerant parsing, tooltip and pill text."""

from __future__ import annotations

from neurowatch.models import coverage
from neurowatch.models.coverage import (
    CAUSE_LABELS,
    MAX_DAYS,
    MAX_GAPS,
    ROLLOVER_THRESHOLD_MS,
    DayCoverage,
    Gap,
    duration_text,
    gap_at,
    gap_tooltip,
    level,
    local_coverage,
    local_gaps,
    parse_coverage,
    percent_text,
    summary,
)

S = 1_000
M = 60 * S
H = 60 * M
DAY = 24 * H


def seg(start: int, end: int) -> dict:
    return {"start_ms": start, "end_ms": end}


def fixed_days(at_ms: int) -> tuple[int, int]:
    start = at_ms - at_ms % DAY
    return start, start + DAY


# ---------------------------------------------------------------------------
# Local gaps (the fallback while the backend has not said why)
# ---------------------------------------------------------------------------


def test_rollover_is_no_gap_and_the_threshold_is_one():
    segments = [seg(0, M), seg(M + 2 * S, 2 * M), seg(2 * M + 14_900, 3 * M)]
    assert local_gaps(segments, 0, 3 * M, now_ms=10 * H) == []
    segments = [seg(0, M), seg(M + ROLLOVER_THRESHOLD_MS, 2 * M)]
    assert local_gaps(segments, 0, 2 * M, now_ms=10 * H) == [Gap(M, M + ROLLOVER_THRESHOLD_MS)]


def test_edges_count_and_nothing_after_now_is_a_gap():
    segments = [seg(10 * M, 20 * M)]
    gaps = local_gaps(segments, 0, H, now_ms=30 * M)
    assert gaps == [Gap(0, 10 * M), Gap(20 * M, 30 * M)]
    assert all(gap.cause == "unknown" and gap.label == "Not recorded" for gap in gaps)
    # No segments at all: one gap; a range in the future: none.
    assert local_gaps([], 0, H, now_ms=H) == [Gap(0, H)]
    assert local_gaps([], 2 * H, 3 * H, now_ms=H) == []


def test_overlapping_unordered_and_malformed_segments():
    segments = [seg(30 * M, H), {"start_ms": "x"}, seg(0, 40 * M), seg(5, 5), {}]
    assert local_gaps(segments, 0, H, now_ms=H) == []


def test_local_gaps_are_capped():
    segments = [seg(i * M, i * M + 30 * S) for i in range(MAX_GAPS + 20)]
    end = (MAX_GAPS + 20) * M
    assert len(local_gaps(segments, 0, end, now_ms=end)) == MAX_GAPS


def test_local_coverage_measures_against_elapsed_time():
    segments = [seg(0, DAY), seg(DAY, DAY + 12 * H), seg(2 * DAY, 2 * DAY + 6 * H)]
    result = local_coverage(segments, 0, 3 * DAY, 2 * DAY + 12 * H, fixed_days)
    assert result.local
    assert [day.percent for day in result.days] == [100.0, 50.0, 50.0]
    assert result.days[2].elapsed_ms == 12 * H  # today counts its hours so far
    assert result.days[1].causes == {"unknown": 12 * H}
    assert result.percent() == (24 + 12 + 6) / (24 + 24 + 12) * 100
    # No segments: 0 %.
    empty = local_coverage([], 0, DAY, DAY, fixed_days)
    assert [day.percent for day in empty.days] == [0.0]


# ---------------------------------------------------------------------------
# Parsing the backend's reply
# ---------------------------------------------------------------------------


def _reply(**overrides) -> dict:
    reply = {
        "camera_id": "cam-1",
        "threshold_ms": 15_000,
        "now_ms": 10 * H,
        "complete": True,
        "gaps": [
            {"start_ms": 10 * M, "end_ms": 20 * M, "cause": "stopped_unexpectedly"},
            {
                "start_ms": 30 * M,
                "end_ms": 40 * M,
                "cause": "camera_offline",
                "also": ["stopped_unexpectedly"],
                "detail": "NeuroWatch restarted itself",
            },
        ],
        "days": [
            {
                "start_ms": 0,
                "end_ms": DAY,
                "elapsed_ms": H,
                "expected_ms": H,
                "recorded_ms": 40 * M,
                "percent": 66.67,
                "causes": {"stopped_unexpectedly": 10 * M, "camera_offline": 10 * M},
            }
        ],
    }
    reply.update(overrides)
    return reply


def test_a_reply_is_read_into_gaps_and_days():
    result = parse_coverage(_reply())
    assert result is not None and result.complete and not result.local
    assert [(g.cause, g.also, g.detail) for g in result.gaps] == [
        ("stopped_unexpectedly", (), None),
        ("camera_offline", ("stopped_unexpectedly",), "NeuroWatch restarted itself"),
    ]
    day = result.days[0]
    assert (day.expected_ms, day.recorded_ms, day.percent) == (H, 40 * M, 66.67)
    assert day.causes == {"stopped_unexpectedly": 10 * M, "camera_offline": 10 * M}


def test_a_malformed_reply_is_none_and_bad_parts_are_left_out():
    for raw in (None, [], "x", {}, {"gaps": []}, {"gaps": {}, "days": []}):
        assert parse_coverage(raw) is None
    result = parse_coverage(
        _reply(
            gaps=[
                {"start_ms": 5, "end_ms": 1, "cause": "unknown"},
                {"start_ms": "a", "end_ms": 9},
                "nope",
                {"start_ms": 0, "end_ms": 9, "cause": "aliens", "also": ["x", 3]},
                {"start_ms": 5, "end_ms": 20, "cause": "unknown"},  # overlaps: dropped
                {"start_ms": True, "end_ms": 50},
            ],
            days=[
                {"start_ms": 0, "end_ms": DAY},
                {
                    "start_ms": 0,
                    "end_ms": DAY,
                    "elapsed_ms": H,
                    "expected_ms": H,
                    "recorded_ms": 2 * H,
                    "percent": float("nan"),
                    "causes": {"aliens": 5, "unknown": "x"},
                },
            ],
            complete="yes",
            threshold_ms=-1,
        )
    )
    assert result is not None
    assert result.gaps == (Gap(0, 9, "unknown", ("unknown",)),)
    assert len(result.days) == 1
    day = result.days[0]
    assert day.recorded_ms == H and day.percent == 100.0  # never more than expected
    assert day.causes == {"unknown": 5}
    assert not result.complete
    assert result.threshold_ms == ROLLOVER_THRESHOLD_MS


def test_nothing_expected_has_no_percent():
    day = {
        "start_ms": 0,
        "end_ms": DAY,
        "elapsed_ms": H,
        "expected_ms": 0,
        "recorded_ms": 0,
        "percent": None,
    }
    result = parse_coverage(_reply(days=[day]))
    assert result is not None and result.days[0].percent is None
    assert result.percent() is None


def test_replies_are_capped():
    gaps = [{"start_ms": i * M, "end_ms": i * M + 30 * S} for i in range(MAX_GAPS + 5)]
    days = [
        {
            "start_ms": i * DAY,
            "end_ms": (i + 1) * DAY,
            "elapsed_ms": DAY,
            "expected_ms": DAY,
            "recorded_ms": DAY,
        }
        for i in range(MAX_DAYS + 5)
    ]
    result = parse_coverage(_reply(gaps=gaps, days=days))
    assert result is not None
    assert len(result.gaps) == MAX_GAPS and len(result.days) == MAX_DAYS
    assert not result.complete


def test_gap_lookup_finds_the_gap_under_a_time():
    gaps = [Gap(10, 20), Gap(30, 40), Gap(100, 200)]
    starts = [g.start_ms for g in gaps]
    assert gap_at(gaps, starts, 15) == gaps[0]
    assert gap_at(gaps, starts, 20) is None
    assert gap_at(gaps, starts, 20, slack_ms=1) == gaps[0]
    assert gap_at(gaps, starts, 150) == gaps[2]
    assert gap_at(gaps, starts, 5) is None
    assert gap_at([], [], 5) is None


# ---------------------------------------------------------------------------
# Text
# ---------------------------------------------------------------------------


def test_durations_and_percentages_read_plainly():
    assert duration_text(500) == "1 s"
    assert duration_text(45 * S) == "45 s"
    assert duration_text(17 * M + 35 * S) == "17 min 35 s"
    assert duration_text(3 * M) == "3 min"
    assert duration_text(2 * H + 5 * M) == "2 h 5 min"
    assert duration_text(3 * DAY + 4 * H) == "3 d 4 h"
    assert percent_text(100.0) == "100 %"
    assert percent_text(99.96) == "99.9 %"  # never rounded up to 100
    assert percent_text(82.7) == "82 %"
    assert percent_text(-3) == "0 %"


def test_levels_follow_the_thresholds():
    assert level(None) == "none"
    assert level(100.0) == level(99.0) == "good"
    assert level(98.9) == level(90.0) == "warn"
    assert level(89.9) == "bad"


def test_a_gap_tooltip_says_what_when_how_long_and_why():
    gap = Gap(0, 17 * M + 35 * S, "stopped_unexpectedly")
    text = gap_tooltip("Gate", gap, time_text=lambda ms: f"t{ms}")
    lines = text.splitlines()
    assert lines[0] == "Gate · Stopped unexpectedly"
    assert lines[1] == f"t0 – t{17 * M + 35 * S}"
    assert lines[2] == "Duration: 17 min 35 s"
    assert "power cut, crash or forced stop" in lines[3]
    restarted = Gap(0, M, "recorder_stopped", ("schedule_off",), "NeuroWatch restarted itself")
    text = gap_tooltip("Gate", restarted, time_text=str)
    assert "NeuroWatch restarted itself" in text
    assert text.endswith("Also: Schedule off")
    for cause, label in CAUSE_LABELS.items():
        assert gap_tooltip("X", Gap(0, M, cause), time_text=str).startswith(f"X · {label}")


def _day(start: int, recorded: int, expected: int = DAY, causes=None) -> DayCoverage:
    percent = recorded / expected * 100 if expected else None
    return DayCoverage(start, start + DAY, expected, expected, recorded, percent, causes or {})


def _names(ms: int) -> str:
    return ("Mon", "Tue", "Wed", "Thu", "Fri", "Sat", "Sun")[ms // DAY % 7]


def test_the_pill_reads_one_day_a_few_days_or_many():
    text, tooltip, pill = summary(
        {"a": [_day(0, int(DAY * 0.985))]}, {"a": "Gate"}, day_name=_names, day_title=_names
    )
    assert text == "Recorded 98 %"
    assert pill == "warn"
    assert "Gate: 98 %" in tooltip

    few = {
        "a": [_day(0, DAY), _day(DAY, DAY // 2, causes={"camera_offline": DAY // 2})],
        "b": [_day(0, DAY), _day(DAY, DAY)],
    }
    text, tooltip, pill = summary(
        few, {"a": "Gate", "b": "Yard"}, day_name=_names, day_title=_names
    )
    assert text == "Recorded · Mon 100 % · Tue 75 %"
    assert pill == "bad"
    assert "  Gate: 50 % — Camera offline 12 h" in tooltip.splitlines()
    assert "  Yard: 100 %" in tooltip.splitlines()

    many = {"a": [_day(i * DAY, DAY) for i in range(7)]}
    text, tooltip, pill = summary(many, day_name=_names, day_title=_names)
    assert text == "Recorded 100 % · 7 days"
    assert pill == "good"

    long = {"a": [_day(i * DAY, DAY) for i in range(30)]}
    _text, tooltip, _pill = summary(long, day_name=_names, day_title=_names)
    assert f"the last {coverage.TOOLTIP_DAYS} of 30 days" in tooltip
    assert len(tooltip.splitlines()) == 2 + coverage.TOOLTIP_DAYS * 2


def test_the_pill_without_days_or_expected_time():
    assert summary({}) == ("", "", "none")
    text, tooltip, pill = summary(
        {"a": [_day(0, 0, expected=0)]}, {"a": "Gate"}, day_name=_names, day_title=_names
    )
    assert text == "Recorded —"
    assert pill == "none"
    assert "Gate: nothing scheduled" in tooltip


def test_recordings_no_longer_kept_are_not_read_as_missed():
    days = {
        "a": [_day(0, 0, expected=0, causes={"not_kept": DAY}), _day(DAY, DAY)],
    }
    text, tooltip, pill = summary(days, {"a": "Gate"}, day_name=_names, day_title=_names)
    assert text == "Recorded · Mon — · Tue 100 %"
    assert pill == "good"
    assert "Mon: no longer kept" in tooltip.splitlines()


def test_the_tooltip_stays_short_with_many_cameras():
    days = {f"cam-{i}": [_day(d * DAY, DAY - i * M) for d in range(14)] for i in range(64)}
    _text, tooltip, _pill = summary(days, day_name=_names, day_title=_names)
    lines = tooltip.splitlines()
    assert len(lines) <= coverage.TOOLTIP_LINES + 2
    assert lines[-1] == "  +60 more cameras"
    assert "cam-63" in tooltip and "cam-1:" not in tooltip, "the least recorded are named"
