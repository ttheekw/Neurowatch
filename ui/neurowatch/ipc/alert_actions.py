"""Alert actions the app takes in one tap: snooze a camera's alerts, ask why
an event did or did not alert, and add or remove an ignore spot.

Every call runs on a worker thread; nothing here waits on the GUI thread or
shows a dialog. A failure is logged and reported through a signal, for the
caller to show quietly (or not at all). These only change whether alerts are
sent: recording, events and live view are not affected.
"""

from __future__ import annotations

import logging
import time
from collections.abc import Callable
from typing import Any

from PySide6.QtCore import QObject, QTimer, Signal

from neurowatch.ipc.sync_client import SyncIpcClient
from neurowatch.models.alerts import (
    SNOOZE_SEC,
    IgnoreSpot,
    explanation_text,
    parse_ignore_spots,
    parse_snoozes,
)
from neurowatch.utils.threads import Worker, retire

logger = logging.getLogger(__name__)

#: A timer counts at most this long at a time (the clock may be changed).
_LONGEST_WAIT_MS = 3_600_000


class AlertCall(Worker):
    """One ``alerts.*`` call; ``done`` carries the result or the Exception."""

    done = Signal(object)

    def __init__(self, endpoint: str | None, method: str, params: dict[str, Any]) -> None:
        super().__init__()
        self._endpoint = endpoint
        self.method = method
        self._params = params

    def run(self) -> None:
        try:
            result: object = SyncIpcClient(endpoint=self._endpoint).call(self.method, self._params)
        except Exception as exc:  # the caller shows it, quietly
            result = exc
        self.done.emit(result)


class AlertActions(QObject):
    """Snoozes, explanations and ignore spots for the whole window."""

    #: ``{camera_id: until_ms}``, after any change or refresh.
    snoozes_changed = Signal(object)
    #: ``list[IgnoreSpot]``, after any change or refresh.
    ignore_spots_changed = Signal(object)
    #: Whether the recorder explains alerts (and keeps snoozes and spots).
    support_changed = Signal(bool)
    #: (event id, the explanation text or the Exception).
    explained = Signal(int, object)
    #: (event id, the saved IgnoreSpot or the Exception).
    spot_added = Signal(int, object)
    #: A change was refused or the recorder could not be reached.
    failed = Signal(str)

    def __init__(self, endpoint: str | None, parent: QObject | None = None) -> None:
        super().__init__(parent)
        self._endpoint = endpoint
        self._workers: set[AlertCall] = set()
        self.supported = False
        self.snoozes: dict[str, int] = {}
        self.ignore_spots: list[IgnoreSpot] = []
        #: Runs out with the snooze that ends next, so "Unsnooze" goes away.
        self._ends = QTimer(self)
        self._ends.setSingleShot(True)
        self._ends.timeout.connect(self._drop_ended)

    # ------------------------------------------------------------------

    def refresh(self) -> None:
        """Read what the recorder supports, its snoozes and its spots."""
        self._call("alerts.get", {}, self._on_settings)

    def snooze(self, camera_id: str, duration_sec: int = SNOOZE_SEC) -> None:
        if camera_id:
            params = {"camera_id": camera_id, "duration_sec": int(duration_sec)}
            self._call("alerts.snooze", params, self._on_lists)

    def unsnooze(self, camera_id: str) -> None:
        if camera_id:
            self._call("alerts.unsnooze", {"camera_id": camera_id}, self._on_lists)

    def explain(self, event_id: int) -> None:
        def done(result: object) -> None:
            text: object = result if isinstance(result, Exception) else explanation_text(result)
            self.explained.emit(event_id, text)

        self._call("alerts.explain", {"event_id": int(event_id)}, done, quiet=True)

    def add_ignore_spot(self, spot: IgnoreSpot, event_id: int = 0) -> None:
        def done(result: object) -> None:
            if isinstance(result, Exception):
                self.spot_added.emit(event_id, result)
                return
            self._on_lists(result)
            saved = IgnoreSpot.from_dict(result.get("spot")) if isinstance(result, dict) else None
            self.spot_added.emit(event_id, saved or spot)

        self._call("alerts.add_ignore_spot", spot.to_params(), done, quiet=True)

    def remove_ignore_spot(self, spot_id: str, camera_id: str) -> None:
        params = {"id": spot_id, "camera_id": camera_id}
        self._call("alerts.remove_ignore_spot", params, self._on_lists)

    def shutdown(self) -> None:
        """The window closes: let go of calls still running."""
        self._ends.stop()
        for worker in list(self._workers):
            try:
                worker.done.disconnect()
            except (RuntimeError, TypeError):
                pass
            retire(worker)
        self._workers.clear()

    # ------------------------------------------------------------------

    def _call(
        self,
        method: str,
        params: dict[str, Any],
        handle: Callable[[object], None],
        *,
        quiet: bool = False,
    ) -> None:
        worker = AlertCall(self._endpoint, method, params)

        def done(result: object) -> None:
            if isinstance(result, Exception):
                logger.debug("%s failed: %s", method, result)
                if quiet:
                    handle(result)
                elif method != "alerts.get":
                    self.failed.emit(str(result))
                return
            handle(result)

        worker.done.connect(done)
        worker.finished.connect(lambda: self._workers.discard(worker))
        worker.finished.connect(worker.deleteLater)
        self._workers.add(worker)
        worker.start()

    def _on_settings(self, result: object) -> None:
        supported = isinstance(result, dict) and result.get("explain_supported") is True
        if supported != self.supported:
            self.supported = supported
            self.support_changed.emit(supported)
        if supported:
            self._on_lists(result)

    def _drop_ended(self) -> None:
        """Forget snoozes that ended, tell the views, and wait for the next."""
        now = time.time() * 1000
        self.snoozes = {camera: until for camera, until in self.snoozes.items() if until > now}
        self.snoozes_changed.emit(dict(self.snoozes))
        if self.snoozes:
            left = min(self.snoozes.values()) - now
            self._ends.start(int(min(left, _LONGEST_WAIT_MS)) + 50)
        else:
            self._ends.stop()

    def _on_lists(self, result: object) -> None:
        if not isinstance(result, dict):
            return
        if "snoozes" in result:
            self.snoozes = parse_snoozes(result.get("snoozes"))
            self._drop_ended()
        if "ignore_spots" in result:
            self.ignore_spots = parse_ignore_spots(result.get("ignore_spots"))
            self.ignore_spots_changed.emit(list(self.ignore_spots))
