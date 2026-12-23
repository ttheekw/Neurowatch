"""Review items: a camera's events that happen together, read as one.

No Qt. The recorder stores each event on its own (NeuroWatch Detect reports
each kind of object as its own event, the camera's motion is another); the
Events tab groups what it lists into review items when it reads them, so the
stored events stay as they were and can still be filtered one by one.

The rule is the recorder's (``crates/nw-backend/src/events/review.rs``),
which its alerts follow so an item does not send one alert an event: a camera's activity
(motion, a watched area entered, a line crossed, what a plugin found) whose
events overlap, or start at most :data:`JOIN_GAP_MS` after the item's last
one ended, is one item, taking no new events :data:`MAX_SPAN_MS` after its
first one started. The gap is Cloud Backup's default post-roll, so an item
is what one backup event clip holds. Other events are never grouped.
"""

from __future__ import annotations

from collections.abc import Iterable
from dataclasses import dataclass

from neurowatch.models.events import ACTIVITY_KINDS, Event

#: A camera's events that start at most this long after its item's last one
#: ended join that item (the recorder's ``JOIN_GAP_MS``).
JOIN_GAP_MS = 15_000
#: An item takes no new events this long after its first one started.
MAX_SPAN_MS = 5 * 60_000


def groupable(event: Event) -> bool:
    """Whether an event may be part of a review item: a camera's activity."""
    return event.camera_id is not None and event.kind in ACTIVITY_KINDS


def joins(first_start_ms: int, end_ms: int | None, start_ms: int) -> bool:
    """Whether an event starting at ``start_ms`` joins an item that began at
    ``first_start_ms`` and whose members ended by ``end_ms`` (None: one goes on)."""
    return start_ms - first_start_ms <= MAX_SPAN_MS and (
        end_ms is None or start_ms <= end_ms + JOIN_GAP_MS
    )


@dataclass(frozen=True)
class ReviewItem(Event):
    """Several events of one camera, read as one. Its own fields describe the
    whole: from the first start to the last end (None while one goes on),
    seen when every member is, a detection when every member is; its id and
    picture are those of its cover (the first object with a picture)."""

    members: tuple[Event, ...] = ()

    @classmethod
    def of(cls, members: Iterable[Event]) -> ReviewItem:
        events = tuple(sorted(members, key=lambda e: (e.start_ms, e.id)))
        if not events:
            raise ValueError("a review item needs at least one event")
        cover = next(
            (e for e in events if e.kind == "object" and e.has_image),
            next(
                (e for e in events if e.has_image),
                next((e for e in events if e.kind == "object"), events[0]),
            ),
        )
        ongoing = any(e.going_on for e in events)
        ends = [e.end_ms for e in events if e.end_ms is not None]
        return cls(
            id=cover.id,
            kind=cover.kind,
            camera_id=cover.camera_id,
            start_ms=events[0].start_ms,
            end_ms=None if ongoing or not ends else max(ends),
            source=cover.source,
            topic=cover.topic,
            detail=cover.detail,
            acknowledged=all(e.acknowledged for e in events),
            score=None,
            zones=tuple(dict.fromkeys(zone for e in events for zone in e.zones)),
            bbox=cover.bbox,
            has_image=cover.has_image,
            detection=all(e.detection for e in events),
            plugin_id=cover.plugin_id,
            plugin_name=cover.plugin_name,
            legacy=cover.legacy,
            members=events,
        )

    @property
    def labels(self) -> tuple[str, ...]:
        """What its events found, each once, in order: ``("Motion", "Person", "Car")``."""
        return tuple(dict.fromkeys(e.activity_label for e in self.members))

    @property
    def member_ids(self) -> tuple[int, ...]:
        return tuple(e.id for e in self.members)

    @property
    def label(self) -> str:
        return f"{len(self.members)} events"

    @property
    def unseen_ids(self) -> list[int]:
        return [e.id for e in self.members if not e.acknowledged]

    def contains(self, event_id: int) -> bool:
        return any(e.id == event_id for e in self.members)

    def describe(self, camera_name: str | None = None) -> str:
        return ", ".join(self.labels)


def group_events(events: Iterable[Event]) -> list[Event]:
    """``events`` as review items, newest first: a camera's activity that
    happened together becomes one :class:`ReviewItem`; an event alone, and
    every other event, stays as it is."""
    items: list[list[Event]] = []
    # Each camera's latest item: (its events, first start, end or None).
    current: dict[str, tuple[list[Event], int, int | None]] = {}
    for event in sorted(events, key=lambda e: (e.start_ms, e.id)):
        if not groupable(event):
            items.append([event])
            continue
        camera = event.camera_id or ""
        latest = current.get(camera)
        if latest is not None and joins(latest[1], latest[2], event.start_ms):
            members, first, end = latest
            members.append(event)
            if end is not None:
                end = None if event.end_ms is None else max(end, event.end_ms)
            current[camera] = (members, first, end)
            continue
        members = [event]
        items.append(members)
        current[camera] = (members, event.start_ms, event.end_ms)
    grouped = [members[0] if len(members) == 1 else ReviewItem.of(members) for members in items]
    return sorted(grouped, key=lambda e: (e.start_ms, e.id), reverse=True)


def item_of(rows: Iterable[Event], event_id: int) -> Event | None:
    """The row that is, or holds, event ``event_id``."""
    for row in rows:
        if row.id == event_id or (isinstance(row, ReviewItem) and row.contains(event_id)):
            return row
    return None
