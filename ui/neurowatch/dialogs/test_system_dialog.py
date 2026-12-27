"""Test My System: ask the recorder whether every camera recorded, and say
the answer in plain words.

The check runs in the recorder as a background job (``recording.proof.start``);
this dialog only starts it, reads its progress (``recording.proof.status``)
every moment on a worker thread, and shows the report: a headline judged by
how much was missed, the drive, the oldest recording and alert delivery, and a
row per camera with a bar of what was recorded and missed. Exact times, the
schedule and the camera's clock are behind each row's Details. Open in
Playback asks the window to show that camera's footage.

No call to the recorder runs on the Qt main thread. A recorder may have 256
cameras: only one page of rows exists at a time.
"""

from __future__ import annotations

import logging
from functools import partial
from typing import Any

from PySide6.QtCore import QRectF, QSize, Qt, QThread, QTimer, Signal
from PySide6.QtGui import QColor, QPainter, QPainterPath, QPaintEvent
from PySide6.QtWidgets import (
    QButtonGroup,
    QComboBox,
    QDialog,
    QFrame,
    QGridLayout,
    QHBoxLayout,
    QLabel,
    QLineEdit,
    QProgressBar,
    QPushButton,
    QScrollArea,
    QSizePolicy,
    QVBoxLayout,
    QWidget,
)

from neurowatch.models.daily_proof import (
    WINDOWS,
    CameraProof,
    DigestOutcome,
    ProofJob,
    ProofReport,
)
from neurowatch.models.proof_words import (
    BAD,
    GOOD,
    WARN,
    CameraLine,
    Tile,
    camera_lines,
    details,
    missed,
    overview,
    tiles,
)
from neurowatch.theme import (
    active_colors,
    apply_dialog_theme,
    set_button_variant,
    set_label_role,
    set_status_tone,
)
from neurowatch.utils import recorder_time
from neurowatch.utils.screens import screen_of
from neurowatch.widgets.daily_proof_panel import ProofRpc, ProofRpcWorker, client_rpc
from neurowatch.widgets.pager import Pager
from neurowatch.widgets.window_chrome import install_dialog_chrome, resize_window

logger = logging.getLogger(__name__)

_TIMEOUT_S = 5.0
#: The recorder gives up on a digest's channels after 20 s.
_SEND_TIMEOUT_S = 25.0
_POLL_MS = 700

# Workers outlive a closed dialog; keep them referenced until done.
_LIVE_WORKERS: set[QThread] = set()

_SIZE = QSize(920, 780)
#: GNOME maximizes a window that takes more of the screen than this.
_SCREEN_SHARE = 0.75
#: Cameras on one page, and with how many there is a search box and filters.
PAGE_SIZE = 20
_TOOLS_ABOVE = 8
#: Filter → (its label, the tones it shows).
FILTERS: dict[str, tuple[str, tuple[str, ...] | None]] = {
    "all": ("All", None),
    "attention": ("Needs attention", (BAD, WARN)),
    "full": ("Recorded fully", (GOOD,)),
}


def _text(text: str = "", role: str = "") -> QLabel:
    label = QLabel(text)
    label.setTextFormat(Qt.TextFormat.PlainText)
    label.setWordWrap(True)
    if role:
        set_label_role(label, role)
    return label


class _RecordedBar(QWidget):
    """The period from left to right: what was recorded, and what was missed."""

    def __init__(self, missing: tuple[tuple[float, float], ...], words: str) -> None:
        super().__init__()
        self.missing = missing
        self.setFixedHeight(8)
        self.setSizePolicy(QSizePolicy.Policy.Expanding, QSizePolicy.Policy.Fixed)
        self.setAccessibleName(words or "Recorded fully")

    def paintEvent(self, event: QPaintEvent) -> None:
        colors = active_colors()
        painter = QPainter(self)
        painter.setRenderHint(QPainter.RenderHint.Antialiasing)
        shape = QPainterPath()
        shape.addRoundedRect(QRectF(self.rect()), 4, 4)
        painter.setClipPath(shape)
        painter.fillRect(self.rect(), QColor(colors.success))
        for start, end in self.missing:
            # A short gap is still seen.
            width = max(2.0, (end - start) * self.width())
            left = min(start * self.width(), self.width() - width)
            painter.fillRect(QRectF(left, 0, width, self.height()), QColor(colors.error))


