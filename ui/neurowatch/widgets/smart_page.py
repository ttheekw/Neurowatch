"""Smart streams: several cameras in one picture that enlarges those where
something happens (motion, or an event a plugin is set to raise).

The page lists the smart streams with their address and how each is doing, and
adds, edits and removes them. They are combined streams of the kind ``smart``
(``restream.*``), so other players open them like a camera while restreaming is
on; the Restreaming page has the server, the login and the other kinds.

As on that page, nothing is read until ``activate``, every call runs on a
worker thread, one read at a time, and ``stop`` ends the reading.
"""

from __future__ import annotations

import logging
from collections.abc import Callable
from typing import Any

from PySide6.QtCore import QEvent, Qt, QTimer, Signal
from PySide6.QtWidgets import (
    QFrame,
    QHBoxLayout,
    QLabel,
    QPushButton,
    QScrollArea,
    QVBoxLayout,
    QWidget,
)

from neurowatch.dialogs.combined_stream_dialog import CombinedStreamDialog
from neurowatch.dialogs.confirm import confirm_action
from neurowatch.ipc.auth import may
from neurowatch.models.restream import (
    MAX_STREAMS,
    CombinedStream,
    RestreamSettings,
    RestreamStatus,
    RestreamUrls,
    StreamStatus,
)
from neurowatch.theme import (
    active_colors,
    set_button_variant,
    set_label_role,
    set_status_tone,
    settings_page_stylesheet,
)
from neurowatch.utils.dialogs import run_dialog
from neurowatch.utils.threads import retire
from neurowatch.widgets.form_parts import settings_card
from neurowatch.widgets.restream_page import (
    _LIVE_WORKERS,
    CombinedRow,
    RestreamRpc,
    _client_rpc,
    _copy_to_clipboard,
    _Pager,
    _RpcWorker,
)

logger = logging.getLogger(__name__)

_TIMEOUT_S = 5.0
_STATUS_EVERY_MS = 3000
_WIDTH = 960
_PER_PAGE = 8
_KIND = "smart"
_GET = "restream.get"
_STATUS = "restream.status"
_REMOVE = "restream.remove_stream"


