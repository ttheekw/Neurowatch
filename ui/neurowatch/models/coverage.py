"""Recording coverage: where a camera's recordings have gaps, why, and how
much of each day was recorded (``playback.get_coverage``).

Pure (no Qt). Everything here is best effort: a reply that cannot be read
gives ``None`` and the timeline keeps its own "Not recorded" gaps, computed
from the segments it already has (:func:`local_gaps`).
"""

from __future__ import annotations

import bisect
import math
from collections.abc import Callable, Iterable, Mapping, Sequence
from dataclasses import dataclass, field
from typing import Any

#: Segments this close together are one recording (rollover takes a second
#: or two); a gap at least this long is shown. Same as the backend.
ROLLOVER_THRESHOLD_MS = 15_000
#: Most gaps and days read from one reply (the backend caps the same).
MAX_GAPS = 5_000
MAX_DAYS = 400
#: Most days the coverage pill's tooltip lists (the latest).
TOOLTIP_DAYS = 14
#: Most cameras it lists under a day (the ones recorded least), and most lines.
TOOLTIP_CAMERAS = 4
TOOLTIP_LINES = 32

#: Causes, most specific first.
CAUSES: tuple[str, ...] = (
    "not_kept",
    "camera_offline",
    "drive_missing",
    "recording_failed",
    "stopped_unexpectedly",
    "recorder_stopped",
    "schedule_off",
    "unknown",
)

CAUSE_LABELS: dict[str, str] = {
    "not_kept": "No longer kept",
    "camera_offline": "Camera offline",
    "drive_missing": "Drive missing",
    "recording_failed": "Recording failed",
    "stopped_unexpectedly": "Stopped unexpectedly",
    "recorder_stopped": "Recorder stopped",
    "schedule_off": "Schedule off",
    "unknown": "Not recorded",
}

CAUSE_DETAILS: dict[str, str] = {
    "not_kept": "Older than this camera's first kept recording: deleted to make room, or not "
    "recorded yet.",
    "camera_offline": "The camera could not be reached.",
    "drive_missing": "The recording drive or network share was not there.",
    "recording_failed": "Recording, or writing the recording index, failed.",
    "stopped_unexpectedly": "NeuroWatch was cut off: a power cut, crash or forced stop.",
    "recorder_stopped": "NeuroWatch was stopped, then started again.",
    "schedule_off": "The recording schedule did not ask for continuous recording.",
    "unknown": "No recording was found for this time.",
}

#: Muted tints, so recorded (green) blocks and event marks stay in front.
CAUSE_COLORS: dict[str, str] = {
    "not_kept": "#334155",
    "camera_offline": "#b45309",
    "drive_missing": "#a16207",
    "recording_failed": "#b91c1c",
    "stopped_unexpectedly": "#be185d",
    "recorder_stopped": "#6d28d9",
    "schedule_off": "#475569",
    "unknown": "#64748b",
}

#: Pill colours by level: (text, background).
LEVEL_COLORS: dict[str, tuple[str, str]] = {
    "good": ("#86efac", "#13301f"),
    "warn": ("#fcd34d", "#33290f"),
    "bad": ("#fca5a5", "#3a1818"),
    "none": ("#9aa5b8", "#19212f"),
}


@dataclass(frozen=True)
class Gap:
    """A stretch with nothing recorded (ms since 1970, end exclusive)."""

    start_ms: int
    end_ms: int
    cause: str = "unknown"
    also: tuple[str, ...] = ()
    detail: str | None = None

    @property
    def label(self) -> str:
        return CAUSE_LABELS.get(self.cause, CAUSE_LABELS["unknown"])


@dataclass(frozen=True)
class DayCoverage:
    """How much of one local day (the part asked about, up to now) was
    recorded. ``percent`` is ``None`` when nothing was to be recorded."""

    start_ms: int
    end_ms: int
    elapsed_ms: int
    expected_ms: int
    recorded_ms: int
    percent: float | None
    causes: Mapping[str, int] = field(default_factory=dict)


@dataclass(frozen=True)
class CameraCoverage:
    """A camera's gaps and days. ``local`` when computed here from the
    segments alone (every gap "Not recorded")."""

    gaps: tuple[Gap, ...] = ()
    days: tuple[DayCoverage, ...] = ()
    complete: bool = True
    threshold_ms: int = ROLLOVER_THRESHOLD_MS
    local: bool = False

    def percent(self) -> float | None:
        """Recorded share over every day, or ``None`` if nothing was expected."""
        return share(self.days)


def share(days: Iterable[DayCoverage]) -> float | None:
    """Total recorded over total expected, as 0..100."""
    recorded = expected = 0
    for day in days:
        recorded += day.recorded_ms
        expected += day.expected_ms
    if expected <= 0:
        return None
    return max(0.0, min(100.0, recorded / expected * 100.0))


