"""Test My System: ask the recorder whether every camera recorded, and show
the answer camera by camera.

The check runs in the recorder as a background job (``recording.proof.start``);
this dialog only starts it, reads its progress (``recording.proof.status``)
every moment on a worker thread, and shows the report: a green, amber or red
banner, the oldest footage, the drive and alert delivery, and a row per
camera with its schedule, gaps, clock and whether its latest recording
opens. Preview asks the window to open that camera's footage in Playback.

No call to the recorder runs on the Qt main thread.
"""

from __future__ import annotations

import logging
from typing import Any

from PySide6.QtCore import QThread, QTimer, Signal
from PySide6.QtGui import QBrush, QColor
from PySide6.QtWidgets import (
    QComboBox,
    QDialog,
    QFormLayout,
    QFrame,
    QHBoxLayout,
    QHeaderView,
    QLabel,
    QProgressBar,
    QPushButton,
    QTableWidget,
    QTableWidgetItem,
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
from neurowatch.theme import (
    active_colors,
    apply_dialog_theme,
    set_button_variant,
    set_label_role,
    set_status_tone,
)
from neurowatch.utils import recorder_time
from neurowatch.widgets.daily_proof_panel import ProofRpc, ProofRpcWorker, client_rpc
from neurowatch.widgets.window_chrome import install_dialog_chrome

logger = logging.getLogger(__name__)

_TIMEOUT_S = 5.0
#: The recorder gives up on a digest's channels after 20 s.
_SEND_TIMEOUT_S = 25.0
_POLL_MS = 700

# Workers outlive a closed dialog; keep them referenced until done.
_LIVE_WORKERS: set[QThread] = set()

COLUMNS = ("Camera", "Schedule", "Recorded", "Clock", "Latest recording", "")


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
        self.setWindowTitle("Test My System")
        self.setMinimumSize(760, 560)
        apply_dialog_theme(self)
        layout = install_dialog_chrome(self, "Test my system", resizable=True)
        layout.setSpacing(10)

        intro = QLabel(
            "Checks that every camera recorded when it should have, that the drive is "
            "healthy and that alerts get through. It only reads the recordings; recording "
            "and live view carry on as usual."
        )
        intro.setWordWrap(True)
        set_label_role(intro, "hint")
        layout.addWidget(intro)

        controls = QHBoxLayout()
        controls.addWidget(QLabel("Check:"))
        self.window_box = QComboBox()
        self.window_box.setAccessibleName("Period to check")
        for key, label in WINDOWS:
            self.window_box.addItem(label, key)
        controls.addWidget(self.window_box)
        controls.addStretch(1)
        self.run_button = QPushButton("Run Again")
        set_button_variant(self.run_button, "primary")
        self.run_button.clicked.connect(self.start_check)
        controls.addWidget(self.run_button)
        self.cancel_button = QPushButton("Cancel")
        set_button_variant(self.cancel_button, "ghost")
        self.cancel_button.clicked.connect(self.cancel_check)
        controls.addWidget(self.cancel_button)
        layout.addLayout(controls)

        self.progress = QProgressBar()
        self.progress.setRange(0, 100)
        self.progress.setTextVisible(False)
        self.progress.setMaximumHeight(8)
        layout.addWidget(self.progress)
        self.stage_label = QLabel()
        set_label_role(self.stage_label, "hint")
        layout.addWidget(self.stage_label)

        self.banner = QFrame()
        self.banner.setObjectName("settingsCard")
        banner_layout = QVBoxLayout(self.banner)
        banner_layout.setContentsMargins(14, 10, 14, 10)
        self.headline_label = QLabel("Starting the check…")
        set_label_role(self.headline_label, "emphasis")
        set_status_tone(self.headline_label, "muted")
        banner_layout.addWidget(self.headline_label)
        self.summary_label = QLabel()
        self.summary_label.setWordWrap(True)
        banner_layout.addWidget(self.summary_label)
        layout.addWidget(self.banner)

        system = QFrame()
        system.setObjectName("settingsCard")
        system_form = QFormLayout(system)
        system_form.setContentsMargins(14, 10, 14, 10)
        system_form.setSpacing(6)
        self.period_label = QLabel("—")
        system_form.addRow("Period:", self.period_label)
        self.oldest_label = QLabel("—")
        system_form.addRow("Oldest footage:", self.oldest_label)
        self.drive_label = QLabel("—")
        self.drive_label.setWordWrap(True)
        system_form.addRow("Drive:", self.drive_label)
        self.alerts_label = QLabel("—")
        self.alerts_label.setWordWrap(True)
        system_form.addRow("Alerts:", self.alerts_label)
        layout.addWidget(system)

        self.table = QTableWidget(0, len(COLUMNS))
        self.table.setHorizontalHeaderLabels(list(COLUMNS))
        self.table.setAccessibleName("Cameras checked")
        self.table.verticalHeader().setVisible(False)
        self.table.setEditTriggers(QTableWidget.EditTrigger.NoEditTriggers)
        self.table.setSelectionBehavior(QTableWidget.SelectionBehavior.SelectRows)
        self.table.setWordWrap(True)
        header = self.table.horizontalHeader()
        header.setSectionResizeMode(0, QHeaderView.ResizeMode.ResizeToContents)
        header.setSectionResizeMode(1, QHeaderView.ResizeMode.ResizeToContents)
        header.setSectionResizeMode(2, QHeaderView.ResizeMode.Stretch)
        header.setSectionResizeMode(3, QHeaderView.ResizeMode.ResizeToContents)
        header.setSectionResizeMode(4, QHeaderView.ResizeMode.ResizeToContents)
        header.setSectionResizeMode(5, QHeaderView.ResizeMode.ResizeToContents)
        layout.addWidget(self.table, 1)

        bottom = QHBoxLayout()
        self.digest_label = QLabel()
        self.digest_label.setWordWrap(True)
        set_label_role(self.digest_label, "hint")
        bottom.addWidget(self.digest_label, 1)
        self.send_button = QPushButton("Send Test Digest Now")
        set_button_variant(self.send_button, "secondary")
        self.send_button.setToolTip(
            "Send this report's summary through the daily proof's alert channels, marked as a test."
        )
        self.send_button.clicked.connect(self.send_digest)
        bottom.addWidget(self.send_button)
        close = QPushButton("Close")
        close.clicked.connect(self.close)
        bottom.addWidget(close)
        layout.addLayout(bottom)

        self._poll = QTimer(self)
        self._poll.setSingleShot(True)
        self._poll.setInterval(poll_ms)
        self._poll.timeout.connect(self._read_status)
        self._update_controls()
        if start:
            self.start_check()
        else:
            self._call("recording.proof.last_report", {}, _TIMEOUT_S)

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
        self.headline_label.setText("Checking…")
        set_status_tone(self.headline_label, "info")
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
        self.cancel_button.setEnabled(self._running)
        self.progress.setVisible(self._running)
        self.send_button.setEnabled(self._report is not None and not self._sending)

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
                self.headline_label.setText("No report")
                set_status_tone(self.headline_label, "muted")
        else:
            self.stage_label.setText("")
            self.headline_label.setText("The check could not finish")
            set_status_tone(self.headline_label, "error")
            self.summary_label.setText(job.error or "The recorder did not say why.")
        if job.digest is not None:
            self._show_digest(job.digest)
        self._update_controls()

    def _show_report(self, report: ProofReport) -> None:
        self._report = report
        self.headline_label.setText(report.headline)
        set_status_tone(self.headline_label, report.tone)
        self.summary_label.setText(report.summary)
        made = recorder_time.format_ms(report.generated_at_ms, "%d %b %H:%M", "")
        period = report.window_label or ("Yesterday" if report.window == "yesterday" else "")
        self.period_label.setText(f"{period} (checked {made})" if made else period)
        self.oldest_label.setText(report.oldest_footage_text)
        self.drive_label.setText(report.storage.text)
        set_status_tone(self.drive_label, report.storage.tone)
        self.alerts_label.setText(report.alerts.text)
        set_status_tone(self.alerts_label, report.alerts.tone)
        self.table.setRowCount(len(report.cameras))
        for row, camera in enumerate(report.cameras):
            self._fill_row(row, camera, report)
        self.table.resizeRowsToContents()
        if not report.cameras:
            self.stage_label.setText("No cameras are set up.")
        self._update_controls()

    def _fill_row(self, row: int, camera: CameraProof, report: ProofReport) -> None:
        def cell(column: int, text: str, tip: str = "") -> QTableWidgetItem:
            item = QTableWidgetItem(text)
            if tip:
                item.setToolTip(tip)
            self.table.setItem(row, column, item)
            return item

        cell(0, camera.name)
        cell(1, camera.schedule_text)
        gaps_tip = "\n".join(gap.label for gap in camera.gaps)
        _tone(cell(2, camera.status_text, gaps_tip or camera.note), camera.tone)
        if camera.clock is not None:
            clock = cell(3, camera.clock.text, camera.clock.note)
            _tone(clock, "warning" if camera.clock.drifting else "muted")
        else:
            cell(3, "Not checked" if not report.clocks_checked else "—")
        if camera.playback is not None:
            playback = cell(4, camera.playback.text, camera.playback.path)
            _tone(playback, "success" if camera.playback.ok else "warning")
        else:
            cell(4, "Not checked" if not report.playback_checked else "—")
        moment = camera.preview_moment()
        button = QPushButton("Preview")
        set_button_variant(button, "ghost")
        button.setAccessibleName(f"Preview {camera.name} in Playback")
        button.setEnabled(moment is not None)
        if moment is not None:
            button.setToolTip("Open this camera's recording in Playback")
            button.clicked.connect(
                lambda _checked=False, cid=camera.id, ms=moment: self.preview_requested.emit(
                    cid, ms
                )
            )
        self.table.setCellWidget(row, 5, button)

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
                self.headline_label.setText("No check has run yet")
                set_status_tone(self.headline_label, "muted")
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
            self.headline_label.setText("Could not ask the recorder")
            set_status_tone(self.headline_label, "error")
            self.summary_label.setText(message)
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


#: A cell's tone (``success``/``warning``/``error``/``muted``), kept for tests.
TONE_ROLE = 0x0100 + 7


def _tone(item: QTableWidgetItem, tone: str) -> None:
    colors = active_colors()
    color = {
        "success": colors.success,
        "warning": colors.warning,
        "error": colors.error,
    }.get(tone, colors.text_muted)
    item.setForeground(QBrush(QColor(color)))
    item.setData(TONE_ROLE, tone)
