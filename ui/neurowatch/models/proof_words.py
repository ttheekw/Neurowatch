"""What "Test My System" found, in words for everyone (no Qt).

The recorder's report (:mod:`neurowatch.models.daily_proof`) lists gaps,
percentages and codes. This module says how bad it is, camera by camera and
together, judged by how much was really missed. The words are the web
portal's too (``tests/fixtures/recording-proof-words.json`` holds both to the
same ones), so change both together.
"""

from __future__ import annotations

from collections.abc import Iterable
from dataclasses import dataclass

from neurowatch.models.camera_health import natural_key
from neurowatch.models.daily_proof import (
    WINDOW_YESTERDAY,
    CameraProof,
    ProofReport,
    bytes_text,
    plural,
)

#: Under this much recorded (percent), a camera "recorded very little".
LITTLE_PCT = 50.0
#: Interruptions this much alike (of the most a camera missed) have one cause.
_SAME_SHARE = 0.8
#: Not checked from the start of the period: no picture of the whole of it.
_WHOLE_PERIOD_SLACK_MS = 120_000
#: Gaps listed one by one in a camera's details.
GAPS_LISTED = 40

BAD, WARN, GOOD, MUTED = "error", "warning", "success", "muted"
_ORDER = (BAD, WARN, GOOD, MUTED)

SAME_TIMES = (
    "The cameras were interrupted at the same times, so the recorder itself was "
    "probably off or restarting, not the cameras."
)
_PLAYBACK = {
    "unreadable": "The latest recording does not open.",
    "missing": "The latest recording's file is missing.",
    "empty": "The latest recording is empty.",
    "no_recent_file": "There is no recent recording.",
    "timed_out": "The drive was too slow to open a recording.",
}
_SCHEDULE = {
    "continuous": "All the time",
    "scheduled": "On a schedule",
    "event_only": "Only when something happens",
    "off": "Off",
}