class SmartPage(QWidget):
    """The Smart tab."""

    #: Show the Restreaming page (its server is off).
    open_restreaming = Signal()
    changed = Signal()  # the smart streams, by this page (the video wall reads them)

    def __init__(
        self,
        endpoint: str | None = None,
        rpc: RestreamRpc | None = None,
        can_edit: Callable[[], bool] = lambda: may("admin"),
        parent: QWidget | None = None,
    ) -> None:
        super().__init__(parent)
        self.setObjectName("smartPage")
        self._rpc: RestreamRpc = rpc or _client_rpc(endpoint)
        self._can_edit = can_edit
        self._active = False
        self._closed = False
        # One call at a time, whatever it is.
        self._job: _RpcWorker | None = None
        self._settings: RestreamSettings | None = None
        self._streams: dict[str, CombinedStream] = {}
        self._formats: list[str] | None = None
        self._urls = RestreamUrls()
        self._status = RestreamStatus()
        self._page = 0
        self.rows: list[CombinedRow] = []
        self._colors = active_colors()
        self.setStyleSheet(settings_page_stylesheet("smartPage"))

        outer = QVBoxLayout(self)
        outer.setContentsMargins(24, 18, 12, 0)
        outer.setSpacing(12)
        head = QWidget()
        head.setMaximumWidth(_WIDTH)
        heading = QHBoxLayout(head)
        heading.setContentsMargins(0, 0, 0, 0)
        heading.setSpacing(16)
        titles = QVBoxLayout()
        titles.setSpacing(4)
        title = QLabel("Smart streams")
        title.setObjectName("pageTitle")
        titles.addWidget(title)
        intro = QLabel(
            "Several cameras in one picture. A camera is enlarged while it has motion or a plugin "
            "raises an event for it; choose which events in the plugin's settings."
        )
        intro.setWordWrap(True)
        set_label_role(intro, "hint")
        titles.addWidget(intro)
        heading.addLayout(titles, 1)
        self.add_button = QPushButton("Add Smart Stream")
        set_button_variant(self.add_button, "primary")
        self.add_button.clicked.connect(self._add)
        heading.addWidget(self.add_button, 0, Qt.AlignmentFlag.AlignBottom)
        outer.addWidget(head)
        self.error_label = QLabel()
        self.error_label.setWordWrap(True)
        self.error_label.setMaximumWidth(_WIDTH)
        set_status_tone(self.error_label, "error")
        self.error_label.hide()
        outer.addWidget(self.error_label)

        scroll = QScrollArea()
        scroll.setWidgetResizable(True)
        scroll.setFrameShape(QFrame.Shape.NoFrame)
        outer.addWidget(scroll, 1)
        body = QWidget()
        body.setObjectName("smartBody")
        scroll.setWidget(body)
        column = QVBoxLayout(body)
        column.setContentsMargins(0, 0, 12, 18)
        card, layout, _ = settings_card(
            "Your smart streams",
            "Each has its own address, like a camera. This computer makes one only while it is "
            "watched.",
        )
        card.setMaximumWidth(_WIDTH)
        self.off_part = QWidget()
        off = QHBoxLayout(self.off_part)
        off.setContentsMargins(0, 0, 0, 0)
        off_label = QLabel("Restreaming is off, so other players cannot open these addresses yet.")
        off_label.setWordWrap(True)
        set_status_tone(off_label, "warning")
        off.addWidget(off_label, 1)
        self.restreaming_button = QPushButton("Open Restreaming")
        set_button_variant(self.restreaming_button, "secondary")
        self.restreaming_button.clicked.connect(self.open_restreaming)
        off.addWidget(self.restreaming_button)
        self.off_part.hide()
        layout.addWidget(self.off_part)
        self.empty_label = QLabel("Reading the smart streams…")
        self.empty_label.setWordWrap(True)
        set_label_role(self.empty_label, "hint")
        layout.addWidget(self.empty_label)
        self._rows_layout = QVBoxLayout()
        self._rows_layout.setSpacing(10)
        layout.addLayout(self._rows_layout)
        self.pager = _Pager()
        self.pager.turned.connect(self._turn)
        layout.addWidget(self.pager)
        column.addWidget(card)
        column.addStretch(1)

        self._timer = QTimer(self)
        self._timer.setInterval(_STATUS_EVERY_MS)
        self._timer.timeout.connect(self._poll)
        self._update_controls()

    def changeEvent(self, event: QEvent) -> None:
        if event.type() == QEvent.Type.StyleChange and active_colors() != self._colors:
            self._colors = active_colors()
            self.setStyleSheet(settings_page_stylesheet("smartPage"))
        super().changeEvent(event)

    # -- lifecycle -----------------------------------------------------------

    def activate(self) -> None:
        """The page is shown: read the streams, then keep their status fresh."""
        if self._closed:
            return
        self._active = True
        self._timer.start()
        self._run(_GET, {})

    def stop(self) -> None:
        """The page is left: no more status reads."""
        self._active = False
        self._timer.stop()

    def shutdown(self) -> None:
        """The window closes; a running call ends by itself, unseen."""
        self.stop()
        self._closed = True
        self._let_go()

    def apply_role(self) -> None:
        """Another account signed in: forget what the last one was shown."""
        if self._closed:
            return
        self._let_go()
        self._settings = None
        self._streams = {}
        self._urls = RestreamUrls()
        self._status = RestreamStatus()
        self._show_error("")
        self._show()
        if self._active:
            self._run(_GET, {})

    def _let_go(self) -> None:
        worker, self._job = self._job, None
        if worker is None:
            return
        try:
            worker.result.disconnect(self._on_result)
        except (RuntimeError, TypeError):
            pass
        retire(worker)

    def busy(self) -> bool:
        """Whether a call to the recorder is running."""
        return self._job is not None

    # -- showing -------------------------------------------------------------

    def _show_error(self, text: str) -> None:
        self.error_label.setText(text)
        self.error_label.setVisible(bool(text))

    def _views(self) -> list[StreamStatus]:
        return [view for view in self._status.views if view.view == _KIND]

    def _show(self) -> None:
        every = self._views()
        pages = max(1, -(-len(every) // _PER_PAGE))
        self._page = min(self._page, pages - 1)
        first = self._page * _PER_PAGE
        views = every[first : first + _PER_PAGE]
        self.pager.label.setText(
            f"Smart streams {first + 1} to {first + len(views)} of {len(every)}"
        )
        self.pager.show_page(self._page, pages)
        self.pager.setVisible(pages > 1)
        urls = {view.key: view.url for view in self._urls.views}
        wanted = [(view.id, view.name, urls.get(view.id, "")) for view in views]
        if wanted != [(row.stream_id, row.name, row.url) for row in self.rows]:
            for row in self.rows:
                self._rows_layout.removeWidget(row)
                row.deleteLater()
            self.rows = []
            for view in views:
                row = CombinedRow(view, urls.get(view.id, ""))
                row.copy_button.clicked.connect(lambda _c=False, r=row: self._copy(r))
                row.edit_button.clicked.connect(lambda _c=False, r=row: self._edit(r))
                row.remove_button.clicked.connect(lambda _c=False, r=row: self._remove(r))
                self._rows_layout.addWidget(row)
                self.rows.append(row)
        for row, view in zip(self.rows, views, strict=True):
            row.show_status(view)
        loaded = self._settings is not None
        self.off_part.setVisible(loaded and bool(every) and self._status.state != "running")
        self.empty_label.setText(
            "No smart streams yet. Add one and choose its cameras."
            if loaded
            else "Reading the smart streams…"
        )
        self.empty_label.setVisible(not every)
        self._update_controls()

    def _turn(self, by: int) -> None:
        self._page = max(0, self._page + by)
        self._show()

    def _update_controls(self) -> None:
        editable = self._can_edit()
        # A status read never greys the buttons.
        ready = editable and self._settings is not None
        full = len(self._status.views) >= MAX_STREAMS
        self.add_button.setVisible(editable)
        self.add_button.setEnabled(ready and not full)
        self.add_button.setToolTip(
            f"There can be at most {MAX_STREAMS} smart and combined streams together."
            if full
            else ""
        )
        for row in self.rows:
            row.set_editable(editable, ready)

    # -- actions -------------------------------------------------------------

    def _copy(self, row: CombinedRow) -> None:
        if _copy_to_clipboard(row.url):
            row.show_copied()

    def _add(self) -> None:
        self._open(None)

    def _edit(self, row: CombinedRow) -> None:
        stream = self._streams.get(row.stream_id)
        if stream is not None:
            self._open(stream)

    def _open(self, stream: CombinedStream | None) -> None:
        settings = self._settings
        if settings is None or not self._can_edit():
            return
        dialog = CombinedStreamDialog(
            self._rpc,
            others=list(self._streams.values()),
            cameras=[(camera.camera_id, camera.name) for camera in self._urls.cameras],
            page=settings,
            base=self._urls.base or f"rtsp://{self._status.host}:{settings.port}",
            formats=self._formats,
            stream=stream,
            kinds=(_KIND,),
            parent=self,
        )
        dialog.saved.connect(self._take)
        run_dialog(dialog)

    def _remove(self, row: CombinedRow) -> None:
        if self._can_edit() and confirm_action(
            self,
            "Remove smart stream",
            f"Remove “{row.name}”?",
            confirm_text="Remove",
            destructive=True,
            informative_text="Its address stops working. Cameras and recordings are not affected.",
        ):
            # A status read may be under way: this does not wait for it.
            self._let_go()
            self._run(_REMOVE, {"id": row.stream_id})

    # -- calls ---------------------------------------------------------------

    def _poll(self) -> None:
        if self._active and self.isVisible():
            self._run(_STATUS if self._settings is not None else _GET, {})

    def _run(self, method: str, params: dict[str, Any]) -> None:
        if self._closed or self._job is not None:
            return
        worker = _RpcWorker(self._rpc, method, params, _TIMEOUT_S)
        worker.result.connect(self._on_result)
        worker.finished.connect(lambda: _LIVE_WORKERS.discard(worker))
        worker.finished.connect(worker.deleteLater)
        _LIVE_WORKERS.add(worker)
        self._job = worker
        worker.start()

    def _on_result(self, method: str, result: object) -> None:
        if self._closed:
            return
        self._job = None
        if not isinstance(result, dict):
            logger.info("%s failed: %s", method, result)
            what = "Not removed" if method == _REMOVE else "Could not read the smart streams"
            self._show_error(f"{what}: {result}")
            return
        if method != _STATUS:
            self._take(result)
            return
        self._show_error("")
        known = [(view.id, view.path) for view in self._status.views]
        self._status = RestreamStatus.from_json(result)
        if known != [(view.id, view.path) for view in self._status.views]:
            self._run(_GET, {})  # changed elsewhere
        self._show()

    def _take(self, result: dict[str, Any]) -> None:
        """Show what the recorder answered (``restream.get``, or a change)."""
        if self._closed:
            return
        self._settings = RestreamSettings.from_json(result.get("config"))
        self._status = RestreamStatus.from_json(result.get("status"))
        self._urls = RestreamUrls.from_json(result.get("urls"))
        raw = result.get("streams")
        streams = [CombinedStream.from_json(item) for item in raw] if isinstance(raw, list) else []
        self._streams = {stream.id: stream for stream in streams if stream.id}
        formats = result.get("video_formats")
        self._formats = [str(f) for f in formats] if isinstance(formats, list) else None
        self._show_error("")
        self._show()
        self.changed.emit()
