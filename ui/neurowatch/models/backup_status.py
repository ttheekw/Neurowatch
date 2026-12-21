"""Cloud Backup at a glance, from ``system.status`` ``backup``: the status
bar's symbol (green backing up, red failing) and the tray's problems. No Qt.

A recorder that backs cameras up as event clips (only footage around motion
and detections) says how many in ``event_clips``, and a trip the owner set in
NeuroWatch Cloud in ``trip``; the symbol's tooltip gets a line for each. An
older recorder sends neither, and nothing changes."""

from __future__ import annotations

import time
from dataclasses import dataclass, field

#: The symbol's colours: the tray's healthy green and its problem red.
GREEN = "#22c55e"
RED = "#ef4444"
GREY = "#94a3b8"


@dataclass(frozen=True)
class BackupTrip:
    """A trip the owner set in NeuroWatch Cloud (they are away)."""

    name: str | None = None
    #: When it ends, ms since the Unix epoch (``None``: no end set).
    ends_at_ms: int | None = None


@dataclass(frozen=True)
class BackupSummary:
    """``off``: no camera has a plan (no symbol); ``ok``; ``starting`` (in
    trouble, not yet for long enough to fail); ``failing``."""

    state: str = "off"
    cameras: int = 0
    #: (camera name, why) of each camera whose backup is failing.
    failing: tuple[tuple[str, str], ...] = field(default_factory=tuple)
    #: Cameras backed up as event clips (0: all continuous, or an older recorder).
    event_clips: int = 0
    trip: BackupTrip | None = None


def _trip(raw: object) -> BackupTrip | None:
    if not isinstance(raw, dict):
        return None
    name = raw.get("name")
    name = name.strip() if isinstance(name, str) else ""
    ends = raw.get("ends_at_ms")
    ends_at_ms = ends if isinstance(ends, int) and not isinstance(ends, bool) else None
    if not name and ends_at_ms is None:
        return None
    return BackupTrip(name or None, ends_at_ms)


def backup_summary(system: object) -> BackupSummary:
    """Read ``system.status`` ``backup``; an older recorder has none (off)."""
    raw = system.get("backup") if isinstance(system, dict) else None
    if not isinstance(raw, dict):
        return BackupSummary()
    state = str(raw.get("state") or "off")
    if state not in ("off", "ok", "starting", "failing"):
        state = "off"
    failing: list[tuple[str, str]] = []
    listed = raw.get("failing")
    for camera in listed if isinstance(listed, list) else []:
        if isinstance(camera, dict):
            name = str(camera.get("name") or camera.get("id") or "A camera")
            failing.append((name, str(camera.get("why") or "Not backed up.")))
    cameras = raw.get("cameras")
    clips = raw.get("event_clips")
    return BackupSummary(
        state,
        cameras if isinstance(cameras, int) else 0,
        tuple(failing),
        clips if isinstance(clips, int) and not isinstance(clips, bool) and clips > 0 else 0,
        _trip(raw.get("trip")),
    )


@dataclass(frozen=True)
class BackupNotice:
    #: Empty: no symbol.
    text: str
    tooltip: str
    color: str


def _cameras(count: int) -> str:
    return f"{count} {'camera' if count == 1 else 'cameras'}"


def until_text(ms: int, now_ms: int | None = None) -> str:
    """When something ends: ``18:00`` today, ``Sat 18:00`` within the week,
    else ``2026-12-28 18:00`` (local time)."""
    now_ms = int(time.time() * 1000) if now_ms is None else now_ms
    now = time.localtime(now_ms / 1000)
    then = time.localtime(ms / 1000)
    if (then.tm_year, then.tm_yday) == (now.tm_year, now.tm_yday):
        return time.strftime("%H:%M", then)
    if 0 <= (ms - now_ms) / 86_400_000 < 6:
        return time.strftime("%a %H:%M", then)
    return time.strftime("%Y-%m-%d %H:%M", then)


def backup_extra_lines(summary: BackupSummary, now_ms: int | None = None) -> list[str]:
    """The tooltip's lines for event clips and a trip (none for an older
    recorder, or continuous backup without a trip)."""
    lines: list[str] = []
    clips = min(summary.event_clips, summary.cameras) if summary.cameras else summary.event_clips
    if clips:
        which = (
            "every camera"
            if clips == summary.cameras
            else f"{clips} of {_cameras(summary.cameras)}"
        )
        lines.append(
            f"Event clips on {which}: only footage around motion and detections is backed up."
        )
    trip = summary.trip
    if trip is not None:
        line = f"Trip: {trip.name}" if trip.name else "Trip"
        if trip.ends_at_ms is not None:
            line += f", until {until_text(trip.ends_at_ms, now_ms)}"
        lines.append(f"{line}.")
    return lines


def backup_notice(summary: BackupSummary, now_ms: int | None = None) -> BackupNotice:
    """The status bar's Cloud Backup symbol: its words, tooltip and colour."""
    notice = _plain_notice(summary)
    if not notice.text:
        return notice
    extra = backup_extra_lines(summary, now_ms)
    if not extra:
        return notice
    text = notice.text
    if text == "Backup" and summary.event_clips and summary.event_clips >= summary.cameras:
        # Every camera sends clips only: said where it shows.
        text = "Backup: event clips"
    return BackupNotice(text, "\n".join([notice.tooltip, *extra]), notice.color)


def _plain_notice(summary: BackupSummary) -> BackupNotice:
    count = summary.cameras
    cameras = _cameras(count)
    if summary.state == "failing":
        names = ", ".join(name for name, _ in summary.failing)
        reasons = "\n".join(f"{name}: {why}" for name, why in summary.failing)
        text = (
            "Backup failing"
            if len(summary.failing) <= 1
            else f"Backup failing ({len(summary.failing)})"
        )
        tooltip = (
            f"Cloud Backup is not backing up {names or 'a camera'}. The recorder keeps trying.\n"
            f"{reasons}"
        ).strip()
        return BackupNotice(text, tooltip, RED)
    if summary.state == "starting":
        return BackupNotice(
            "Backup",
            f"Cloud Backup is connecting for {cameras}.",
            GREY,
        )
    if summary.state == "ok":
        return BackupNotice("Backup", f"Cloud Backup: backing up {cameras} to the cloud.", GREEN)
    return BackupNotice("", "", GREY)


def backup_problems(summary: BackupSummary) -> list[tuple[str, str]]:
    """The tray's problems: one per camera whose backup is failing."""
    return [
        (f"Cloud Backup failing: {name}", f"Cloud Backup failing on {name}: {why}")
        for name, why in summary.failing
    ]


#: A tile's backup symbol: "ok" (green), "starting" (grey), "failing" (red).
TILE_TEXT = {
    "ok": "Cloud Backup: backing up to the cloud",
    "starting": "Cloud Backup: connecting",
    "failing": "Cloud Backup failing",
}


def backup_tile_marks(system: object) -> dict[str, tuple[str, str]]:
    """``system.status`` ``backup.states``: each camera with a plan, as
    ``{camera_id: (state, tooltip line)}`` for its wall tile's symbol."""
    raw = system.get("backup") if isinstance(system, dict) else None
    states = raw.get("states") if isinstance(raw, dict) else None
    marks: dict[str, tuple[str, str]] = {}
    for camera_id, entry in states.items() if isinstance(states, dict) else ():
        state = entry.get("state") if isinstance(entry, dict) else None
        if state not in TILE_TEXT:
            continue
        why = entry.get("why") if state == "failing" else None
        line = f"{TILE_TEXT[state]}: {why}" if why else TILE_TEXT[state]
        marks[str(camera_id)] = (str(state), line)
    return marks