def duration_text(seconds: int) -> str:
    """``45 s``, ``12 min``, ``2 h 5 min``, ``3 days``: to the minute."""
    seconds = max(1, seconds)
    if seconds < 60:
        return f"{seconds} s"
    minutes = (seconds + 30) // 60
    if minutes < 60:
        return f"{minutes} min"
    hours, rest = divmod(minutes, 60)
    if hours < 48:
        return f"{hours} h {rest} min" if rest else f"{hours} h"
    return plural((hours + 12) // 24, "day")


@dataclass(frozen=True)
class CameraLine:
    """One camera of the report: a badge, a sentence and what else to know."""

    id: str
    name: str
    tone: str
    label: str
    text: str
    notes: tuple[str, ...]


@dataclass(frozen=True)
class Tile:
    title: str
    value: str
    detail: str
    tone: str


@dataclass(frozen=True)
class Overview:
    tone: str
    headline: str
    lines: tuple[str, ...]


def _little(camera: CameraProof) -> bool:
    return camera.verdict == "no_footage" or (
        camera.verdict == "gaps" and camera.coverage_pct < LITTLE_PCT
    )


def _too_new(camera: CameraProof) -> bool:
    """Set to record, but its recordings (or these settings) start later."""
    return (
        camera.verdict == "not_scheduled"
        and camera.schedule in ("continuous", "scheduled")
        and bool(camera.note)
    )


def _clock_text(offset_secs: int) -> str:
    if offset_secs == 0:
        return "right"
    return f"{duration_text(abs(offset_secs))} {'ahead' if offset_secs > 0 else 'behind'}"


def camera_line(camera: CameraProof) -> CameraLine:
    notes = []
    played = camera.playback.status if camera.playback is not None else ""
    # Nothing recent is only a problem where something should be.
    if played in _PLAYBACK and (
        played != "no_recent_file" or camera.verdict in ("full", "gaps", "no_footage")
    ):
        notes.append(_PLAYBACK[played])
    clock = camera.clock
    if clock is not None and clock.drifting and clock.offset_secs is not None:
        notes.append(f"Its clock is {_clock_text(clock.offset_secs)}.")
    if camera.verdict == "no_footage":
        tone, label, text = BAD, "Nothing recorded", "Nothing was recorded in this time."
    elif camera.verdict == "gaps":
        little = _little(camera)
        tone, label = (BAD, "Very little recorded") if little else (WARN, "Parts missing")
        text = (
            f"Recorded {duration_text(camera.recorded_secs)} of "
            f"{duration_text(camera.scheduled_secs)}, "
            f"with {plural(len(camera.gaps), 'interruption')}."
        )
    elif camera.verdict == "full":
        tone, label, text = GOOD, "Recorded fully", ""
    elif camera.verdict == "event_only":
        tone, label = MUTED, "Events only"
        text = "Set to record only when something happens, so gaps are normal."
    else:
        tone, label = MUTED, "Too new to check" if _too_new(camera) else "Not set to record"
        text = f"{camera.note}." if camera.note else ""
    if notes and tone in (GOOD, MUTED):
        tone, label = WARN, "Needs a look"
    return CameraLine(camera.id, camera.name, tone, label, text, tuple(notes))


def camera_lines(report: ProofReport) -> list[CameraLine]:
    """Every camera, the ones to look at first first, then by name."""
    return sorted(
        (camera_line(camera) for camera in report.cameras),
        key=lambda line: (_ORDER.index(line.tone), natural_key(line.name), line.id),
    )


def missed(camera: CameraProof, report: ProofReport) -> tuple[tuple[float, float], ...] | None:
    """The parts of the period this camera missed, each from 0 to 1; ``None``
    when it was not to record, or not checked, all of the period."""
    start, length = report.window_start_ms, report.window_end_ms - report.window_start_ms
    if (
        camera.verdict not in ("full", "gaps", "no_footage")
        or length <= 0
        or camera.scheduled_secs * 1000 < length - _WHOLE_PERIOD_SLACK_MS
    ):
        return None
    if camera.verdict == "no_footage":
        return ((0.0, 1.0),)
    parts = (
        (max(0.0, (gap.start_ms - start) / length), min(1.0, (gap.end_ms - start) / length))
        for gap in camera.gaps
    )
    return tuple((a, b) for a, b in parts if b > a)


def _in_order(camera: CameraProof) -> list[tuple[int, int]]:
    return sorted((gap.start_ms, gap.end_ms) for gap in camera.gaps)


def _overlap(ours: list[tuple[int, int]], theirs: list[tuple[int, int]]) -> list[tuple[int, int]]:
    """What two lists of times, each in order, share. One pass: 256 cameras
    that drop out every minute are compared while the window waits."""
    shared = []
    i = j = 0
    while i < len(ours) and j < len(theirs):
        start, end = max(ours[i][0], theirs[j][0]), min(ours[i][1], theirs[j][1])
        if end > start:
            shared.append((start, end))
        if ours[i][1] < theirs[j][1]:
            i += 1
        else:
            j += 1
    return shared


def same_times(cameras: Iterable[CameraProof]) -> bool:
    """Two or more cameras, and all that record, missed the same times."""
    cameras = list(cameras)
    gappy = [camera for camera in cameras if camera.verdict == "gaps" and camera.gaps]
    if len(gappy) < 2 or any(camera.verdict == "full" for camera in cameras):
        return False
    common = _in_order(gappy[0])
    for camera in gappy[1:]:
        common = _overlap(common, _in_order(camera))
    most = max(sum(g.end_ms - g.start_ms for g in camera.gaps) for camera in gappy)
    return sum(end - start for start, end in common) >= _SAME_SHARE * most > 0


def _other(report: ProofReport) -> str:
    """What needs a look when the recordings are fine."""
    if report.storage.state == "low":
        return "the recording drive is almost full"
    if report.storage.error_events_24h:
        return "the recording drive had a problem"
    if report.alerts.state == "failing":
        return "alerts are not getting through"
    return "something else needs a look"


def overview(report: ProofReport) -> Overview:
    """How it went, judged by what was missed rather than by the recorder's
    three levels (its "warning" covers a minute as well as most of a day)."""
    held = [c for c in report.cameras if c.verdict in ("full", "gaps", "no_footage")]
    little = sum(map(_little, held))
    full = sum(camera.verdict == "full" for camera in held)
    parts = len(held) - full - little
    period = "yesterday" if report.window == WINDOW_YESTERDAY else "in the last 24 hours"

    def cameras(count: int, what: str) -> str:
        whose = f"{count} of {len(held)} cameras"
        if count == len(held):
            whose = "Your camera" if count == 1 else f"All {count} cameras"
        return f"{whose} {what} {period}"

    nothing = little and all(c.verdict == "no_footage" for c in held if _little(c))
    very = "recorded nothing" if nothing else "recorded very little"
    lines = []
    if report.storage.state == "missing":
        tone, headline = BAD, "A recording drive cannot be reached"
        if little + parts:
            lines.append(f"{cameras(little + parts, 'missed recording')}.")
    elif little:
        tone, headline = BAD, cameras(little, very)
    elif parts:
        tone, headline = WARN, cameras(parts, "missed some recording")
    elif not report.cameras:
        tone, headline = MUTED, "No cameras are set up"
    elif report.level != "ok" or report.stopped_cameras:
        tone = WARN
        other = _other(report)
        headline = (
            f"Every camera recorded fully, but {other}" if held else other[0].upper() + other[1:]
        )
    elif held:
        tone, headline = GOOD, cameras(full, "recorded fully")
    elif any(map(_too_new, report.cameras)):
        tone, headline = MUTED, "Too early to say: recording has only just started"
    else:
        tone, headline = MUTED, f"No camera was set to record all the time {period}"
    if len(held) > 1 and little + parts:
        counts = (
            (full, "recorded fully"),
            (parts, "missed parts"),
            (little, very),
        )
        said = [f"{count} {what}" for count, what in counts if count]
        if len(said) > 1:
            lines.append(" · ".join(said))
        if report.storage.state != "missing" and same_times(held):
            lines.append(SAME_TIMES)
    if report.stopped_cameras:
        shown = ", ".join(report.stopped_cameras[:3])
        more = len(report.stopped_cameras) - 3
        rest = f" and {more} more" if more > 0 else ""
        lines.append(f"Not recording, over the camera limit: {shown}{rest}.")
    return Overview(tone, headline, tuple(lines))


def tiles(report: ProofReport) -> tuple[Tile, Tile, Tile]:
    storage, alerts = report.storage, report.alerts
    errors = storage.error_events_24h or 0
    room = f"{bytes_text(storage.free_bytes)} free" if storage.free_bytes is not None else ""
    if room and storage.total_bytes:
        room += f" of {bytes_text(storage.total_bytes)}"
    trouble = f"{plural(errors, 'storage problem')} in the last 24 hours" if errors else ""
    drive, tone = {
        "missing": ("Cannot be reached", BAD),
        "low": ("Almost full", WARN),
        "ok": ("Working", GOOD),
    }.get(storage.state, ("Not known", MUTED))
    if errors and tone in (GOOD, MUTED):
        drive, tone = "Had a problem" if errors == 1 else "Had problems", WARN
    reason = next((d.reason for d in storage.drives if d.state == "missing" and d.reason), "")
    if storage.state == "missing":
        room = reason
    days = report.oldest_footage_days
    kept = "Nothing yet" if days is None else "Less than a day" if days < 1 else plural(days, "day")
    value, detail, alert_tone = {
        "failing": (
            f"{alerts.recent_failed} not delivered",
            alerts.last_error,
            WARN,
        ),
        "healthy": ("Working", f"{plural(alerts.recent_ok, 'alert')} delivered", GOOD),
        "quiet": ("Ready", "None sent in the last 24 hours", MUTED),
    }.get(
        alerts.state,
        ("Not set up", "Nobody is told when something goes wrong.", MUTED),
    )
    return (
        Tile("Recording drive", drive, " · ".join(filter(None, (room, trouble))), tone),
        Tile("Recordings go back", kept, "", MUTED),
        Tile("Alerts", value, detail, alert_tone),
    )


def details(camera: CameraProof, report: ProofReport) -> list[tuple[str, str]]:
    """Everything measured about a camera: (what, value) rows."""
    rows = [("Set to record", _SCHEDULE.get(camera.schedule, camera.schedule or "Not known"))]
    if camera.gaps:
        times = ", ".join(gap.label for gap in camera.gaps[:GAPS_LISTED])
        more = len(camera.gaps) - GAPS_LISTED
        rows.append(("Not recorded", f"{times}{f', +{more} more' if more > 0 else ''}"))
    if camera.verdict in ("gaps", "full", "no_footage"):
        rows.append(("Share recorded", f"{camera.coverage_pct:.1f}%"))
    if camera.note:
        rows.append(("Note", camera.note))
    clock = camera.clock
    if clock is not None:
        said = f"Could not be read ({clock.text})"
        if clock.offset_secs is not None:
            said = _clock_text(clock.offset_secs).capitalize()
    else:
        said = "" if report.clocks_checked else "Not checked"
    if said:
        rows.append(("Camera clock", said))
    if camera.playback is not None:
        rows.append(("Latest recording", camera.playback.text))
    elif not report.playback_checked:
        rows.append(("Latest recording", "Not checked"))
    return rows
