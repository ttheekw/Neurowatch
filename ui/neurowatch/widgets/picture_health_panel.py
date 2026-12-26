"""One camera's picture health: its status and findings, the reference
("before") and current ("after") pictures side by side, the zones and privacy
masks warning, the spider web / IR glare hint, and "This view is correct",
"Check now" and the camera's own on/off switch.

Every backend call runs in a worker thread, one at a time; an error or no
reply keeps what is shown (no message boxes). It polls only while shown:
every 3 s while a check runs, else every 30 s.
"""

from __future__ import annotations

import logging

from PySide6.QtCore import Qt, QTimer, Signal
from PySide6.QtGui import QHideEvent, QPixmap, QShowEvent
from PySide6.QtWidgets import (
    QCheckBox,
    QFrame,
    QHBoxLayout,
    QLabel,
    QPushButton,
    QVBoxLayout,
    QWidget,
)

from neurowatch.dialogs.confirm import confirm_action
from neurowatch.ipc.auth import may
from neurowatch.ipc.sync_client import SyncIpcClient
from neurowatch.models.picture_health import (
    HINT_TITLE,
    NOT_AVAILABLE,
    STATUS_TONE,
    ZONES_CALLOUT,
    CameraPictureHealth,
    camera_from_status,
    headline,
    settings_from_reply,
)
from neurowatch.theme import set_button_variant, set_label_role, set_status_tone
from neurowatch.utils import recorder_time
from neurowatch.utils.threads import Worker, retire

logger = logging.getLogger(__name__)

#: Poll while a check runs…
FAST_POLL_MS = 3_000
#: …and otherwise.
SLOW_POLL_MS = 30_000
PREVIEW_SIZE = (320, 180)
NO_PICTURE = "No picture yet"


class _PictureHealthWorker(Worker):
    """Runs one backend call."""

    done = Signal(object)  # result, or Exception

    def __init__(self, endpoint: str | None, method: str, params: dict | None = None) -> None:
        super().__init__()
        self.endpoint = endpoint
        self.method = method
        self.params = dict(params or {})

    def run(self) -> None:
        try:
            self.done.emit(SyncIpcClient(endpoint=self.endpoint).call(self.method, self.params))
        except Exception as error:
            self.done.emit(error)


def _when(ms: int | None) -> str:
    if ms is None:
        return "never"
    return recorder_time.format_ms(ms, "%Y-%m-%d %H:%M", fallback="unknown")