def _spans(segments: Iterable[Mapping[str, Any]]) -> list[tuple[int, int]]:
    spans: list[tuple[int, int]] = []
    for segment in segments:
        try:
            start = int(segment["start_ms"])
            end = int(segment["end_ms"])
        except (KeyError, TypeError, ValueError):
            continue
        if end > start:
            spans.append((start, end))
    spans.sort()
    return spans


def _complement(
    spans: list[tuple[int, int]], start_ms: int, end_ms: int, threshold_ms: int
) -> list[tuple[int, int]]:
    """Uncovered stretches of ``[start_ms, end_ms)`` at least ``threshold_ms``
    long; spans closer than that are one recording."""
    gaps: list[tuple[int, int]] = []
    if end_ms <= start_ms:
        return gaps
    cursor = start_ms
    for start, end in spans:
        if start >= end_ms:
            break
        if end <= cursor:
            continue
        if start - cursor >= threshold_ms:
            gaps.append((cursor, start))
        cursor = max(cursor, end)
        if cursor >= end_ms:
            break
    if end_ms - cursor >= threshold_ms:
        gaps.append((cursor, end_ms))
    return gaps


def local_gaps(
    segments: Iterable[Mapping[str, Any]],
    start_ms: int,
    end_ms: int,
    now_ms: int,
    threshold_ms: int = ROLLOVER_THRESHOLD_MS,
) -> list[Gap]:
    """The gaps in ``segments`` over the range up to now, every one "Not
    recorded": what the timeline shows until (or unless) the backend says
    why. Capped at :data:`MAX_GAPS`."""
    found = _complement(_spans(segments), start_ms, min(end_ms, now_ms), threshold_ms)
    return [Gap(start, end) for start, end in found[:MAX_GAPS]]


def local_coverage(
    segments: Iterable[Mapping[str, Any]],
    start_ms: int,
    end_ms: int,
    now_ms: int,
    day_bounds: Callable[[int], tuple[int, int]],
    threshold_ms: int = ROLLOVER_THRESHOLD_MS,
) -> CameraCoverage:
    """Gaps and per-day shares from the segments alone, measured against the
    time elapsed (no schedule known). ``day_bounds(ms)`` gives the local day
    holding ``ms``."""
    spans = _spans(segments)
    window_end = min(end_ms, now_ms)
    found = _complement(spans, start_ms, window_end, threshold_ms)
    complete = len(found) <= MAX_GAPS
    days: list[DayCoverage] = []
    at = start_ms
    while at < window_end:
        if len(days) >= MAX_DAYS:
            complete = False
            break
        try:
            day_start, day_end = day_bounds(at)
        except (ValueError, OverflowError, OSError):
            break
        if day_end <= at:
            break
        lo, hi = max(day_start, start_ms), min(day_end, window_end)
        unrecorded = sum(max(0, min(e, hi) - max(s, lo)) for s, e in found if s < hi and e > lo)
        elapsed = max(0, hi - lo)
        recorded = 0 if not spans else max(0, elapsed - unrecorded)
        days.append(
            DayCoverage(
                start_ms=day_start,
                end_ms=day_end,
                elapsed_ms=elapsed,
                expected_ms=elapsed,
                recorded_ms=recorded,
                percent=(recorded / elapsed * 100.0) if elapsed > 0 else None,
                causes={"unknown": unrecorded} if unrecorded else {},
            )
        )
        at = day_end
    return CameraCoverage(
        gaps=tuple(Gap(s, e) for s, e in found[:MAX_GAPS]),
        days=tuple(days),
        complete=complete,
        threshold_ms=threshold_ms,
        local=True,
    )


def _int(value: object) -> int | None:
    if isinstance(value, bool) or not isinstance(value, int | float):
        return None
    if isinstance(value, float) and not math.isfinite(value):
        return None
    return int(value)


def _cause(value: object) -> str:
    return value if isinstance(value, str) and value in CAUSE_LABELS else "unknown"


def _parse_gap(raw: object) -> Gap | None:
    if not isinstance(raw, dict):
        return None
    start, end = _int(raw.get("start_ms")), _int(raw.get("end_ms"))
    if start is None or end is None or end <= start:
        return None
    also_raw = raw.get("also")
    also = (
        tuple(_cause(c) for c in also_raw[: len(CAUSES)] if isinstance(c, str))
        if isinstance(also_raw, list)
        else ()
    )
    detail = raw.get("detail")
    return Gap(
        start_ms=start,
        end_ms=end,
        cause=_cause(raw.get("cause")),
        also=also,
        detail=detail[:200] if isinstance(detail, str) and detail else None,
    )


