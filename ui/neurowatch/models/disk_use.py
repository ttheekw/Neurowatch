"""Disk space (``disk_use.*``): what NeuroWatch keeps on the recorder's
computer, and removing the older part of it. No Qt."""

from __future__ import annotations

from collections.abc import Iterable
from dataclasses import dataclass

from neurowatch.models.archive import format_size

#: The longest age that can be chosen (the recorder's limit): ten years.
MAX_MONTHS = 120
#: ``older_than_months`` for everything but the last 24 hours.
EVERYTHING = 0

#: What each kind of data is called, and what it is.
NAMES = {
    "recordings": "Recordings",
    "index": "List of recordings",
    "events": "Event list",
    "pictures": "Event pictures",
    "drawings": "Plugin drawings",
    "exports": "Exported clips",
    "logs": "Logs",
    "audit": "Activity log",
    "plugins": "Plugins and detection models",
    "other": "Settings and other files",
}
HINTS = {
    "recordings": "Managed in Recording",
    "index": "Shrinks as recordings are deleted",
    "events": "Motion, people, cameras going offline",
    "pictures": "The small picture of each event",
    "drawings": "Boxes and lines drawn over recordings",
    "exports": "Clips and evidence packs in NeuroWatch's exports folder",
    "logs": "For finding problems",
    "audit": "Who did what. Cleaned up by itself",
    "plugins": "Needed by the plugins",
    "other": "Needed by NeuroWatch",
}
#: Exported clips were saved by someone on purpose: they start unticked.
UNTICKED = frozenset({"exports"})


def _count(value: object) -> int:
    if isinstance(value, bool) or not isinstance(value, (int, float)):
        return 0
    return max(0, int(value))


@dataclass(frozen=True)
class DiskItem:
    """One kind of data: its size, and what removing its older part frees."""

    key: str
    #: ``None``: not measured yet.
    size: int | None = None
    clearable: bool = False
    #: Empty room inside the size, used again before it grows.
    reusable: int = 0
    #: ``older[n]``: bytes and things older than ``n`` months (0: everything
    #: that may go). Shorter: nothing is that old.
    older: tuple[tuple[int, int], ...] = ()

    @property
    def name(self) -> str:
        return NAMES.get(self.key) or self.key.replace("_", " ").capitalize()

    @property
    def hint(self) -> str:
        hint = HINTS.get(self.key, "")
        # Small gaps in a database are nothing to tell anyone.
        if self.reusable >= 1024 * 1024:
            room = f"{format_size(self.reusable)} of it is empty space"
            hint = f"{hint} · {room}" if hint else room
        return hint

    def older_than(self, months: int) -> tuple[int, int]:
        """Bytes and things that removing what is older than ``months`` takes."""
        return self.older[months] if 0 <= months < len(self.older) else (0, 0)


