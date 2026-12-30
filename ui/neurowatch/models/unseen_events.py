"""How many events are new since the Events tab was last open (its orange count).

The moment the user last saw the Events tab is kept in
``<state>/events-seen.json``, so events from before the app or the computer
restarted still count. A missing or damaged file means "seen until now": the
count starts at zero. No Qt here.
"""

from __future__ import annotations

import json
import logging
import time
from collections.abc import Callable, Iterable
from pathlib import Path

from neurowatch.models.events import ACTIVITY_KINDS, SYSTEM_KINDS, Event
from neurowatch.service.paths import state_dir

logger = logging.getLogger(__name__)

_FILE = "events-seen.json"
_KEY = "seen_ms"
#: While the Events tab stays open, the moment is saved at most this often.
SAVE_EVERY_MS = 60_000


def _now_ms() -> int:
    return int(time.time() * 1000)


def _load(path: Path) -> int | None:
    try:
        raw = json.loads(path.read_text(encoding="utf-8"))
    except (OSError, ValueError):
        return None
    value = raw.get(_KEY) if isinstance(raw, dict) else None
    if isinstance(value, bool) or not isinstance(value, int) or value < 0:
        return None
    return value


def worth_counting(event: Event) -> bool:
    """Activity and recorder problems; not the recorder saying it started."""
    return event.kind in ACTIVITY_KINDS or (
        event.kind in SYSTEM_KINDS and event.kind != "backend_started"
    )


class UnseenEvents:
    """The new events, each counted once however often it is reported."""

    def __init__(self, now_ms: Callable[[], int] = _now_ms) -> None:
        self._now_ms = now_ms
        self._ids: set[int] = set()
        self._saved_ms = 0
        now = now_ms()
        try:
            saved = _load(state_dir() / _FILE)
        except OSError:
            saved = None
        # A moment in the future (the clock was changed) would hide new events.
        self._seen_ms = now if saved is None else min(saved, now)
        if saved != self._seen_ms:
            self.save()

    @property
    def count(self) -> int:
        return len(self._ids)

    def restore(self, pending: Iterable[Event]) -> None:
        """After (re)connecting: events not reviewed yet. Those that started
        since the tab was last open are new."""
        self._ids.update(
            e.id
            for e in pending
            if worth_counting(e) and not e.acknowledged and e.start_ms > self._seen_ms
        )

    def started(self, event: Event) -> None:
        """An event starts while the Events tab is not shown."""
        if worth_counting(event):
            self._ids.add(event.id)

    def seen(self, *, save: bool = True) -> None:
        """The user sees the Events tab now. ``save=False`` (events arriving
        while it stays open) writes only once in ``SAVE_EVERY_MS``."""
        self._ids.clear()
        self._seen_ms = self._now_ms()
        if save or self._seen_ms - self._saved_ms >= SAVE_EVERY_MS:
            self.save()

    def save(self) -> None:
        """Written to a temporary file, then moved into place; a failure is
        logged and costs only the count after the next start."""
        self._saved_ms = self._seen_ms
        try:
            path = state_dir() / _FILE
            path.parent.mkdir(parents=True, exist_ok=True)
            temporary = path.with_suffix(".tmp")
            temporary.write_text(json.dumps({_KEY: self._seen_ms}), encoding="utf-8")
            temporary.replace(path)
        except OSError as error:
            logger.warning("Could not save when the Events tab was last open: %s", error)