def _parse_day(raw: object) -> DayCoverage | None:
    if not isinstance(raw, dict):
        return None
    values = [
        _int(raw.get(key))
        for key in ("start_ms", "end_ms", "elapsed_ms", "expected_ms", "recorded_ms")
    ]
    if any(value is None for value in values):
        return None
    start, end, elapsed, expected, recorded = (int(v or 0) for v in values)
    if end <= start:
        return None
    expected = max(0, expected)
    recorded = max(0, min(recorded, expected))
    percent_raw = raw.get("percent")
    percent: float | None = None
    if expected > 0:
        if (
            isinstance(percent_raw, int | float)
            and not isinstance(percent_raw, bool)
            and math.isfinite(percent_raw)
        ):
            percent = max(0.0, min(100.0, float(percent_raw)))
        else:
            percent = recorded / expected * 100.0
    causes_raw = raw.get("causes")
    causes: dict[str, int] = {}
    if isinstance(causes_raw, dict):
        for key, value in causes_raw.items():
            amount = _int(value)
            if amount is not None and amount > 0:
                cause = _cause(key)
                causes[cause] = causes.get(cause, 0) + amount
    return DayCoverage(
        start_ms=start,
        end_ms=end,
        elapsed_ms=max(0, elapsed),
        expected_ms=expected,
        recorded_ms=recorded,
        percent=percent,
        causes=causes,
    )


def parse_coverage(raw: object) -> CameraCoverage | None:
    """A ``playback.get_coverage`` reply, or ``None`` if it cannot be read.
    Unknown causes read as "Not recorded"; malformed gaps and days are left
    out; at most :data:`MAX_GAPS` gaps and :data:`MAX_DAYS` days are kept."""
    if not isinstance(raw, dict):
        return None
    gaps_raw, days_raw = raw.get("gaps"), raw.get("days")
    if not isinstance(gaps_raw, list) or not isinstance(days_raw, list):
        return None
    gaps = [gap for gap in map(_parse_gap, gaps_raw[:MAX_GAPS]) if gap is not None]
    gaps.sort(key=lambda gap: gap.start_ms)
    # Overlapping gaps (never sent by the backend) would break lookups.
    tidy: list[Gap] = []
    for gap in gaps:
        if tidy and gap.start_ms < tidy[-1].end_ms:
            continue
        tidy.append(gap)
    days = [day for day in map(_parse_day, days_raw[:MAX_DAYS]) if day is not None]
    threshold = _int(raw.get("threshold_ms"))
    complete = raw.get("complete") is True and len(gaps_raw) <= MAX_GAPS
    complete = complete and len(days_raw) <= MAX_DAYS
    return CameraCoverage(
        gaps=tuple(tidy),
        days=tuple(days),
        complete=complete,
        threshold_ms=threshold
        if threshold is not None and threshold > 0
        else ROLLOVER_THRESHOLD_MS,
    )


def gap_at(gaps: Sequence[Gap], starts: Sequence[int], at_ms: int, slack_ms: int = 0) -> Gap | None:
    """The gap holding ``at_ms`` (within ``slack_ms``); ``starts`` are the
    sorted gaps' starts."""
    i = bisect.bisect_right(starts, at_ms + slack_ms) - 1
    for gap in gaps[max(0, i - 1) : i + 1]:
        if gap.start_ms - slack_ms <= at_ms < gap.end_ms + slack_ms:
            return gap
    return None


