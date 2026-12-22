"""Pure event clip ranges: an event, padded by its camera's before/after
seconds, cut to the footage that was saved. Preparing one never starts an
export or a playback session.

The Events tab and Playback's event list play and download this range; Export
Clip… opens it in the export window. The web portal computes the same range
(``frontend/src/features/events/event-clip.ts`` in the portal).
"""

from __future__ import annotations

from collections.abc import Iterable
from dataclasses import dataclass

from neurowatch.models.camera import CameraConfig
from neurowatch.models.clip_export import MAX_CLIP_MS, format_length
from neurowatch.models.events import Event

#: A camera's padding when its recording settings say nothing (the recorder's
#: own defaults).
DEFAULT_PRE_SEC = 10
DEFAULT_POST_SEC = 15
#: The shortest clip; an instant event gets at least this much.
MIN_CLIP_MS = 1000


@dataclass(frozen=True)
class EventClip:
    """Where an event's clip starts and ends (epoch ms).

    ``requested`` is the padded range before it was cut to saved footage and
    the length limit; ``gaps`` counts the holes in the footage inside
    ``bounds`` (the export leaves them out, playback skips them).
    """

    bounds: tuple[int, int]
    adjusted: bool
    ongoing: bool
    requested: tuple[int, int] = (0, 0)
    gaps: int = 0
    #: The length limit cut the clip's end.
    capped: bool = False

    @property
    def length_ms(self) -> int:
        return self.bounds[1] - self.bounds[0]

    @property
    def late_start_ms(self) -> int:
        """How much later than the padded start the saved footage begins."""
        return max(0, self.bounds[0] - self.requested[0])

    @property
    def early_end_ms(self) -> int:
        """How much earlier than the padded end the saved footage ends (not
        counting the length limit)."""
        return 0 if self.capped else max(0, self.requested[1] - self.bounds[1])


def camera_padding(camera: CameraConfig | None) -> tuple[int, int]:
    """``(before, after)`` seconds of a camera's event clips: its recording
    settings, or the defaults."""
    recording = camera.recording if camera is not None else None
    pre = recording.event_pre_sec if recording is not None else None
    post = recording.event_post_sec if recording is not None else None
    return (
        pre if isinstance(pre, int) and pre >= 0 else DEFAULT_PRE_SEC,
        post if isinstance(post, int) and post >= 0 else DEFAULT_POST_SEC,
    )


def requested_range(
    event: Event, *, now_ms: int, pre_sec: int, post_sec: int
) -> tuple[int, int] | None:
    """The padded range before saved footage is looked at, or ``None``.

    Ongoing events end at ``now_ms`` (a fixed cutoff, not a moving end).
    Instant events last at least :data:`MIN_CLIP_MS`.
    """
    if pre_sec < 0 or post_sec < 0:
        return None
    start = max(0, event.start_ms - pre_sec * 1000)
    end = (
        now_ms
        if event.end_ms is None
        else min(now_ms, max(event.start_ms + MIN_CLIP_MS, event.end_ms) + post_sec * 1000)
    )
    return (start, end) if end > start else None


def clip_length_ms(event: Event, *, now_ms: int, pre_sec: int, post_sec: int) -> int | None:
    """The padded clip's length, as an event row shows it (before footage
    is looked at), at most a day; ``None`` without a camera or anything to play."""
    if event.camera_id is None:
        return None
    requested = requested_range(event, now_ms=now_ms, pre_sec=pre_sec, post_sec=post_sec)
    return None if requested is None else min(MAX_CLIP_MS, requested[1] - requested[0])


def _merged(ranges: Iterable[tuple[int, int]]) -> list[tuple[int, int]]:
    merged: list[tuple[int, int]] = []
    for start, end in sorted((a, b) for a, b in ranges if b > a):
        if merged and start <= merged[-1][1]:
            merged[-1] = (merged[-1][0], max(end, merged[-1][1]))
        else:
            merged.append((start, end))
    return merged


def event_clip(
    event: Event,
    *,
    now_ms: int,
    pre_sec: int = DEFAULT_PRE_SEC,
    post_sec: int = DEFAULT_POST_SEC,
    coverage: Iterable[tuple[int, int]] | None = None,
    max_ms: int = MAX_CLIP_MS,
) -> EventClip | None:
    """Pad an event, intersect saved footage and cap length without jumping gaps.

    Recordings that start after the padded start, or end before the padded
    end, move that edge in (``late_start_ms``, ``early_end_ms``). ``None`` when
    no saved footage overlaps the padded range, or less than a second does.
    Internal recording gaps stay in the selection; the exporter explains them.
    """
    if max_ms <= 0:
        return None
    requested = requested_range(event, now_ms=now_ms, pre_sec=pre_sec, post_sec=post_sec)
    if requested is None:
        return None
    start, end = requested
    gaps = 0
    if coverage is not None:
        overlaps = _merged(
            (max(start, a), min(end, b)) for a, b in coverage if a < end and b > start
        )
        if not overlaps:
            return None
        start, end = overlaps[0][0], overlaps[-1][1]
        capped_end = min(end, start + max_ms)
        gaps = sum(1 for a, _ in overlaps[1:] if a < capped_end)
    capped = end > start + max_ms
    end = min(end, start + max_ms)
    if end - start < MIN_CLIP_MS:
        return None
    return EventClip(
        (start, end),
        (start, end) != requested,
        event.end_ms is None,
        requested,
        gaps,
        capped,
    )


def _seconds(ms: int) -> str:
    return f"{max(1, round(ms / 1000))} s"


def clip_notes(clip: EventClip) -> list[str]:
    """What a clip holds that differs from the padded range, in words."""
    notes = []
    if clip.late_start_ms >= 500:
        notes.append(f"Recording starts {_seconds(clip.late_start_ms)} after the clip's start")
    if clip.early_end_ms >= 500:
        notes.append(f"Recording ends {_seconds(clip.early_end_ms)} before the clip's end")
    if clip.gaps:
        notes.append(
            f"{clip.gaps} gap{'s' if clip.gaps != 1 else ''} in the recording "
            f"{'are' if clip.gaps != 1 else 'is'} skipped"
        )
    if clip.capped:
        notes.append(f"Cut to {format_length(clip.length_ms)}, the longest clip")
    if clip.ongoing:
        notes.append("Ongoing event: the clip ends when it was opened")
    return notes


def padding_text(pre_sec: int, post_sec: int) -> str:
    """``10 s before · 15 s after``."""
    return f"{pre_sec} s before · {post_sec} s after"