class _CameraRow(QFrame):
    """One camera: how it recorded, a bar of the period, and its details."""

    play = Signal(str, object)

    def __init__(self, camera: CameraProof, line: CameraLine, report: ProofReport) -> None:
        super().__init__()
        self.setObjectName("settingsCard")
        self._camera, self._report = camera, report
        self.camera_id = camera.id
        layout = QVBoxLayout(self)
        layout.setContentsMargins(14, 8, 8, 8)
        layout.setSpacing(4)
        top = QHBoxLayout()
        top.setSpacing(8)
        name = _text(line.name, "emphasis")
        top.addWidget(name, 1)
        self.badge = QLabel(line.label)
        self.badge.setObjectName("proofBadge")
        set_status_tone(self.badge, line.tone)
        top.addWidget(self.badge, 0, Qt.AlignmentFlag.AlignVCenter)
        moment = camera.preview_moment()
        self.play_button = QPushButton("Open in Playback")
        set_button_variant(self.play_button, "ghost")
        self.play_button.setAccessibleName(f"Open {line.name} in Playback")
        self.play_button.setVisible(moment is not None)
        self.play_button.clicked.connect(lambda: self.play.emit(camera.id, moment))
        top.addWidget(self.play_button)
        self.details_button = QPushButton("Details")
        self.details_button.setCheckable(True)
        self.details_button.setAccessibleName(f"Details of {line.name}")
        set_button_variant(self.details_button, "ghost")
        self.details_button.toggled.connect(self._show_details)
        top.addWidget(self.details_button)
        layout.addLayout(top)
        said = " ".join(filter(None, (line.text, *line.notes)))
        self.sentence = _text(said)
        self.sentence.setVisible(bool(said))
        layout.addWidget(self.sentence)
        missing = missed(camera, report)
        self.bar = None if missing is None else _RecordedBar(missing, said)
        if self.bar is not None:
            holder = QHBoxLayout()
            holder.setContentsMargins(0, 2, 6, 4)
            holder.addWidget(self.bar)
            layout.addLayout(holder)
        self.details: QWidget | None = None

    def _show_details(self, shown: bool) -> None:
        """Made when first opened: a camera may have hundreds of gaps."""
        if self.details is None:
            self.details = QWidget()
            self.details.setObjectName("proofBody")
            # Not a form layout: it gives a wrapped text the width it likes best.
            grid = QGridLayout(self.details)
            grid.setContentsMargins(0, 4, 6, 4)
            grid.setHorizontalSpacing(16)
            grid.setColumnStretch(1, 1)
            for at, (what, value) in enumerate(details(self._camera, self._report)):
                title = QLabel(what)
                set_label_role(title, "hint")
                grid.addWidget(title, at, 0, Qt.AlignmentFlag.AlignTop)
                grid.addWidget(_text(value), at, 1)
            layout = self.layout()
            assert layout is not None
            layout.addWidget(self.details)
        self.details.setVisible(shown)


class _TileCard(QFrame):
    def __init__(self, title: str) -> None:
        super().__init__()
        self.setObjectName("settingsCard")
        layout = QVBoxLayout(self)
        layout.setContentsMargins(14, 8, 14, 8)
        layout.setSpacing(2)
        layout.addWidget(_text(title, "hint"))
        self.value = _text("—")
        self.value.setObjectName("proofValue")
        layout.addWidget(self.value)
        self.detail = _text("", "hint")
        self.detail.hide()
        layout.addWidget(self.detail)
        layout.addStretch(1)

    def show_tile(self, tile: Tile) -> None:
        self.value.setText(tile.value)
        if tile.tone in (BAD, WARN):
            set_status_tone(self.value, tile.tone)
        else:
            self.value.setProperty("tone", None)
            self.value.style().unpolish(self.value)
            self.value.style().polish(self.value)
        self.detail.setText(tile.detail)
        self.detail.setVisible(bool(tile.detail))


