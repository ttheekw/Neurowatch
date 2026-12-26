"""The banner that asks before a camera follows its new address, and the
searches and answers behind it (``models.camera_move``).

The poll worker reads ``camera.relocate.list`` every few seconds and hands it
to :meth:`CameraMoveController.update`; the banner shows the oldest waiting
suggestion with Update Address and Dismiss. "Find Camera" on an offline
camera runs ``camera.relocate.find`` on a worker, so the window never waits
for the network.
"""

from __future__ import annotations

import logging
from collections.abc import Callable, Sequence
from typing import Any

from PySide6.QtCore import QObject, Signal
from PySide6.QtWidgets import QFrame, QHBoxLayout, QLabel, QPushButton, QWidget

from neurowatch.ipc.sync_client import SyncIpcClient
from neurowatch.models.camera_move import (
    APPLY_TIMEOUT_S,
    FIND_TIMEOUT_S,
    METHOD_APPLY,
    METHOD_DISMISS,
    METHOD_FIND,
    AppliedMove,
    FindResult,
    MoveList,
    MoveSuggestion,
    error_text,
    find_summary,
    params,
)
from neurowatch.utils.threads import Worker, retire

logger = logging.getLogger(__name__)

#: (parent, title, text, kind) → shows a message.
Notify = Callable[[QWidget | None, str, str, str], None]
#: (method, params, timeout) → the call's result; raises on failure.
Call = Callable[[str, dict[str, Any], float], Any]


class CameraMoveNotice(QFrame):
    """ "Camera 'Lobby' moved to 192.168.1.80. Update address?" with
    Update Address and Dismiss; hidden while nothing waits."""

    apply_requested = Signal(str, str)  # camera_id, new_ip
    dismiss_requested = Signal(str, str)  # camera_id, new_ip

    def __init__(self, parent: QWidget | None = None) -> None:
        super().__init__(parent)
        self.setObjectName("cameraMoveNotice")
        self.setAccessibleName("Camera address changed")
        self.setStyleSheet(
            "QFrame#cameraMoveNotice { background: #1e293b; border-bottom: 1px solid #f59e0b; }"
            "QFrame#cameraMoveNotice QLabel { color: #fde68a; }"
        )
        layout = QHBoxLayout(self)
        layout.setContentsMargins(10, 4, 10, 4)
        layout.setSpacing(8)
        self._label = QLabel()
        self._label.setObjectName("cameraMoveText")
        self._label.setWordWrap(True)
        layout.addWidget(self._label, stretch=1)
        self._more = QLabel()
        self._more.setObjectName("cameraMoveMore")
        layout.addWidget(self._more)
        self.update_button = QPushButton("Update Address")
        self.update_button.setObjectName("cameraMoveUpdate")
        self.update_button.setDefault(True)
        self.update_button.clicked.connect(self._on_update)
        layout.addWidget(self.update_button)
        self.dismiss_button = QPushButton("Dismiss")
        self.dismiss_button.setObjectName("cameraMoveDismiss")
        self.dismiss_button.clicked.connect(self._on_dismiss)
        layout.addWidget(self.dismiss_button)
        self._shown: MoveSuggestion | None = None
        self._waiting: tuple[MoveSuggestion, ...] = ()
        self._busy = False
        self._searching: tuple[str, ...] = ()
        self.hide()

    @property
    def shown(self) -> MoveSuggestion | None:
        """The suggestion the banner asks about now."""
        return self._shown

    def text(self) -> str:
        return self._label.text()

    def set_pending(self, pending: Sequence[MoveSuggestion]) -> None:
        """The suggestions waiting now (none: hidden). The oldest is asked first."""
        waiting = tuple(sorted(pending, key=lambda s: (s.detected_at, s.camera_name)))
        if waiting == self._waiting:
            return
        self._waiting = waiting
        first = waiting[0] if waiting else None
        if first != self._shown:
            self._busy = False
        self._shown = first
        self._render()

    def set_searching(self, names: Sequence[str]) -> None:
        """Cameras searched for on request now: said while nothing waits."""
        self._searching = tuple(names)
        self._render()

    def _render(self) -> None:
        first = self._shown
        self.update_button.setVisible(first is not None)
        self.dismiss_button.setVisible(first is not None)
        if first is None:
            self._more.clear()
            self._more.hide()
            if self._searching:
                quoted = ", ".join(f"'{name}'" for name in self._searching)
                self._label.setText(f"Searching the network for {quoted}…")
                self.setToolTip("")
                self.show()
                return
            self._label.clear()
            self.setToolTip("")
            self.hide()
            return
        waiting = self._waiting
        self._label.setText(first.prompt())
        self.setToolTip(first.detail())
        self.setAccessibleDescription(f"{first.prompt()} {first.detail()}")
        others = len(waiting) - 1
        self._more.setText(f"+{others} more" if others else "")
        self._more.setVisible(bool(others))
        self._sync_buttons()
        self.show()

    def set_busy(self, busy: bool) -> None:
        """While an answer is sent, the buttons wait."""
        self._busy = busy
        self._sync_buttons()

    def _sync_buttons(self) -> None:
        self.update_button.setEnabled(not self._busy)
        self.dismiss_button.setEnabled(not self._busy)

    def _on_update(self) -> None:
        if self._shown is not None and not self._busy:
            self.apply_requested.emit(self._shown.camera_id, self._shown.new_ip)

    def _on_dismiss(self) -> None:
        if self._shown is not None and not self._busy:
            self.dismiss_requested.emit(self._shown.camera_id, self._shown.new_ip)


