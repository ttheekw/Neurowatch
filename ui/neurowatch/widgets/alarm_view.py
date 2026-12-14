"""Bring alarms forward on the desktop wall (the Qt side of ``models.alarm_view``).

``AlarmViewController`` is fed the event feed's notices. When the state
machine says so, it asks its host (the main window, ``AlarmHost``) to show a
camera alone in the window that holds it, and later to give that window back
the view it had: the grid and page, or the camera the user had alone there.

While an alarm is shown, the controller watches the input of that window
(an event filter on its ``windowHandle()``, which receives all its mouse,
wheel and key input first; removed again when nothing is shown): a click,
a double-click, the wheel or a key there means the user takes over, so the
alarm ends without giving the view back, and the input does what it always
does. Input in other windows changes nothing.

It never switches tabs, raises a window or enters fullscreen, and it saves
nothing: it only changes what this desktop shows for a while.
"""

from __future__ import annotations

import logging
import time
from collections.abc import Callable, Iterable
from typing import Protocol

from PySide6.QtCore import QEvent, QObject, QTimer
from PySide6.QtGui import QWindow
from PySide6.QtWidgets import QWidget
from shiboken6 import Shiboken

from neurowatch.models.alarm_view import (
    Action,
    AlarmViewSettings,
    AlarmViewState,
    Restore,
    Show,
)
from neurowatch.models.events import Event

logger = logging.getLogger(__name__)

#: Input that means the user takes over the window.
_TAKE_OVER = frozenset(
    {
        QEvent.Type.MouseButtonPress,
        QEvent.Type.MouseButtonDblClick,
        QEvent.Type.Wheel,
        QEvent.Type.KeyPress,
    }
)


class AlarmHost(Protocol):
    """The windows an alarm can be shown in (``"main"``, ``"window-N"``)."""

    def alarm_holder(self, camera_id: str) -> str | None:
        """The window that can show ``camera_id`` alone now; None when none
        can (not on screen, another tab, a tile being dragged)."""
        ...

    def alarm_show(self, holder: str, camera_id: str) -> str | None:
        """Show ``camera_id`` alone in ``holder``. Returns the camera shown
        alone there before, if any."""
        ...

    def alarm_showing(self, holder: str, camera_id: str) -> bool:
        """Whether ``holder`` still shows ``camera_id`` alone."""
        ...

    def alarm_restore(
        self, holder: str, camera_id: str, previous: str | None, *, force: bool = False
    ) -> None:
        """Give ``holder`` back its view: ``previous`` alone again, or its grid
        and page. ``force``: ``camera_id`` was removed, so the window may no
        longer list it."""
        ...

    def alarm_window(self, holder: str) -> QWidget | None:
        """The window whose input ends the alarm."""
        ...