class TestSystemDialog(QDialog):
    """Starts a check on opening; Run Again, Cancel and Send Test Digest."""

    #: camera id, moment (ms): open this camera at this moment in Playback.
    preview_requested = Signal(str, object)  # epoch milliseconds exceed Qt int32

    def __init__(
        self,
        endpoint: str | None,
        parent: QWidget | None = None,
        *,
        rpc: ProofRpc | None = None,
        start: bool = True,
        poll_ms: int = _POLL_MS,
    ) -> None:
        super().__init__(parent)
        self._rpc: ProofRpc = rpc or client_rpc(endpoint)
        self._job_id: int | None = None
        self._running = False
        self._sending = False
        self._closed = False
        self._report: ProofReport | None = None
        self._lines: list[CameraLine] = []
        self._page = 0
        self._filter = "all"
        self.rows: dict[str, _CameraRow] = {}
        self.setWindowTitle("Test My System")
        self.setMinimumSize(620, 460)
        apply_dialog_theme(self)
        layout = install_dialog_chrome(self, "Test My System", resizable=True)
        layout.setSpacing(10)
        layout.addWidget(
            _text(
                "Did every camera record, is the drive healthy, and do alerts get through? "
                "Recording and live view carry on while this checks.",
                "hint",
            )
        )

        controls = QHBoxLayout()
        self.window_box = QComboBox()
        self.window_box.setAccessibleName("Period to check")
        for key, label in WINDOWS:
            self.window_box.addItem(label, key)
        controls.addWidget(self.window_box)
        self.run_button = QPushButton("Check Again")
        set_button_variant(self.run_button, "primary")
        self.run_button.clicked.connect(self.start_check)
        controls.addWidget(self.run_button)
        self.cancel_button = QPushButton("Cancel")
        set_button_variant(self.cancel_button, "ghost")
        self.cancel_button.clicked.connect(self.cancel_check)
        controls.addWidget(self.cancel_button)
        self.stage_label = _text("", "hint")
        controls.addWidget(self.stage_label, 1)
        layout.addLayout(controls)

        self.progress = QProgressBar()
        self.progress.setRange(0, 100)
        self.progress.setTextVisible(False)
        self.progress.setMaximumHeight(8)
        layout.addWidget(self.progress)

        # One thing scrolls: the answer with every camera under it.
        self.scroll_area = QScrollArea()
        self.scroll_area.setObjectName("proofScroll")
        self.scroll_area.setWidgetResizable(True)
        self.scroll_area.setFrameShape(QFrame.Shape.NoFrame)
        self.scroll_area.setHorizontalScrollBarPolicy(Qt.ScrollBarPolicy.ScrollBarAlwaysOff)
        body = QWidget()
        body.setObjectName("proofBody")
        self._body = QVBoxLayout(body)
        self._body.setContentsMargins(0, 0, 4, 0)
        self._body.setSpacing(10)
        self.scroll_area.setWidget(body)
        layout.addWidget(self.scroll_area, 1)

        self.banner = QFrame()
        self.banner.setObjectName("settingsCard")
        banner_layout = QVBoxLayout(self.banner)
        banner_layout.setContentsMargins(14, 12, 14, 12)
        self.headline_label = _text("Starting the check…")
        self.headline_label.setObjectName("proofHeadline")
        set_status_tone(self.headline_label, "muted")
        banner_layout.addWidget(self.headline_label)
        self.summary_label = _text()
        self.summary_label.hide()
        banner_layout.addWidget(self.summary_label)
        self.period_label = _text("", "hint")
        self.period_label.hide()
        banner_layout.addWidget(self.period_label)
        self._body.addWidget(self.banner)

        self._tiles = QWidget()
        self._tiles.setObjectName("proofBody")
        tile_row = QHBoxLayout(self._tiles)
        tile_row.setContentsMargins(0, 0, 0, 0)
        tile_row.setSpacing(10)
        self.drive_tile = _TileCard("Recording drive")
        self.oldest_tile = _TileCard("Recordings go back")
        self.alerts_tile = _TileCard("Alerts")
        for tile in (self.drive_tile, self.oldest_tile, self.alerts_tile):
            tile_row.addWidget(tile, 1)
        self._tiles.hide()
        self._body.addWidget(self._tiles)
        self._build_cameras()
        self._body.addStretch(1)

        bottom = QHBoxLayout()
        self.digest_label = _text("", "hint")
        bottom.addWidget(self.digest_label, 1)
        self.send_button = QPushButton("Send to My Alerts")
        set_button_variant(self.send_button, "secondary")
        self.send_button.clicked.connect(self.send_digest)
        bottom.addWidget(self.send_button)
        close = QPushButton("Close")
        close.clicked.connect(self.close)
        bottom.addWidget(close)
        layout.addLayout(bottom)
        self._open_size()

        self._poll = QTimer(self)
        self._poll.setSingleShot(True)
        self._poll.setInterval(poll_ms)
        self._poll.timeout.connect(self._read_status)
        self._update_controls()
        if start:
            self.start_check()
        else:
            self._call("recording.proof.last_report", {}, _TIMEOUT_S)

    def _open_size(self) -> None:
        screen = screen_of(self)
        if screen is None:
            return
        free = screen.availableGeometry()
        size = QSize(
            min(_SIZE.width(), int(free.width() * _SCREEN_SHARE)),
            min(_SIZE.height(), int(free.height() * _SCREEN_SHARE)),
        )
        resize_window(self, size.expandedTo(self.minimumSizeHint()))

    def _build_cameras(self) -> None:
        self._cameras = QWidget()
        self._cameras.setObjectName("proofBody")
        column = QVBoxLayout(self._cameras)
        column.setContentsMargins(0, 0, 0, 0)
        column.setSpacing(8)
        self.legend_label = _text("", "hint")
        column.addWidget(self.legend_label)
        self.tools = QWidget()
        self.tools.setObjectName("proofBody")
        row = QHBoxLayout(self.tools)
        row.setContentsMargins(0, 0, 0, 0)
        row.setSpacing(6)
        self.search = QLineEdit()
        self.search.setPlaceholderText("Find a camera")
        self.search.setAccessibleName("Find a camera")
        self.search.setClearButtonEnabled(True)
        self.search.setMaximumWidth(260)
        self._search_timer = QTimer(self)
        self._search_timer.setSingleShot(True)
        self._search_timer.setInterval(150)
        self._search_timer.timeout.connect(self._first_page)
        self.search.textChanged.connect(lambda _text: self._search_timer.start())
        row.addWidget(self.search, 1)
        group = QButtonGroup(self)
        self.filters: dict[str, QPushButton] = {}
        for key, (label, _tones) in FILTERS.items():
            button = QPushButton(label)
            button.setCheckable(True)
            button.setChecked(key == self._filter)
            set_button_variant(button, "secondary")
            button.clicked.connect(partial(self.choose, key))
            group.addButton(button)
            self.filters[key] = button
            row.addWidget(button)
        row.addStretch(1)
        column.addWidget(self.tools)
        self._row_layout = QVBoxLayout()
        self._row_layout.setSpacing(6)
        column.addLayout(self._row_layout)
        self.none_label = _text("No camera matches.", "hint")
        column.addWidget(self.none_label)
        self.pager = Pager()
        self.pager.turned.connect(self._turn_page)
        column.addWidget(self.pager)
        self._cameras.hide()
        self._body.addWidget(self._cameras)

    # -- public ---------------------------------------------------------------

    def report(self) -> ProofReport | None:
        return self._report

    def window_choice(self) -> str:
        return str(self.window_box.currentData())

    def start_check(self) -> None:
        if self._running:
            return
        self._running = True
        self.progress.setValue(0)
        self.stage_label.setText("Starting…")
        if self._report is None:
            self._say("Checking…", "info")
        self._update_controls()
        self._call(
            "recording.proof.start",
            {"window": self.window_choice(), "verify_playback": True, "check_clocks": True},
            _TIMEOUT_S,
        )

    def cancel_check(self) -> None:
        if not self._running:
            return
        self.stage_label.setText("Cancelling…")
        params: dict[str, Any] = {} if self._job_id is None else {"job_id": self._job_id}
        self._call("recording.proof.cancel", params, _TIMEOUT_S)

    def send_digest(self) -> None:
        if self._sending or self._report is None:
            return
        self._sending = True
        self.digest_label.setText("Sending the digest…")
        self._update_controls()
        self._call("recording.proof.send_digest", {}, _SEND_TIMEOUT_S)

    # -- showing --------------------------------------------------------------

    def _update_controls(self) -> None:
        self.window_box.setEnabled(not self._running)
        self.run_button.setEnabled(not self._running)
        self.run_button.setText("Checking…" if self._running else "Check Again")
        self.cancel_button.setEnabled(self._running)
        self.cancel_button.setVisible(self._running)
        self.progress.setVisible(self._running)
        channels = self._report is not None and self._report.alerts.state != "no_channels"
        self.send_button.setEnabled(channels and not self._sending)
        self.send_button.setToolTip(
            "No alerts are set up yet, so there is nowhere to send this."
            if self._report is not None and not channels
            else "Sends this result where your alerts go, marked as a test."
        )

    def _say(self, headline: str, tone: str, lines: str = "") -> None:
        self.headline_label.setText(headline)
        set_status_tone(self.headline_label, tone)
        self.summary_label.setText(lines)
        self.summary_label.setVisible(bool(lines))

    def _show_job(self, job: ProofJob) -> None:
        self._job_id = job.id
        if job.running:
            self.progress.setValue(int(job.progress * 100))
            self.stage_label.setText(job.stage or "Checking…")
            self._poll.start()
            return
        self._running = False
        if job.state == "done" and job.report is not None:
            self.stage_label.setText("")
            self._show_report(job.report)
        elif job.state == "cancelled":
            self.stage_label.setText("The check was cancelled.")
            if self._report is None:
                self._say("Not checked", "muted")
        else:
            self.stage_label.setText("")
            self._forget_report()
            self._say(
                "The check could not finish", "error", job.error or "The recorder did not say why."
            )
        if job.digest is not None:
            self._show_digest(job.digest)
        self._update_controls()

    def _forget_report(self) -> None:
        """A failed check: an older answer under its error would mislead."""
        self._report = None
        self.period_label.hide()
        self._tiles.hide()
        self._cameras.hide()

    def _show_report(self, report: ProofReport) -> None:
        self._report = report
        said = overview(report)
        self._say(said.headline, said.tone, "\n".join(said.lines))
        made = recorder_time.format_ms(report.generated_at_ms, "%d %b %H:%M", "")
        period = report.window_label or ("Yesterday" if report.window == "yesterday" else "")
        self.period_label.setText(
            ", ".join(filter(None, (period, f"checked {made}" if made else "")))
        )
        self.period_label.setVisible(bool(self.period_label.text()))
        for card, tile in zip(
            (self.drive_tile, self.oldest_tile, self.alerts_tile), tiles(report), strict=True
        ):
            card.show_tile(tile)
        self._tiles.show()
        self._lines = camera_lines(report)
        for key, (label, _tones) in FILTERS.items():
            count = len(self._matching(key, ""))
            self.filters[key].setText(f"{label} ({count})")
            self.filters[key].setVisible(count > 0 or key == self._filter)
        self.tools.setVisible(len(self._lines) > _TOOLS_ABOVE)
        if len(self._lines) <= _TOOLS_ABOVE:
            self.search.clear()
            self._filter = "all"
        self.legend_label.setText(
            "Each bar is the whole time checked, oldest on the left: green was recorded, "
            "red was missed."
        )
        self.legend_label.setVisible(any(missed(c, report) is not None for c in report.cameras))
        self._cameras.setVisible(bool(self._lines))
        self._first_page()
        self._update_controls()

    # -- the cameras ----------------------------------------------------------

    def choose(self, key: str, _checked: bool = True) -> None:
        """Show only the cameras of one of ``FILTERS``."""
        self._filter = key
        self.filters[key].setChecked(True)
        self._first_page()

    def _matching(self, key: str, search: str) -> list[CameraLine]:
        tones = FILTERS[key][1]
        words = search.casefold().split()
        return [
            line
            for line in self._lines
            if (tones is None or line.tone in tones)
            and all(word in line.name.casefold() for word in words)
        ]

    def _first_page(self) -> None:
        self._search_timer.stop()
        self._page = 0
        self._show_page()

    def _turn_page(self, step: int) -> None:
        self._page += step
        self._show_page()

    def _show_page(self) -> None:
        report = self._report
        if report is None:
            return
        found = self._matching(self._filter, self.search.text())
        pages = max(1, -(-len(found) // PAGE_SIZE))
        self._page = min(max(self._page, 0), pages - 1)
        first = self._page * PAGE_SIZE
        shown = found[first : first + PAGE_SIZE]
        cameras = {camera.id: camera for camera in report.cameras}
        for row in self.rows.values():
            row.hide()
            self._row_layout.removeWidget(row)
            row.deleteLater()
        self.rows = {}
        for line in shown:
            row = _CameraRow(cameras[line.id], line, report)
            row.play.connect(self.preview_requested)
            self._row_layout.addWidget(row)
            self.rows[line.id] = row
        self.none_label.setVisible(not shown)
        self.pager.setVisible(pages > 1)
        self.pager.show_page(self._page, pages)
        self.pager.label.setText(f"{first + 1}–{first + len(shown)} of {len(found)} cameras")

    def _show_digest(self, digest: DigestOutcome) -> None:
        self.digest_label.setText(digest.text)
        set_status_tone(self.digest_label, "success" if digest.ok else "warning")

    # -- background calls -----------------------------------------------------

    def _read_status(self) -> None:
        if self._closed or not self._running:
            return
        params: dict[str, Any] = {} if self._job_id is None else {"job_id": self._job_id}
        self._call("recording.proof.status", params, _TIMEOUT_S)

    def _call(self, method: str, params: dict[str, Any], timeout: float) -> None:
        worker = ProofRpcWorker(self._rpc, method, params, timeout)
        worker.result.connect(self._on_result)
        worker.finished.connect(lambda: _LIVE_WORKERS.discard(worker))
        worker.finished.connect(worker.deleteLater)
        _LIVE_WORKERS.add(worker)
        worker.start()

    def _on_result(self, method: str, result: object) -> None:
        if self._closed:
            return
        if isinstance(result, Exception):
            logger.warning("%s failed: %s", method, result)
            self._on_error(method, str(result))
            return
        data = result if isinstance(result, dict) else {}
        if method == "recording.proof.start":
            job_id = data.get("job_id")
            self._job_id = job_id if isinstance(job_id, int) else None
            self.stage_label.setText(
                "A check that was already running is shown."
                if data.get("already_running")
                else "Reading the recording index…"
            )
            self._read_status()
        elif method == "recording.proof.status":
            job = ProofJob.from_json(data.get("job"))
            if job is None:
                self._on_error(method, "The recorder has no check running.")
            else:
                self._show_job(job)
        elif method == "recording.proof.last_report":
            report = ProofReport.from_json(data.get("report"))
            if report is not None:
                self._show_report(report)
            else:
                self._say("Not checked yet", "muted")
            digest = DigestOutcome.from_json(data.get("last_digest"))
            if digest is not None:
                self._show_digest(digest)
        elif method == "recording.proof.send_digest":
            self._sending = False
            digest = DigestOutcome.from_json(data)
            if digest is not None:
                self._show_digest(digest)
            self._update_controls()

    def _on_error(self, method: str, message: str) -> None:
        if method == "recording.proof.send_digest":
            self._sending = False
            self.digest_label.setText(f"The digest was not sent: {message}")
            set_status_tone(self.digest_label, "error")
        elif method == "recording.proof.cancel":
            self.stage_label.setText(f"Could not cancel: {message}")
        else:
            self._running = False
            self.stage_label.setText("")
            self._forget_report()
            self._say("Could not ask the recorder", "error", message)
        self._update_controls()

    # -- closing --------------------------------------------------------------

    def done(self, result: int) -> None:
        self._stop()
        super().done(result)

    def closeEvent(self, event: Any) -> None:
        self._stop()
        super().closeEvent(event)

    def _stop(self) -> None:
        """A check still running stops with the window: nobody reads it."""
        if self._closed:
            return
        self._closed = True
        self._poll.stop()
        if self._running:
            params: dict[str, Any] = {} if self._job_id is None else {"job_id": self._job_id}
            worker = ProofRpcWorker(self._rpc, "recording.proof.cancel", params, _TIMEOUT_S)
            worker.finished.connect(lambda: _LIVE_WORKERS.discard(worker))
            worker.finished.connect(worker.deleteLater)
            _LIVE_WORKERS.add(worker)
            worker.start()