def _ipc_call(endpoint: str | None) -> Call:
    def call(method: str, body: dict[str, Any], timeout: float) -> Any:
        return SyncIpcClient(endpoint=endpoint).call(method, body, timeout=timeout)

    return call


class _RelocateWorker(Worker):
    """One relocate call off the GUI thread."""

    done = Signal(object)  # the result, or the exception

    def __init__(self, call: Call, method: str, body: dict[str, Any], timeout: float) -> None:
        super().__init__()
        self._call = call
        self._method = method
        self._body = body
        self._timeout = timeout

    def run(self) -> None:
        try:
            result = self._call(self._method, self._body, self._timeout)
        except Exception as exc:  # reported, never raised in Qt
            self.done.emit(exc)
        else:
            self.done.emit(result)


def _show(parent: QWidget | None, title: str, text: str, kind: str) -> None:
    from neurowatch.dialogs.message import show_message

    show_message(parent, title, text, kind=kind)


class CameraMoveController(QObject):
    """Feeds the banner from the poll, and sends its answers and searches.

    ``reload`` runs when the recorder moved a camera (its configuration
    changed): the window reads the cameras again.
    """

    #: A search started or ended for a camera (camera_id, searching).
    find_running = Signal(str, bool)

    def __init__(
        self,
        notice: CameraMoveNotice,
        *,
        reload: Callable[[], object],
        endpoint: str | None = None,
        parent: QWidget | None = None,
        call: Call | None = None,
        notify: Notify | None = None,
    ) -> None:
        super().__init__(parent)
        self._notice = notice
        self._reload = reload
        self._window = parent
        self._call = call or _ipc_call(endpoint)
        self._notify = notify or _show
        self._revision: int | None = None
        # Moves this desktop made itself and reloaded for already: the
        # revision they add is not reloaded for again.
        self._absorb = 0
        self._answer: _RelocateWorker | None = None
        self._finds: dict[str, _RelocateWorker] = {}
        self._names: dict[str, str] = {}  # camera searched for → its name
        self._closed = False
        self._list = MoveList()
        notice.apply_requested.connect(self.apply)
        notice.dismiss_requested.connect(self.dismiss)

    @property
    def moves(self) -> MoveList:
        return self._list

    def searching(self, camera_id: str) -> bool:
        return camera_id in self._finds

    def update(self, raw: object) -> None:
        """A ``camera.relocate.list`` answer (None: not read this time)."""
        if self._closed or raw is None:
            return
        moves = MoveList.from_dict(raw)
        self._list = moves
        previous = self._revision
        self._revision = moves.revision
        changed = previous is not None and moves.revision != previous
        if changed and previous is not None and 0 < moves.revision - previous <= self._absorb:
            changed = False
        if previous is not None and moves.revision != previous:
            self._absorb = 0
        if self._answer is None:
            self._notice.set_pending(moves.pending)
        if changed:
            logger.info("The recorder moved a camera; reloading the cameras")
            self._reload()

    def apply(self, camera_id: str, new_ip: str) -> None:
        """Update Address: the recorder moves the camera (same id, new host)."""
        self._answer_with(METHOD_APPLY, camera_id, new_ip, APPLY_TIMEOUT_S)

    def dismiss(self, camera_id: str, new_ip: str) -> None:
        """Dismiss: not asked again for this camera at this address."""
        self._answer_with(METHOD_DISMISS, camera_id, new_ip, APPLY_TIMEOUT_S)

    def _answer_with(self, method: str, camera_id: str, new_ip: str, timeout: float) -> None:
        if self._closed or self._answer is not None:
            return
        self._notice.set_busy(True)
        worker = _RelocateWorker(self._call, method, params(camera_id, new_ip), timeout)
        worker.done.connect(
            lambda result, m=method, c=camera_id, ip=new_ip: self._on_answered(m, c, ip, result)
        )
        self._answer = worker
        worker.start()

    def _on_answered(self, method: str, camera_id: str, new_ip: str, result: object) -> None:
        self._answer = None
        if self._closed:
            return
        self._notice.set_busy(False)
        if isinstance(result, Exception):
            logger.warning("%s for %s failed: %s", method, camera_id, error_text(result))
            self._notify(
                self._window,
                "Update Address" if method == METHOD_APPLY else "Dismiss",
                error_text(result),
                "error",
            )
            if method == METHOD_APPLY:
                # The recorder dropped a suggestion it could not apply.
                self._drop(camera_id, new_ip)
            return
        self._drop(camera_id, new_ip)
        if method == METHOD_APPLY:
            applied = AppliedMove.from_dict(result)
            if applied is not None:
                logger.info(applied.describe())
            self._absorb += 1
            self._reload()

    def _drop(self, camera_id: str, new_ip: str) -> None:
        """Hide an answered suggestion until the next poll says otherwise."""
        left = tuple(s for s in self._list.pending if s.key != (camera_id, new_ip))
        self._list = MoveList(pending=left, moved=self._list.moved, revision=self._list.revision)
        self._notice.set_pending(left)

    def find(self, camera_id: str, camera_name: str = "") -> bool:
        """Search the network for one offline camera. False: one runs already."""
        if self._closed or camera_id in self._finds:
            return False
        worker = _RelocateWorker(self._call, METHOD_FIND, params(camera_id), FIND_TIMEOUT_S)
        worker.done.connect(lambda result, c=camera_id, n=camera_name: self._on_found(c, n, result))
        self._finds[camera_id] = worker
        self._names[camera_id] = camera_name or camera_id
        self._notice.set_searching(list(self._names.values()))
        self.find_running.emit(camera_id, True)
        worker.start()
        return True

    def _on_found(self, camera_id: str, camera_name: str, result: object) -> None:
        self._finds.pop(camera_id, None)
        self._names.pop(camera_id, None)
        if self._closed:
            return
        self._notice.set_searching(list(self._names.values()))
        self.find_running.emit(camera_id, False)
        title = f"Find Camera — {camera_name}" if camera_name else "Find Camera"
        if isinstance(result, Exception):
            self._notify(self._window, title, error_text(result), "error")
            return
        found = FindResult.from_dict(result)
        if found is None:
            self._notify(
                self._window, title, "The recorder sent an answer not understood.", "error"
            )
            return
        if found.suggests:
            # Asked in the banner, with the same buttons as a background find.
            suggestion = MoveSuggestion(
                camera_id=camera_id,
                camera_name=camera_name or camera_id,
                old_ip="",
                new_ip=found.new_ip,
                matched_by=found.matched_by,
                detected_at=max((s.detected_at for s in self._list.pending), default=0) + 1,
            )
            pending = tuple(s for s in self._list.pending if s.camera_id != camera_id)
            self._list = MoveList(
                pending=(*pending, suggestion), moved=self._list.moved, revision=self._list.revision
            )
            if self._answer is None:
                self._notice.set_pending(self._list.pending)
        if found.moved:
            self._absorb += 1
            self._reload()
        self._notify(self._window, title, find_summary(found, camera_name), found.kind)

    def shutdown(self) -> None:
        """The window closes: let running calls finish on their own."""
        self._closed = True
        retire(self._answer)
        self._answer = None
        for worker in self._finds.values():
            retire(worker)
        self._finds.clear()
