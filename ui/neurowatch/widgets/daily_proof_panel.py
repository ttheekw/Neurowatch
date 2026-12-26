"""Settings → Recording Proof: a daily message that says whether every
camera recorded the day before, and "Test my system…".

The panel reads ``recording.proof.config.get`` when created and saves with
``recording.proof.config.set``; both run on a background worker, never on
the Qt main thread. "Test my system…" asks the window to open the check
(``test_system_requested``); the check itself runs in the recorder.
"""

from __future__ import annotations

import logging
from collections.abc import Callable
from typing import Any

from PySide6.QtCore import Qt, QThread, QTime, Signal
from PySide6.QtWidgets import (
    QCheckBox,
    QFormLayout,
    QFrame,
    QHBoxLayout,
    QLabel,
    QListWidget,
    QListWidgetItem,
    QPushButton,
    QTimeEdit,
    QVBoxLayout,
    QWidget,
)

from neurowatch.ipc.sync_client import SyncIpcClient
from neurowatch.models.daily_proof import (
    DEFAULT_SEND_TIME,
    DailyProofConfigReply,
    DailyProofSettings,
    ProofChannel,
)
from neurowatch.theme import set_button_variant, set_label_role, set_status_tone
from neurowatch.utils.threads import Worker

logger = logging.getLogger(__name__)

ProofRpc = Callable[[str, dict[str, Any], float], Any]

_TIMEOUT_S = 5.0

# Workers outlive a closed Settings dialog; keep them referenced until done.
_LIVE_WORKERS: set[QThread] = set()


class ProofRpcWorker(Worker):
    """One `recording.proof.*` call off the Qt main thread."""

    result = Signal(str, object)  # method, RPC result or Exception

    def __init__(self, rpc: ProofRpc, method: str, params: dict[str, Any], timeout: float) -> None:
        super().__init__()
        self._rpc = rpc
        self._method = method
        self._params = params
        self._timeout = timeout

    def run(self) -> None:
        try:
            self.result.emit(self._method, self._rpc(self._method, self._params, self._timeout))
        except Exception as exc:  # reported in the panel, never raised in Qt
            self.result.emit(self._method, exc)


def client_rpc(endpoint: str | None) -> ProofRpc:
    def call(method: str, params: dict[str, Any], timeout: float) -> Any:
        return SyncIpcClient(endpoint=endpoint).call(method, params, timeout=timeout)

    return call