class AlarmViewController(QObject):
    """Shows an alarming camera alone, and gives the view back after."""

    def __init__(
        self,
        host: AlarmHost,
        parent: QObject | None = None,
        *,
        settings: AlarmViewSettings | None = None,
        clock: Callable[[], float] = time.monotonic,
        wall_ms: Callable[[], int] = lambda: int(time.time() * 1000),
    ) -> None:
        super().__init__(parent)
        self._host = host
        self._clock = clock
        self._wall_ms = wall_ms
        self._state = AlarmViewState(settings or AlarmViewSettings())
        # The camera the holder showed alone before the alarm (None: its grid),
        # and the holder the alarm shows in.
        self._previous: str | None = None
        self._shown_holder: str | None = None
        #: The window handle the input filter is installed on, if any.
        self._handle: QWindow | None = None
        self._timer = QTimer(self)
        self._timer.setSingleShot(True)
        self._timer.timeout.connect(self._on_timer)

    @property
    def state(self) -> AlarmViewState:
        return self._state

    @property
    def filtering(self) -> bool:
        """Whether the input filter is installed (only while an alarm shows,
        in a window that has been shown)."""
        return self._handle is not None

    def set_settings(self, settings: AlarmViewSettings) -> None:
        """Switched on or off, or other kinds: an alarm shown now stays as it
        is, but is no longer given back."""
        self._state.set_settings(settings)
        self._after()

    def on_started_over(self, open_events: Iterable[object]) -> None:
        """The event feed (re)connected; ``open_events`` are going on now."""
        ids: set[int] = set()
        for raw in open_events:
            event = Event.from_dict(raw) if isinstance(raw, dict) else None
            if event is not None:
                ids.add(event.id)
        self._run(self._state.arm(ids, self._clock()))

    def on_notices(self, notices: Iterable[object]) -> None:
        """New ``{phase, event}`` notices, in order."""
        for notice in notices:
            raw = notice.get("event") if isinstance(notice, dict) else None
            event = Event.from_dict(raw) if isinstance(raw, dict) else None
            if event is None or not isinstance(notice, dict):
                continue
            phase = str(notice.get("phase"))
            holder = None
            if phase == "start" and event.camera_id is not None and self._worth_asking(event):
                holder = self._host.alarm_holder(event.camera_id)
            actions = self._state.on_event(phase, event, holder, self._clock(), self._wall_ms())
            self._run(actions)

    def cancel(self) -> None:
        """The view is taken over (a layout applied): forget the alarm."""
        self._state.cancel()
        self._previous = None
        self._after()

    def cameras_changed(self, camera_ids: Iterable[str]) -> None:
        """Cameras were added or removed: an alarm on a removed camera ends,
        giving its window back its view."""
        showing = self._state.showing
        if showing is None or showing[1] in set(camera_ids):
            return
        holder, camera_id = showing
        previous = self._previous
        self.cancel()
        self._host.alarm_restore(holder, camera_id, previous, force=True)

    def shutdown(self) -> None:
        self._timer.stop()
        self._state.cancel()
        self._previous = None
        self._watch(None)

    # ------------------------------------------------------------------

    def _worth_asking(self, event: Event) -> bool:
        settings = self._state.settings
        return self._state.armed and settings.enabled and event.kind in settings.kinds

    def _run(self, actions: list[Action]) -> None:
        for action in actions:
            if isinstance(action, Restore):
                if self._host.alarm_showing(action.holder, action.camera_id):
                    logger.info("Alarm view over: %s back in %s", action.camera_id, action.holder)
                    self._host.alarm_restore(action.holder, action.camera_id, self._previous)
                self._previous = None
                self._shown_holder = None
            elif isinstance(action, Show):
                previous = self._host.alarm_show(action.holder, action.camera_id)
                if self._shown_holder != action.holder:
                    # Another alarm replacing one in the same window keeps the
                    # first view to return to.
                    self._previous = previous
                self._shown_holder = action.holder
                logger.info("Alarm view: %s alone in %s", action.camera_id, action.holder)
        self._after()

    def _after(self) -> None:
        """Timer and input filter, as the state is now."""
        showing = self._state.showing
        if showing is None:
            self._shown_holder = None
            self._previous = None
            self._timer.stop()
            self._watch(None)
            return
        self._watch(self._host.alarm_window(showing[0]))
        deadline = self._state.deadline
        if deadline is None:
            self._timer.stop()
        else:
            self._timer.start(max(0, int((deadline - self._clock()) * 1000)))

    def _on_timer(self) -> None:
        self._run(self._state.due(self._clock()))

    def _watch(self, window: QWidget | None) -> None:
        """Filter the input of ``window`` only (None: of no window). The
        filter sits on its window handle, not on the application, so no other
        event (each reader's frame signal, input elsewhere) passes through
        Python. A window never shown has no handle and gets no input."""
        handle: QWindow | None = None
        if window is not None and Shiboken.isValid(window):
            handle = window.windowHandle()
        if handle is self._handle:
            return
        old, self._handle = self._handle, handle
        if old is not None and Shiboken.isValid(old):
            old.removeEventFilter(self)
        if handle is not None:
            handle.installEventFilter(self)

    def eventFilter(self, watched: QObject, event: QEvent) -> bool:  # noqa: N802
        if self._handle is not None and watched is self._handle and event.type() in _TAKE_OVER:
            logger.info("Alarm view taken over by the user")
            self.cancel()
        return False
