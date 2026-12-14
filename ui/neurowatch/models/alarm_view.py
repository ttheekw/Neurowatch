"""Bring alarms forward: which camera to show alone, and when to give the view back.

A pure state machine (no Qt), fed every live event notice (``start``, ``end``)
by the desktop app. When alarm views are on and a new event of a chosen kind
starts on a camera a window can show, it answers ``Show``: that window shows
the camera alone. When every event that brought it forward has ended, it waits
``HOLD_S`` and answers ``Restore``: the window goes back to what it showed.
Any input in that window cancels it (the Qt glue calls ``cancel``), and the
user's own view then stays.

Only one alarm is shown at a time. A later alarm on another camera replaces
it; in another window, the first window is restored first.

Nothing triggers before the event feed has (re)connected (``arm``), and events
already going on at that moment never do: they are not news. A start notice
older than ``MAX_START_AGE_MS`` is not news either, and a plugin's detection
("never an alert") never triggers.
"""

from __future__ import annotations

from collections.abc import Iterable
from dataclasses import dataclass, field
from typing import Literal

from neurowatch.models.events import EVENT_LABELS, Event

#: The kinds that can bring a camera forward, in menu order.
ALARM_KINDS: tuple[str, ...] = (
    "digital_input",
    "intrusion",
    "tamper",
    "line_crossing",
    "motion",
    "object",
)
#: Checked until the user chooses: alarms, not everyday motion.
DEFAULT_ALARM_KINDS: frozenset[str] = frozenset(
    {"digital_input", "intrusion", "tamper", "line_crossing"}
)
#: The name of each kind in the menu.
ALARM_KIND_LABELS: dict[str, str] = {kind: EVENT_LABELS[kind] for kind in ALARM_KINDS}
#: How long the camera stays alone after its last event ended, seconds.
HOLD_S = 30.0
#: A start notice older than this (by the event's own start) is not news.
MAX_START_AGE_MS = 10_000

Phase = Literal["idle", "active", "holding"]


@dataclass(frozen=True)
class AlarmViewSettings:
    """``alarm_view`` in the layouts file: off until switched on."""

    enabled: bool = False
    kinds: frozenset[str] = DEFAULT_ALARM_KINDS

    def to_dict(self) -> dict[str, object]:
        return {"enabled": self.enabled, "kinds": [k for k in ALARM_KINDS if k in self.kinds]}

    @classmethod
    def from_dict(cls, value: object) -> AlarmViewSettings:
        """Lenient: unknown kinds are dropped; a missing list keeps the defaults;
        an empty list is kept (then nothing triggers)."""
        if not isinstance(value, dict):
            return cls()
        raw = value.get("kinds")
        if isinstance(raw, list):
            kinds = frozenset(k for k in raw if isinstance(k, str) and k in ALARM_KINDS)
        else:
            kinds = DEFAULT_ALARM_KINDS
        return cls(enabled=value.get("enabled") is True, kinds=kinds)


@dataclass(frozen=True)
class Show:
    """Show ``camera_id`` alone in ``holder`` (``"main"`` or ``"window-N"``)."""

    holder: str
    camera_id: str


@dataclass(frozen=True)
class Restore:
    """Give ``holder`` back the view it had before ``camera_id`` was shown."""

    holder: str
    camera_id: str


Action = Show | Restore


@dataclass
class AlarmViewState:
    """What the alarm view shows now, and when it ends."""

    settings: AlarmViewSettings = field(default_factory=AlarmViewSettings)
    hold_s: float = HOLD_S
    max_age_ms: int = MAX_START_AGE_MS
    phase: Phase = "idle"
    holder: str | None = None
    camera_id: str | None = None
    #: Events of the shown camera still going on.
    open_ids: set[int] = field(default_factory=set)
    #: When ``holding``: the moment to restore (the caller's clock).
    deadline: float | None = None
    armed: bool = False
    #: Events going on when the feed (re)connected: never a trigger.
    _old_ids: set[int] = field(default_factory=set)

    @property
    def showing(self) -> tuple[str, str] | None:
        """``(holder, camera_id)`` while an alarm is shown."""
        if self.phase == "idle" or self.holder is None or self.camera_id is None:
            return None
        return (self.holder, self.camera_id)

    def set_settings(self, settings: AlarmViewSettings) -> None:
        """New settings; switching off or choosing other kinds ends the alarm
        shown now without giving the view back."""
        changed = settings != self.settings
        self.settings = settings
        if changed and self.phase != "idle":
            self.cancel()

    def arm(self, open_ids: Iterable[int], now: float) -> list[Action]:
        """The event feed (re)connected; ``open_ids`` are the events going on.
        An alarm whose events ended meanwhile holds for a fresh ``hold_s``."""
        current = set(open_ids)
        self.armed = True
        self._old_ids = current
        if self.phase == "active":
            self.open_ids &= current
            if not self.open_ids:
                self.phase = "holding"
                self.deadline = now + self.hold_s
        return []

    def on_event(
        self, phase: str, event: Event, holder: str | None, now: float, now_ms: int
    ) -> list[Action]:
        """One live notice. ``holder``: the window that can show the event's
        camera now (None: none can, so nothing changes)."""
        if phase == "end":
            return self._ended(event.id, now)
        if phase != "start" or not self._triggers(event, holder, now_ms):
            return []
        assert holder is not None and event.camera_id is not None
        actions: list[Action] = []
        if self.phase == "idle":
            actions.append(Show(holder, event.camera_id))
        elif event.camera_id == self.camera_id and holder == self.holder:
            pass  # the same camera again: it stays, the hold waits for this one too
        else:
            if holder != self.holder and self.holder is not None and self.camera_id is not None:
                actions.append(Restore(self.holder, self.camera_id))
            actions.append(Show(holder, event.camera_id))
            self.open_ids = set()
        self.holder, self.camera_id = holder, event.camera_id
        self.open_ids.add(event.id)
        self.phase = "active"
        self.deadline = None
        return actions

    def due(self, now: float) -> list[Action]:
        """``Restore`` once the hold is over."""
        if self.phase != "holding" or self.deadline is None or now < self.deadline:
            return []
        assert self.holder is not None and self.camera_id is not None
        action = Restore(self.holder, self.camera_id)
        self.cancel()
        return [action]

    def cancel(self) -> None:
        """Forget the alarm shown now; its view is not given back."""
        self.phase = "idle"
        self.holder = None
        self.camera_id = None
        self.open_ids = set()
        self.deadline = None

    def _ended(self, event_id: int, now: float) -> list[Action]:
        self._old_ids.discard(event_id)
        if self.phase != "active" or event_id not in self.open_ids:
            return []
        self.open_ids.discard(event_id)
        if not self.open_ids:
            self.phase = "holding"
            self.deadline = now + self.hold_s
        return []

    def _triggers(self, event: Event, holder: str | None, now_ms: int) -> bool:
        return (
            self.armed
            and self.settings.enabled
            and event.kind in self.settings.kinds
            and event.camera_id is not None
            and holder is not None
            and not event.detection
            and event.id not in self._old_ids
            and now_ms - event.start_ms <= self.max_age_ms
        )
