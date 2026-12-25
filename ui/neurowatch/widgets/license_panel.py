"""Settings → License: the machine ID, the license tier, and activating,
importing or removing a license.

Every call to the recorder (``license.status``, ``license.activate_online``,
``license.import_token``, ``license.remove``) runs on a background worker, so
neither the Settings dialog nor the live view waits on it; an online
activation waits on the license portal for up to 15 seconds in the recorder.
A failed call is shown in the panel and never raised. Nothing done here stops a
camera at once.

A signed trial shows a **Trial** badge, its end date and the days left; once
it has ended, a banner says so, and names the cameras that stop 14 days later
unless a license is added. Both only show what ``license.status`` reported;
nothing here blocks or waits.
"""

from __future__ import annotations

import logging
from collections.abc import Callable
from pathlib import Path
from typing import Any

from PySide6.QtCore import QThread, QUrl, Signal
from PySide6.QtGui import QDesktopServices, QGuiApplication
from PySide6.QtWidgets import (
    QFileDialog,
    QFormLayout,
    QHBoxLayout,
    QLabel,
    QLineEdit,
    QPlainTextEdit,
    QPushButton,
    QVBoxLayout,
    QWidget,
)

from neurowatch.dialogs.message import ask
from neurowatch.ipc.sync_client import IpcError, SyncIpcClient
from neurowatch.models.license import (
    PRICING_SUMMARY,
    REMOVE_CONFIRMATION,
    REMOVE_TRIAL_CONFIRMATION,
    LicenseStatus,
    activation_params,
    clean_token,
)
from neurowatch.theme import set_button_variant, set_label_role, set_status_tone
from neurowatch.utils.threads import Worker
from neurowatch.widgets.form_parts import settings_card

logger = logging.getLogger(__name__)

LicenseRpc = Callable[[str, dict[str, Any], float], Any]

_STATUS_TIMEOUT_S = 5.0
#: The recorder gives the license portal 15 s; the reply comes after that.
_ACTIVATE_TIMEOUT_S = 25.0
_CHANGE_TIMEOUT_S = 10.0
#: Largest .nwlic file read (a license is well under 1 KiB).
MAX_LICENSE_FILE_BYTES = 64 * 1024

# Workers outlive a closed Settings dialog; keep them referenced until done.
_LIVE_WORKERS: set[QThread] = set()


class _RpcWorker(Worker):
    result = Signal(str, object)  # method, RPC result or Exception

    def __init__(
        self, rpc: LicenseRpc, method: str, params: dict[str, Any], timeout: float
    ) -> None:
        super().__init__()
        self._rpc = rpc
        self._method = method
        self._params = params
        self._timeout = timeout

    def run(self) -> None:
        try:
            self.result.emit(self._method, self._rpc(self._method, self._params, self._timeout))
        except Exception as exc:  # shown in the panel, never raised in Qt
            self.result.emit(self._method, exc)


def _client_rpc(endpoint: str | None) -> LicenseRpc:
    def call(method: str, params: dict[str, Any], timeout: float) -> Any:
        return SyncIpcClient(endpoint=endpoint).call(method, params, timeout=timeout)

    return call


def _error_text(error: Exception) -> str:
    if isinstance(error, IpcError):
        return error.message
    if isinstance(error, TimeoutError):
        return "The recorder did not answer in time. Try again."
    return "Could not reach the recorder. Check that NeuroWatch is running."


def read_license_file(path: str | Path) -> str:
    """The license in a ``.nwlic`` file; raises ``ValueError`` with a message
    for the user when it cannot be read."""
    try:
        data = Path(path).read_bytes()[: MAX_LICENSE_FILE_BYTES + 1]
    except OSError as exc:
        raise ValueError(f"The file could not be read: {exc.strerror or exc}") from exc
    if len(data) > MAX_LICENSE_FILE_BYTES:
        raise ValueError("This file is too large to be a NeuroWatch license.")
    try:
        text = clean_token(data.decode("utf-8"))
    except UnicodeDecodeError as exc:
        raise ValueError("This file is not a NeuroWatch license.") from exc
    if not text:
        raise ValueError("The file is empty.")
    return text