class PictureHealthPanel(QWidget):
    """Picture health of camera ``camera_id``, read from the recorder at
    ``endpoint``."""

    state_changed = Signal(object)  # CameraPictureHealth

    def __init__(self, endpoint: str | None, camera_id: str, parent: QWidget | None = None):
        super().__init__(parent)
        self.setObjectName("pictureHealthPanel")
        self._endpoint = endpoint
        self._camera_id = camera_id
        self._health: CameraPictureHealth | None = None
        self._worker: _PictureHealthWorker | None = None
        self._queue: list[tuple[str, dict]] = []
        self._stopped = False
        self._answered = False
        #: Why the recorder refused "Check now" (shown until the next one).
        self._refusal = ""

        layout = QVBoxLayout(self)
        layout.setContentsMargins(0, 0, 0, 0)
        layout.setSpacing(10)

        self.status_label = QLabel("Reading picture health…")
        self.status_label.setWordWrap(True)
        set_label_role(self.status_label, "emphasis")
        layout.addWidget(self.status_label)
        self.reason_label = QLabel("")
        self.reason_label.setWordWrap(True)
        set_label_role(self.reason_label, "hint")
        self.reason_label.setVisible(False)
        layout.addWidget(self.reason_label)
        self.times_label = QLabel("")
        set_label_role(self.times_label, "hint")
        layout.addWidget(self.times_label)

        self.findings_box = QVBoxLayout()
        self.findings_box.setSpacing(4)
        layout.addLayout(self.findings_box)
        self.finding_labels: list[QLabel] = []

        self.callout = QFrame(self)
        self.callout.setObjectName("pictureHealthCallout")
        self.callout.setProperty("tone", "warning")
        callout_layout = QVBoxLayout(self.callout)
        callout_layout.setContentsMargins(10, 8, 10, 8)
        self.callout_label = QLabel(ZONES_CALLOUT)
        self.callout_label.setWordWrap(True)
        set_status_tone(self.callout_label, "warning")
        callout_layout.addWidget(self.callout_label)
        callout_hint = QLabel(
            "Check the camera's detection zones and privacy masks against the current picture."
        )
        callout_hint.setWordWrap(True)
        set_label_role(callout_hint, "hint")
        callout_layout.addWidget(callout_hint)
        self.callout.setVisible(False)
        layout.addWidget(self.callout)

        self.hint_label = QLabel("")
        self.hint_label.setWordWrap(True)
        set_status_tone(self.hint_label, "info")
        self.hint_label.setVisible(False)
        layout.addWidget(self.hint_label)

        pictures = QHBoxLayout()
        pictures.setSpacing(12)
        self.reference_preview = self._preview(pictures, "Reference (before)")
        self.current_preview = self._preview(pictures, "Current (after)")
        layout.addLayout(pictures)

        self.auto_check = QCheckBox("Check this camera automatically")
        self.auto_check.setAccessibleName("Check this camera's picture automatically")
        self.auto_check.setChecked(True)
        self.auto_check.toggled.connect(self._toggle_camera)
        self.auto_check.setVisible(may("admin"))
        layout.addWidget(self.auto_check)

        buttons = QHBoxLayout()
        buttons.addStretch()
        self.check_button = QPushButton("Check now")
        set_button_variant(self.check_button, "secondary")
        self.check_button.setAutoDefault(False)
        self.check_button.clicked.connect(self.check_now)
        self.check_button.setVisible(may("operator"))
        buttons.addWidget(self.check_button)
        self.correct_button = QPushButton("This view is correct")
        set_button_variant(self.correct_button, "primary")
        self.correct_button.setAutoDefault(False)
        self.correct_button.setToolTip(
            "Take the current picture as this camera's reference and clear its warnings"
        )
        self.correct_button.clicked.connect(self.confirm_view)
        self.correct_button.setVisible(may("admin"))
        buttons.addWidget(self.correct_button)
        layout.addLayout(buttons)

        self._timer = QTimer(self)
        self._timer.setSingleShot(True)
        self._timer.timeout.connect(self.refresh)

    def _preview(self, row: QHBoxLayout, caption: str) -> QLabel:
        column = QVBoxLayout()
        title = QLabel(caption)
        set_label_role(title, "sectionLabel")
        column.addWidget(title)
        preview = QLabel(NO_PICTURE)
        preview.setObjectName("previewSurface")
        preview.setAccessibleName(caption)
        preview.setFixedSize(*PREVIEW_SIZE)
        preview.setAlignment(Qt.AlignmentFlag.AlignCenter)
        column.addWidget(preview)
        row.addLayout(column)
        return preview

    # ------------------------------------------------------------------
    # Backend calls
    # ------------------------------------------------------------------

    def refresh(self) -> None:
        """Read the camera's picture health again (with its pictures)."""
        self._call("picture_health.status", {"camera_id": self._camera_id, "pictures": True})

    def check_now(self) -> None:
        self.check_button.setEnabled(False)
        self._refusal = ""
        self._call("picture_health.check_now", {"camera_id": self._camera_id})
        self.refresh()

    def confirm_view(self) -> None:
        confirmed = confirm_action(
            self,
            "Use this view as the reference?",
            "The camera's current picture becomes its reference picture, and its picture"
            " warnings are cleared.",
            confirm_text="This view is correct",
        )
        if not confirmed:
            return
        self._call("picture_health.set_reference", {"camera_id": self._camera_id})
        self.refresh()

    def _toggle_camera(self, on: bool) -> None:
        if self._health is not None and self._health.enabled == on:
            return
        self._call("picture_health.configure", {"camera_id": self._camera_id, "camera_enabled": on})
        self.refresh()

    def _call(self, method: str, params: dict) -> None:
        if self._stopped:
            return
        if (method, params) in self._queue:
            return
        self._queue.append((method, params))
        self._next()

    def _next(self) -> None:
        if self._worker is not None or not self._queue or self._stopped:
            return
        method, params = self._queue.pop(0)
        worker = _PictureHealthWorker(self._endpoint, method, params)
        worker.done.connect(self._on_done)
        worker.finished.connect(worker.deleteLater)
        self._worker = worker
        worker.start()

    def _on_done(self, result: object) -> None:
        worker = self._worker
        self._worker = None
        method = worker.method if worker is not None else ""
        if self._stopped:
            return
        if method == "picture_health.status":
            self._on_status(result)
        elif method == "picture_health.check_now":
            self.check_button.setEnabled(True)
            if isinstance(result, dict) and result.get("queued") is False:
                reason = result.get("reason")
                if isinstance(reason, str) and reason:
                    self._refusal = reason[:500]
                    self._show_reason(self._refusal)
        elif isinstance(result, Exception):
            logger.debug("Picture health %s failed: %s", method, result)
        self._next()
        self._schedule()

    def _on_status(self, result: object) -> None:
        health = camera_from_status(result, self._camera_id)
        if health is None:
            if isinstance(result, Exception):
                logger.debug("Picture health status failed: %s", result)
            if not self._answered:
                self.status_label.setText(NOT_AVAILABLE)
                set_status_tone(self.status_label, "muted")
            return
        self._answered = True
        settings = settings_from_reply(result)
        self.auto_check.setEnabled(settings is None or settings.enabled)
        self._health = health
        self._render(health)
        self.state_changed.emit(health)

    def _schedule(self) -> None:
        if self._stopped or not self.isVisible():
            return
        checking = self._health is not None and self._health.status == "checking"
        self._timer.start(FAST_POLL_MS if checking else SLOW_POLL_MS)

    # ------------------------------------------------------------------
    # Showing it
    # ------------------------------------------------------------------

    def health(self) -> CameraPictureHealth | None:
        return self._health

    def _show_reason(self, text: str) -> None:
        self.reason_label.setText(text)
        self.reason_label.setVisible(bool(text))

    def _render(self, health: CameraPictureHealth) -> None:
        self.status_label.setText(headline(health))
        set_status_tone(self.status_label, STATUS_TONE.get(health.status, "muted"))
        self._show_reason(health.reason or self._refusal)
        self.times_label.setText(
            f"Last checked: {_when(health.last_checked_ms)} · "
            f"Reference from: {_when(health.reference_captured_ms)}"
        )
        for label in self.finding_labels:
            self.findings_box.removeWidget(label)
            label.deleteLater()
        self.finding_labels = []
        for finding in health.findings:
            label = QLabel(f"{finding.title}. {finding.detail}".strip())
            label.setWordWrap(True)
            label.setTextFormat(Qt.TextFormat.PlainText)
            self.findings_box.addWidget(label)
            self.finding_labels.append(label)
        self.callout.setVisible(health.zones_may_not_line_up)
        if health.hint is not None:
            self.hint_label.setText(health.hint.text or HINT_TITLE)
        self.hint_label.setVisible(health.hint is not None)
        self._set_picture(self.reference_preview, health.reference_jpeg)
        self._set_picture(self.current_preview, health.current_jpeg)
        self.auto_check.blockSignals(True)
        self.auto_check.setChecked(health.enabled)
        self.auto_check.blockSignals(False)
        self.check_button.setEnabled(health.enabled and health.status != "checking")

    @staticmethod
    def _set_picture(label: QLabel, jpeg: bytes | None) -> None:
        pixmap = QPixmap()
        if jpeg is None or not pixmap.loadFromData(jpeg):
            label.setPixmap(QPixmap())
            label.setText(NO_PICTURE)
            return
        label.setText("")
        label.setPixmap(
            pixmap.scaled(
                label.size(),
                Qt.AspectRatioMode.KeepAspectRatio,
                Qt.TransformationMode.SmoothTransformation,
            )
        )

    # ------------------------------------------------------------------
    # Lifetime
    # ------------------------------------------------------------------

    def showEvent(self, event: QShowEvent) -> None:
        super().showEvent(event)
        if not self._stopped and self._worker is None and not self._timer.isActive():
            self.refresh()

    def hideEvent(self, event: QHideEvent) -> None:
        self._timer.stop()
        super().hideEvent(event)

    def stop(self) -> None:
        """No more calls; a call still running is let go of safely."""
        self._stopped = True
        self._timer.stop()
        self._queue.clear()
        worker, self._worker = self._worker, None
        if worker is not None:
            try:
                worker.done.disconnect(self._on_done)
            except (RuntimeError, TypeError):
                pass
            retire(worker)
