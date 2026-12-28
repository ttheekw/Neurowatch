"""Disk maintenance on the System Health page.

The recorder's ``stats.get_performance`` carries ``disk_optimization`` when
disk maintenance can reach a recording drive: on Windows, disk
defragmentation (Optimize Drives); on Linux, a RAID check or rebuild, a ZFS
or btrfs scrub, a defragmenter, a long ``fstrim`` or ``updatedb`` run, or
their systemd timers. ``{"state": "running" | "scheduled", "text": ...,
"drives": [...], "jobs": [...]}``; the text is the recorder's, already in
the words of the computer's system. Older recorders and a computer with
nothing to say leave it out. Running is a warning (the recorder also raises
a "Recording problem" event for it); only scheduled is an informational
note, never an event. No Qt here, so tests read it directly.
"""

from __future__ import annotations

from dataclasses import dataclass

__all__ = ["DiskOptimizationNotice", "disk_optimization_notice"]

#: The page's tone for each state the recorder reports.
_TONES = {"running": "warning", "scheduled": "info"}


@dataclass(frozen=True)
class DiskOptimizationNotice:
    """What the System Health page says, and in which tone."""

    state: str
    tone: str
    text: str


def disk_optimization_notice(value: object) -> DiskOptimizationNotice | None:
    """The notice for a ``disk_optimization`` value; None when it is absent,
    in a state this app does not know, or malformed (nothing is shown)."""
    if not isinstance(value, dict):
        return None
    state = value.get("state")
    text = value.get("text")
    if not isinstance(state, str) or state not in _TONES:
        return None
    if not isinstance(text, str) or not text.strip():
        return None
    return DiskOptimizationNotice(state=state, tone=_TONES[state], text=text.strip())