def duration_text(milliseconds: int) -> str:
    """``45 s``, ``17 min 35 s``, ``2 h 5 min``, ``3 d 4 h``."""
    seconds = max(1, milliseconds // 1000)
    if seconds < 60:
        return f"{seconds} s"
    minutes, seconds = divmod(seconds, 60)
    if minutes < 60:
        return f"{minutes} min {seconds} s" if seconds else f"{minutes} min"
    hours, minutes = divmod(minutes, 60)
    if hours < 48:
        return f"{hours} h {minutes} min" if minutes else f"{hours} h"
    days, hours = divmod(hours, 24)
    return f"{days} d {hours} h" if hours else f"{days} d"


def percent_text(percent: float) -> str:
    """Whole percent, never rounded up to 100 (``99.6 %`` reads as such)."""
    if percent >= 100.0:
        return "100 %"
    if percent >= 99.0:
        return f"{math.floor(percent * 10) / 10:.1f} %"
    return f"{math.floor(max(0.0, percent))} %"


def level(percent: float | None) -> str:
    """``good`` from 99 %, ``warn`` from 90 %, else ``bad``; ``none`` without one."""
    if percent is None:
        return "none"
    if percent >= 99.0:
        return "good"
    if percent >= 90.0:
        return "warn"
    return "bad"


def _recorder_text(fmt: str) -> Callable[[int], str]:
    def text(ms: int) -> str:
        from neurowatch.utils import recorder_time

        return recorder_time.format_ms(ms, fmt)

    return text


def gap_tooltip(label: str, gap: Gap, time_text: Callable[[int], str] | None = None) -> str:
    """``Gate · Stopped unexpectedly``, its times, its duration, and why."""
    time_text = time_text or _recorder_text("%a %d %b %H:%M:%S")
    lines = [
        f"{label} · {gap.label}",
        f"{time_text(gap.start_ms)} – {time_text(gap.end_ms)}",
        f"Duration: {duration_text(gap.end_ms - gap.start_ms)}",
        gap.detail or CAUSE_DETAILS.get(gap.cause, ""),
    ]
    others = [CAUSE_LABELS.get(cause, "") for cause in gap.also if cause != gap.cause]
    if others:
        lines.append("Also: " + ", ".join(o for o in others if o))
    return "\n".join(line for line in lines if line)


def _largest_causes(causes: Mapping[str, int], count: int = 2) -> str:
    ranked = sorted(
        ((amount, cause) for cause, amount in causes.items() if amount > 0),
        key=lambda item: (-item[0], CAUSES.index(item[1]) if item[1] in CAUSES else len(CAUSES)),
    )
    return ", ".join(
        f"{CAUSE_LABELS.get(cause, CAUSE_LABELS['unknown'])} {duration_text(amount)}"
        for amount, cause in ranked[:count]
    )


def _unmeasured(causes: Mapping[str, int]) -> str:
    """Why a day has no share recorded."""
    if causes.get("not_kept"):
        return "no longer kept"
    return "nothing scheduled" if causes.get("schedule_off") or not causes else "not measured"


def summary(
    days_by_camera: Mapping[str, Sequence[DayCoverage]],
    names: Mapping[str, str] | None = None,
    *,
    day_name: Callable[[int], str] | None = None,
    day_title: Callable[[int], str] | None = None,
) -> tuple[str, str, str]:
    """The coverage pill: its text, its tooltip and its level. Each day reads
    the cameras' total recorded over their total expected time."""
    day_name = day_name or _recorder_text("%a")
    day_title = day_title or _recorder_text("%a %d %b")
    names = names or {}
    totals: dict[int, list[int]] = {}
    for days in days_by_camera.values():
        for day in days:
            total = totals.setdefault(day.start_ms, [0, 0])
            total[0] += day.recorded_ms
            total[1] += day.expected_ms
    ordered = sorted(totals.items())
    if not ordered:
        return "", "", "none"
    recorded = sum(r for _, (r, _e) in ordered)
    expected = sum(e for _, (_r, e) in ordered)
    overall = recorded / expected * 100.0 if expected > 0 else None

    def day_percent(values: list[int]) -> float | None:
        return values[0] / values[1] * 100.0 if values[1] > 0 else None

    if overall is None:
        text = "Recorded —"
    elif len(ordered) == 1:
        text = f"Recorded {percent_text(overall)}"
    elif len(ordered) <= 4:
        parts = []
        for start, values in ordered:
            p = day_percent(values)
            parts.append(f"{day_name(start)} {percent_text(p) if p is not None else '—'}")
        text = "Recorded · " + " · ".join(parts)
    else:
        text = f"Recorded {percent_text(overall)} · {len(ordered)} days"

    lines = ["Share of the scheduled time recorded, per day"]
    listed = ordered[-TOOLTIP_DAYS:]
    by_start: dict[int, list[tuple[str, DayCoverage]]] = {}
    for camera_id, days in days_by_camera.items():
        for day in days:
            by_start.setdefault(day.start_ms, []).append((camera_id, day))
    # Many cameras: the days that fit, newest last.
    a_day = 1 + min(len(days_by_camera), TOOLTIP_CAMERAS + 1)
    listed = listed[-max(1, TOOLTIP_LINES // a_day) :]
    if len(ordered) > len(listed):
        lines.append(f"(the last {len(listed)} of {len(ordered)} days)")
    for start, values in listed:
        p = day_percent(values)
        found = by_start.get(start, [])
        if p is None:
            why = {_unmeasured(day.causes) for _camera, day in found}
            lines.append(f"{day_title(start)}: {why.pop() if len(why) == 1 else 'not measured'}")
        else:
            lines.append(f"{day_title(start)}: {percent_text(p)}")
        if len(found) > TOOLTIP_CAMERAS:
            found = sorted(found, key=lambda item: 101.0 if (q := item[1].percent) is None else q)
        for camera_id, day in found[:TOOLTIP_CAMERAS]:
            name = names.get(camera_id, camera_id)
            if day.percent is None:
                lines.append(f"  {name}: {_unmeasured(day.causes)}")
                continue
            causes = _largest_causes(day.causes)
            lines.append(
                f"  {name}: {percent_text(day.percent)}" + (f" — {causes}" if causes else "")
            )
        if len(found) > TOOLTIP_CAMERAS:
            lines.append(f"  +{len(found) - TOOLTIP_CAMERAS} more cameras")
    return text, "\n".join(lines), level(overall)