@dataclass(frozen=True)
class ClearJob:
    """A removal under way, or the last one."""

    running: bool = False
    cancelled: bool = False
    done: int = 0
    expected: int = 0
    freed: int = 0
    failed: int = 0
    error: str = ""
    finished_at_ms: int = 0

    @property
    def percent(self) -> int:
        return min(100, self.done * 100 // self.expected) if self.expected else 0

    @property
    def summary(self) -> str:
        """How it went, once it ended."""
        if self.error:
            return f"Not everything was deleted: {self.error}"
        start = "Stopped." if self.cancelled else "Done."
        if not self.done and not self.freed:
            return f"{start} There was nothing to delete."
        if not self.done and not self.failed:
            return f"{start} {format_size(self.freed)} of empty space freed; nothing was deleted."
        text = f"{start} {self.done:,} {'item' if self.done == 1 else 'items'} deleted"
        if self.freed:
            text += f", {format_size(self.freed)} freed"
        if self.failed:
            text += f". {self.failed:,} could not be deleted"
        return text + "."


@dataclass(frozen=True)
class DiskUse:
    """What ``disk_use.get`` answers."""

    items: tuple[DiskItem, ...] = ()
    measured_at_ms: int | None = None
    measuring: bool = False
    job: ClearJob | None = None

    @classmethod
    def from_json(cls, data: object) -> DiskUse:
        if not isinstance(data, dict):
            return cls()
        rows = data.get("items")
        items = []
        for row in rows if isinstance(rows, list) else []:
            if not isinstance(row, dict) or not isinstance(row.get("key"), str):
                continue
            older = row.get("older")
            items.append(
                DiskItem(
                    key=row["key"],
                    size=None if row.get("bytes") is None else _count(row["bytes"]),
                    clearable=row.get("clearable") is True,
                    reusable=_count(row.get("reusable_bytes")),
                    older=tuple(
                        (_count(pair[0]), _count(pair[1]))
                        for pair in (older if isinstance(older, list) else [])
                        if isinstance(pair, list) and len(pair) == 2
                    ),
                )
            )
        measured = data.get("measured_at_ms")
        job = data.get("job")
        return cls(
            items=tuple(items),
            measured_at_ms=_count(measured) if measured is not None else None,
            measuring=data.get("measuring") is True,
            job=ClearJob(
                running=job.get("running") is True,
                cancelled=job.get("cancelled") is True,
                done=_count(job.get("done")),
                expected=_count(job.get("expected")),
                freed=_count(job.get("freed_bytes")),
                failed=_count(job.get("failed")),
                error=job["error"] if isinstance(job.get("error"), str) else "",
                finished_at_ms=_count(job.get("finished_at_ms")),
            )
            if isinstance(job, dict)
            else None,
        )

    @property
    def total(self) -> int:
        return sum(item.size or 0 for item in self.items)

    @property
    def largest(self) -> int:
        """The largest size the bars are drawn against: recordings, usually
        far above the rest, have no bar."""
        return max((i.size or 0 for i in self.items if i.key != "recordings"), default=0)

    def chosen(self, keys: Iterable[str], months: int) -> list[tuple[DiskItem, int, int]]:
        """What removing ``keys`` older than ``months`` takes: each kind with
        its bytes and things, those with nothing that old left out. Events
        take their pictures with them."""
        wanted = set(keys)
        if "events" in wanted:
            wanted.add("pictures")
        found = []
        for item in self.items:
            size, count = item.older_than(months)
            if item.clearable and item.key in wanted and (size or count):
                found.append((item, size, count))
        return found


def frees_text(found: list[tuple[DiskItem, int, int]]) -> str:
    """What :meth:`DiskUse.chosen` frees. A file can hold empty space only."""
    size = format_size(sum(size for _, size, _ in found))
    if any(count for _, _, count in found):
        return f"Frees about {size}."
    return f"Frees about {size} of empty space. Nothing is that old, so nothing is deleted."


def part_text(item: DiskItem, size: int, count: int) -> str:
    """One line of what goes, for the question before it does."""
    line = f"{item.name}: about {format_size(size)}"
    return line if count else f"{line} of empty space"


def age_text(months: int) -> str:
    """``1 month``, ``1 year``, ``1 year and 2 months``."""
    years, rest = divmod(months, 12)
    parts = []
    if years:
        parts.append(f"{years} year{'s' if years != 1 else ''}")
    if rest:
        parts.append(f"{rest} month{'s' if rest != 1 else ''}")
    return " and ".join(parts)


def measured_text(measured_at_ms: int | None, now_ms: int) -> str:
    if measured_at_ms is None:
        return "Not measured yet"
    minutes = max(0, now_ms - measured_at_ms) // 60_000
    if minutes < 1:
        return "Measured just now"
    if minutes < 60:
        return f"Measured {minutes} minute{'s' if minutes != 1 else ''} ago"
    hours = minutes // 60
    return f"Measured {hours} hour{'s' if hours != 1 else ''} ago"