class DailyProofPanel(QWidget):
    """The daily digest's switch, send time, clock check and channels, Save,
    and "Test my system…"."""

    test_system_requested = Signal()

    def __init__(
        self,
        parent: QWidget | None = None,
        *,
        endpoint: str | None = None,
        rpc: ProofRpc | None = None,
    ) -> None:
        super().__init__(parent)
        self._rpc: ProofRpc = rpc or client_rpc(endpoint)
        self._busy = False
        self._loaded = False
        self._channels: list[ProofChannel] = []

        layout = QVBoxLayout(self)
        layout.setContentsMargins(0, 0, 0, 0)
        layout.setSpacing(10)

        intro = QLabel(
            "Every morning, get one message that says whether each camera recorded the "
            "whole of the day before, where any gaps were, how far back your footage goes "
            "and whether the drive is healthy. The check only reads the recording index; "
            "it never pauses recording or live view."
        )
        intro.setObjectName("dialogSubtitle")
        intro.setWordWrap(True)
        layout.addWidget(intro)

        card = QFrame()
        card.setObjectName("settingsCard")
        form = QFormLayout(card)
        form.setContentsMargins(14, 12, 14, 12)
        form.setSpacing(8)
        self.enabled_box = QCheckBox("Send a daily recording proof")
        form.addRow(self.enabled_box)
        time_row = QHBoxLayout()
        time_row.setSpacing(8)
        self.time_edit = QTimeEdit(QTime.fromString(DEFAULT_SEND_TIME, "HH:mm"))
        self.time_edit.setDisplayFormat("HH:mm")
        self.time_edit.setAccessibleName("Send time")
        time_row.addWidget(self.time_edit)
        self.zone_label = QLabel("in the recorder's time zone")
        set_label_role(self.zone_label, "hint")
        time_row.addWidget(self.zone_label, 1)
        form.addRow("Send at:", time_row)
        self.clock_box = QCheckBox("Check the cameras' clocks")
        self.clock_box.setChecked(True)
        self.clock_box.setToolTip(
            "Ask each ONVIF camera for its time (no password is sent) and say when it is "
            "more than a minute off, which puts recordings at the wrong time."
        )
        form.addRow(self.clock_box)
        self.all_channels_box = QCheckBox("Send to every alert channel that is turned on")
        self.all_channels_box.setChecked(True)
        form.addRow(self.all_channels_box)
        self.channel_list = QListWidget()
        self.channel_list.setAccessibleName("Alert channels for the daily proof")
        self.channel_list.setMaximumHeight(120)
        form.addRow("Channels:", self.channel_list)
        self.channels_hint = QLabel()
        self.channels_hint.setWordWrap(True)
        set_label_role(self.channels_hint, "hint")
        form.addRow("", self.channels_hint)
        layout.addWidget(card)

        self.status_label = QLabel("Reading the daily proof settings…")
        self.status_label.setWordWrap(True)
        set_status_tone(self.status_label, "muted")
        layout.addWidget(self.status_label)

        self.error_label = QLabel()
        self.error_label.setWordWrap(True)
        set_status_tone(self.error_label, "error")
        layout.addWidget(self.error_label)

        buttons = QHBoxLayout()
        self.test_button = QPushButton("Test my system…")
        set_button_variant(self.test_button, "secondary")
        self.test_button.setToolTip(
            "Check now whether every camera recorded, and see the results camera by camera."
        )
        self.test_button.clicked.connect(self.test_system_requested.emit)
        buttons.addWidget(self.test_button)
        buttons.addStretch(1)
        self.save_button = QPushButton("Save")
        set_button_variant(self.save_button, "primary")
        self.save_button.clicked.connect(self._on_save)
        buttons.addWidget(self.save_button)
        layout.addLayout(buttons)

        self.enabled_box.toggled.connect(self._update_controls)
        self.all_channels_box.toggled.connect(self._update_controls)
        self._update_controls()
        self._run("recording.proof.config.get", {})

    # -- the form ---------------------------------------------------------

    def settings(self) -> DailyProofSettings:
        chosen: list[str] = []
        if not self.all_channels_box.isChecked():
            for row in range(self.channel_list.count()):
                item = self.channel_list.item(row)
                if item.checkState() == Qt.CheckState.Checked:
                    chosen.append(str(item.data(Qt.ItemDataRole.UserRole)))
        return DailyProofSettings(
            enabled=self.enabled_box.isChecked(),
            send_time=self.time_edit.time().toString("HH:mm"),
            include_clock_check=self.clock_box.isChecked(),
            channel_ids=chosen,
        )

    def _show(self, reply: DailyProofConfigReply) -> None:
        settings = reply.settings
        self._channels = reply.channels
        self.enabled_box.setChecked(settings.enabled)
        parsed = QTime.fromString(settings.send_time, "HH:mm")
        self.time_edit.setTime(
            parsed if parsed.isValid() else QTime.fromString(DEFAULT_SEND_TIME, "HH:mm")
        )
        self.zone_label.setText(f"recorder time ({reply.timezone})")
        self.clock_box.setChecked(settings.include_clock_check)
        self.all_channels_box.setChecked(not settings.channel_ids)
        self.channel_list.clear()
        for channel in reply.channels:
            item = QListWidgetItem(channel.label)
            item.setData(Qt.ItemDataRole.UserRole, channel.id)
            item.setFlags(item.flags() | Qt.ItemFlag.ItemIsUserCheckable)
            item.setCheckState(
                Qt.CheckState.Checked
                if channel.id in settings.channel_ids
                else Qt.CheckState.Unchecked
            )
            self.channel_list.addItem(item)
        if not reply.channels:
            self.channels_hint.setText(
                "No alert channels are set up, so the digest shows on this computer's "
                "desktop. Add a channel in ≡ → Alert Notifications… to get it on your phone."
            )
        else:
            self.channels_hint.setText("")
        if reply.last_digest is not None:
            self.status_label.setText(f"Last digest: {reply.last_digest.text}")
            set_status_tone(self.status_label, "success" if reply.last_digest.ok else "warning")
        elif settings.enabled:
            self.status_label.setText(
                f"The first digest is sent at {settings.send_time}, recorder time."
            )
            set_status_tone(self.status_label, "info")
        else:
            self.status_label.setText("The daily proof is off.")
            set_status_tone(self.status_label, "muted")

    def _update_controls(self) -> None:
        idle = self._loaded and not self._busy
        self.enabled_box.setEnabled(idle)
        for widget in (self.time_edit, self.clock_box, self.all_channels_box):
            widget.setEnabled(idle and self.enabled_box.isChecked())
        self.channel_list.setEnabled(
            idle
            and self.enabled_box.isChecked()
            and not self.all_channels_box.isChecked()
            and bool(self._channels)
        )
        self.save_button.setEnabled(idle)

    # -- actions ------------------------------------------------------------

    def _on_save(self) -> None:
        settings = self.settings()
        problem = settings.problem()
        if problem is None and not self.all_channels_box.isChecked() and not settings.channel_ids:
            problem = "Pick at least one channel, or send to every channel."
        if problem:
            self.error_label.setText(problem)
            return
        self._run("recording.proof.config.set", settings.to_json())

    # -- background RPC -------------------------------------------------------

    def _run(self, method: str, params: dict[str, Any]) -> None:
        if self._busy:
            return
        self._busy = True
        self.error_label.setText("")
        self._update_controls()
        worker = ProofRpcWorker(self._rpc, method, params, _TIMEOUT_S)
        worker.result.connect(self._on_result)
        worker.finished.connect(lambda: _LIVE_WORKERS.discard(worker))
        worker.finished.connect(worker.deleteLater)
        _LIVE_WORKERS.add(worker)
        worker.start()

    def _on_result(self, method: str, result: object) -> None:
        self._busy = False
        if isinstance(result, Exception):
            logger.warning("%s failed: %s", method, result)
            self.error_label.setText(str(result))
            if method == "recording.proof.config.get":
                self.status_label.setText(
                    "Could not read the daily proof settings from the recorder."
                )
                set_status_tone(self.status_label, "error")
        elif isinstance(result, dict):
            self._loaded = True
            self._show(DailyProofConfigReply.from_json(result))
            if method == "recording.proof.config.set":
                self.status_label.setText(
                    "Saved. "
                    + (
                        f"The digest is sent every day at {self.settings().send_time}, "
                        "recorder time."
                        if self.enabled_box.isChecked()
                        else "The daily proof is off."
                    )
                )
                set_status_tone(self.status_label, "success")
        self._update_controls()