class LicensePanel(QWidget):
    """The license's status, the machine ID, and the ways to change it."""

    status_changed = Signal(object)  # LicenseStatus, after any successful call

    def __init__(
        self,
        parent: QWidget | None = None,
        *,
        endpoint: str | None = None,
        rpc: LicenseRpc | None = None,
    ) -> None:
        super().__init__(parent)
        self._rpc: LicenseRpc = rpc or _client_rpc(endpoint)
        self._busy = False
        self._removing_trial = False
        self._status: LicenseStatus | None = None

        layout = QVBoxLayout(self)
        layout.setContentsMargins(0, 0, 0, 0)
        layout.setSpacing(14)

        self.banner = QLabel()
        self.banner.setObjectName("licenseBanner")
        self.banner.setWordWrap(True)
        set_status_tone(self.banner, "warning")
        self.banner.hide()
        layout.addWidget(self.banner)

        # -- Current license -------------------------------------------------
        card, body, heading = settings_card(
            "Current license",
            "Only adding cameras is limited. After a trial ends, cameras over the limit stop "
            "14 days later.",
        )
        self.check_button = QPushButton("Check for Changes")
        self.check_button.setToolTip("Get an upgraded license from neurowatch.app now")
        set_button_variant(self.check_button, "ghost")
        self.check_button.clicked.connect(self._on_check)
        heading.addWidget(self.check_button)
        self.buy_button = QPushButton("Buy or Upgrade…")
        self.buy_button.setToolTip("Opens neurowatch.app/pricing in the browser")
        set_button_variant(self.buy_button, "secondary")
        self.buy_button.clicked.connect(self._open_pricing)
        heading.addWidget(self.buy_button)
        form = QFormLayout()
        form.setSpacing(8)
        tier_row = QHBoxLayout()
        self.tier_label = QLabel("Reading the license…")
        set_label_role(self.tier_label, "emphasis")
        tier_row.addWidget(self.tier_label)
        self.trial_badge = QLabel()
        self.trial_badge.setObjectName("licenseTrialBadge")
        self.trial_badge.setAccessibleName("License kind")
        set_status_tone(self.trial_badge, "info")
        self.trial_badge.hide()
        tier_row.addWidget(self.trial_badge)
        tier_row.addStretch(1)
        form.addRow("Tier:", tier_row)
        self.cameras_label = QLabel("—")
        form.addRow("Cameras:", self.cameras_label)
        self.status_label = QLabel("—")
        form.addRow("Status:", self.status_label)
        self.expires_label = QLabel("—")
        self.expires_label.setObjectName("licenseExpires")
        form.addRow("Expires:", self.expires_label)
        self.mode_label = QLabel("—")
        form.addRow("Activation:", self.mode_label)
        self.license_id_label = QLabel("—")
        form.addRow("License ID:", self.license_id_label)
        machine_row = QHBoxLayout()
        self.machine_id_label = QLabel("—")
        self.machine_id_label.setObjectName("licenseMachineId")
        self.machine_id_label.setAccessibleName("Machine ID")
        machine_row.addWidget(self.machine_id_label)
        self.copy_button = QPushButton("Copy")
        self.copy_button.setToolTip("Copy the machine ID")
        set_button_variant(self.copy_button, "ghost")
        self.copy_button.setEnabled(False)
        self.copy_button.clicked.connect(self._copy_machine_id)
        machine_row.addWidget(self.copy_button)
        machine_row.addStretch(1)
        form.addRow("Machine ID:", machine_row)
        body.addLayout(form)
        pricing = QLabel(PRICING_SUMMARY)
        pricing.setWordWrap(True)
        set_label_role(pricing, "hint")
        body.addWidget(pricing)
        layout.addWidget(card)

        # -- Online activation ---------------------------------------------
        online, online_body, _ = settings_card(
            "Activate online", "Enter the activation key from your purchase."
        )
        online_row = QHBoxLayout()
        self.key_edit = QLineEdit()
        self.key_edit.setPlaceholderText("Activation key")
        self.key_edit.setAccessibleName("Activation key")
        self.key_edit.textChanged.connect(self._update_controls)
        self.key_edit.returnPressed.connect(self._on_activate_online)
        online_row.addWidget(self.key_edit, stretch=1)
        self.activate_online_button = QPushButton("Activate Online")
        set_button_variant(self.activate_online_button, "primary")
        self.activate_online_button.clicked.connect(self._on_activate_online)
        online_row.addWidget(self.activate_online_button)
        online_body.addLayout(online_row)
        layout.addWidget(online)

        # -- Offline activation --------------------------------------------
        offline, offline_body, _ = settings_card(
            "Activate offline",
            "For a recorder without internet access: send the machine ID above to get a "
            "license file (.nwlic), then paste it here or import the file.",
        )
        self.token_edit = QPlainTextEdit()
        self.token_edit.setPlaceholderText("NW1-…")
        self.token_edit.setAccessibleName("License")
        self.token_edit.setFixedHeight(72)
        self.token_edit.textChanged.connect(self._update_controls)
        offline_body.addWidget(self.token_edit)
        offline_row = QHBoxLayout()
        self.import_button = QPushButton("Import .nwlic File…")
        set_button_variant(self.import_button, "secondary")
        self.import_button.clicked.connect(self._on_import_file)
        offline_row.addWidget(self.import_button)
        offline_row.addStretch(1)
        self.activate_offline_button = QPushButton("Activate Offline")
        set_button_variant(self.activate_offline_button, "primary")
        self.activate_offline_button.clicked.connect(self._on_activate_offline)
        offline_row.addWidget(self.activate_offline_button)
        offline_body.addLayout(offline_row)
        layout.addWidget(offline)

        # -- Remove --------------------------------------------------------
        remove_row = QHBoxLayout()
        self.remove_button = QPushButton("Remove License…")
        set_button_variant(self.remove_button, "danger")
        self.remove_button.clicked.connect(self._on_remove)
        remove_row.addWidget(self.remove_button)
        remove_row.addStretch(1)
        layout.addLayout(remove_row)

        self.message_label = QLabel()
        self.message_label.setObjectName("licenseMessage")
        self.message_label.setWordWrap(True)
        layout.addWidget(self.message_label)

        self._update_controls()
        self.refresh()

    # -- state ----------------------------------------------------------------

    @property
    def status(self) -> LicenseStatus | None:
        return self._status

    def refresh(self) -> None:
        self._run("license.status", {}, _STATUS_TIMEOUT_S)

    def _show(self, status: LicenseStatus) -> None:
        self._status = status
        self.tier_label.setText(status.tier_text)
        self.cameras_label.setText(status.cameras_text)
        self.status_label.setText(status.status_text)
        self.trial_badge.setText(status.badge_text)
        self.trial_badge.setVisible(bool(status.badge_text))
        set_status_tone(self.trial_badge, "warning" if status.trial_ended else "info")
        self.expires_label.setText(status.expiry_text)
        self.mode_label.setText(status.mode_text if status.licensed or status.trial_ended else "—")
        self.license_id_label.setText(status.license_id or "—")
        self.machine_id_label.setText(status.machine_id or "Not available yet")
        self.banner.setText(status.banner)
        self.banner.setVisible(bool(status.banner))
        set_status_tone(self.banner, "error" if status.status == "invalid" else "warning")

    def _update_controls(self) -> None:
        idle = not self._busy
        loaded = self._status is not None
        self.activate_online_button.setEnabled(idle and bool(self.key_edit.text().strip()))
        self.activate_offline_button.setEnabled(
            idle and bool(self.token_edit.toPlainText().strip())
        )
        self.import_button.setEnabled(idle)
        self.remove_button.setEnabled(
            idle and loaded and self._status is not None and self._status.status != "free"
        )
        self.copy_button.setEnabled(bool(self._status and self._status.machine_id))
        # An ended trial has nothing newer to fetch.
        self.check_button.setVisible(bool(self._status and self._status.licensed))
        self.check_button.setEnabled(idle)

    def _say(self, text: str, tone: str = "muted") -> None:
        self.message_label.setText(text)
        set_status_tone(self.message_label, tone)

    # -- actions --------------------------------------------------------------

    def _open_pricing(self) -> None:
        url = self._status.pricing_url if self._status else LicenseStatus().pricing_url
        QDesktopServices.openUrl(QUrl(url))

    def _copy_machine_id(self) -> None:
        if not (self._status and self._status.machine_id):
            return
        QGuiApplication.clipboard().setText(self._status.machine_id)
        self._say("Machine ID copied.", "success")

    def _on_check(self) -> None:
        self._say("Asking the license portal…", "info")
        self._run("license.check", {}, _ACTIVATE_TIMEOUT_S)

    def _on_activate_online(self) -> None:
        key = self.key_edit.text().strip()
        if not key or self._busy:
            return
        self._say("Activating with the license portal…", "info")
        self._run("license.activate_online", activation_params(key), _ACTIVATE_TIMEOUT_S)

    def _on_import_file(self) -> None:
        path, _ = QFileDialog.getOpenFileName(
            self, "Import License", "", "NeuroWatch license (*.nwlic);;All files (*)"
        )
        if not path:
            return
        try:
            self.token_edit.setPlainText(read_license_file(path))
        except ValueError as exc:
            self._say(str(exc), "error")
            return
        self._say("License file loaded. Click Activate Offline.", "info")

    def _on_activate_offline(self) -> None:
        token = clean_token(self.token_edit.toPlainText())
        if not token or self._busy:
            return
        self._say("Checking the license…", "info")
        self._run("license.import_token", {"token": token}, _CHANGE_TIMEOUT_S)

    def _on_remove(self) -> None:
        trial = self._status is not None and (self._status.is_trial or bool(self._status.stopping))
        if self._busy or not ask(
            self,
            "Remove License",
            REMOVE_TRIAL_CONFIRMATION if trial else REMOVE_CONFIRMATION,
            yes_text="Remove License",
            no_text="Keep",
            default_yes=False,
            destructive=True,
        ):
            return
        self._removing_trial = trial
        self._run("license.remove", {}, _CHANGE_TIMEOUT_S)

    # -- background RPC -------------------------------------------------------

    def _run(self, method: str, params: dict[str, Any], timeout: float) -> None:
        if self._busy:
            return
        self._busy = True
        self._update_controls()
        worker = _RpcWorker(self._rpc, method, params, timeout)
        worker.result.connect(self._on_result)
        worker.finished.connect(lambda: _LIVE_WORKERS.discard(worker))
        worker.finished.connect(worker.deleteLater)
        _LIVE_WORKERS.add(worker)
        worker.start()

    def _on_result(self, method: str, result: object) -> None:
        self._busy = False
        try:
            if isinstance(result, Exception):
                logger.info("%s failed: %s", method, result)
                if method == "license.status":
                    self.tier_label.setText("Could not read the license from the recorder.")
                    self._say(_error_text(result), "error")
                else:
                    self._say(_error_text(result), "error")
                return
            status = LicenseStatus.from_json(result)
            self._show(status)
            if method == "license.activate_online":
                self.key_edit.clear()
                self._say(status.activated_text, "success")
            elif method == "license.import_token":
                self.token_edit.clear()
                self._say(status.activated_text, "success")
            elif method == "license.remove":
                running = "keeps running for now" if self._removing_trial else "keeps running"
                self._say(
                    f"License removed. Every camera {running}; new cameras are limited "
                    "to the Free tier.",
                    "success",
                )
            elif method == "license.check":
                updated = isinstance(result, dict) and result.get("updated") is True
                self._say(
                    f"License updated: {status.tier_text}."
                    if updated
                    else "Your license is up to date.",
                    "success",
                )
            if method != "license.status":
                self.status_changed.emit(status)
        except Exception:  # never let a display problem escape into Qt
            logger.exception("Showing the license failed")
        finally:
            self._update_controls()
