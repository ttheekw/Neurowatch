"""Settings → Cloud → AI assistant on this computer.

Turns the local assistant server (``neurowatch mcp``) on and off and sets
what it may ask the recorder for: view only, or also manage cameras, camera
search and alert rules, and whether it may see pictures. Turning it on
approves a limited assistant device on the recorder's list
(``neurowatch.cloud.local_assistant``); turning it off removes it. Shown
while the recorder is linked, since that list belongs to the link.

Requests run on a background thread; the panel is told the device list each
time the Cloud panel reads it, so showing the state needs no request of its
own.
"""

from __future__ import annotations

import logging
from collections.abc import Callable
from typing import Any

from PySide6.QtCore import QThread, Signal
from PySide6.QtWidgets import (
    QCheckBox,
    QComboBox,
    QFrame,
    QHBoxLayout,
    QLabel,
    QPushButton,
    QVBoxLayout,
    QWidget,
)

from neurowatch.cloud.cloud_link import DeviceList
from neurowatch.cloud.local_assistant import (
    ACCESS_LEVELS,
    PICTURE_METHODS,
    READ_METHODS,
    SERVER_COMMAND,
    AssistantError,
    AssistantPolicy,
    AssistantStatus,
    AssistantStore,
    Rpc,
    disable,
    enable,
    set_policy,
    status_from_list,
)
from neurowatch.dialogs.message import ask
from neurowatch.theme import set_button_variant, set_label_role, set_status_tone
from neurowatch.utils.threads import Worker

logger = logging.getLogger(__name__)

_INTRO = (
    "Let an AI app on this computer (an MCP client that starts the command "
    f"'{SERVER_COMMAND}') use this recorder within the limits below. Its requests stay on "
    "this computer and the recorder checks each one. Removing a camera, making a camera "
    "record or keep less, and removing, turning off or narrowing an alert rule are never done "
    "this way: do them here in NeuroWatch."
)
_ACCESS_TEXT = {
    "view": "View cameras, events and alert rules",
    "manage": "Also rename cameras, change recording, add cameras and change alert rules",
}
_OFF_TEXT = (
    "Turn off the AI assistant on this computer? AI apps using it can no longer reach this "
    "recorder, and its device is removed from the approved devices."
)

# Workers outlive a closed Settings dialog; keep them until they finish.
_LIVE_WORKERS: set[QThread] = set()


class _Task(Worker):
    """Runs one setup step off the GUI thread."""

    done = Signal(object)  # the new state, or the exception

    def __init__(self, job: Callable[[], Any]) -> None:
        super().__init__()
        self._job = job

    def run(self) -> None:
        try:
            self.done.emit(self._job())
        except Exception as exc:  # shown in the panel, never raised in Qt
            self.done.emit(exc)


class LocalAssistantPanel(QFrame):
    """The local assistant server's switch and policy."""

    #: The recorder's device list changed (refresh it).
    changed = Signal()

    def __init__(
        self,
        rpc: Rpc,
        parent: QWidget | None = None,
        *,
        store: AssistantStore | None = None,
    ) -> None:
        super().__init__(parent)
        self._rpc = rpc
        self._store = store or AssistantStore()
        self._status = AssistantStatus(self._store.load())
        self._busy = False
        self.setObjectName("settingsCard")

        box = QVBoxLayout(self)
        box.setContentsMargins(14, 12, 14, 12)
        box.setSpacing(8)
        title = QLabel("AI assistant on this computer")
        set_label_role(title, "sectionLabel")
        box.addWidget(title)
        intro = QLabel(_INTRO)
        intro.setWordWrap(True)
        set_label_role(intro, "hint")
        box.addWidget(intro)

        self.state_label = QLabel("")
        self.state_label.setWordWrap(True)
        set_label_role(self.state_label, "emphasis")
        box.addWidget(self.state_label)
        self.detail_label = QLabel("")
        self.detail_label.setWordWrap(True)
        set_label_role(self.detail_label, "hint")
        box.addWidget(self.detail_label)

        access_row = QHBoxLayout()
        access_row.setSpacing(8)
        access_row.addWidget(QLabel("It may"))
        self.access_combo = QComboBox()
        self.access_combo.setAccessibleName("What the AI assistant may do")
        for level in ACCESS_LEVELS:
            self.access_combo.addItem(_ACCESS_TEXT[level], level)
        access_row.addWidget(self.access_combo, 1)
        box.addLayout(access_row)
        self.pictures_check = QCheckBox("Allow event pictures and camera snapshots")
        self.pictures_check.setAccessibleName("Allow pictures for the AI assistant")
        box.addWidget(self.pictures_check)

        buttons = QHBoxLayout()
        buttons.setSpacing(8)
        self.off_button = QPushButton("Turn off…")
        set_button_variant(self.off_button, "danger")
        buttons.addWidget(self.off_button)
        buttons.addStretch(1)
        self.renew_button = QPushButton("Renew")
        self.renew_button.setToolTip("Approve it again for 30 days (as a new device)")
        set_button_variant(self.renew_button, "secondary")
        buttons.addWidget(self.renew_button)
        self.apply_button = QPushButton("Apply")
        self.apply_button.setToolTip("Change what the AI assistant may ask for")
        set_button_variant(self.apply_button, "secondary")
        buttons.addWidget(self.apply_button)
        self.on_button = QPushButton("Turn on")
        set_button_variant(self.on_button, "primary")
        buttons.addWidget(self.on_button)
        box.addLayout(buttons)

        self.error_label = QLabel("")
        self.error_label.setWordWrap(True)
        set_status_tone(self.error_label, "error")
        box.addWidget(self.error_label)

        self.on_button.clicked.connect(self._on_enable)
        self.renew_button.clicked.connect(self._on_renew)
        self.apply_button.clicked.connect(self._on_apply)
        self.off_button.clicked.connect(self._on_disable)
        self.access_combo.currentIndexChanged.connect(self._update_controls)
        self.pictures_check.toggled.connect(self._update_controls)
        self._show(self._status)

    # -- state ------------------------------------------------------------

    @property
    def busy(self) -> bool:
        return self._busy

    def show_devices(self, devices: DeviceList) -> None:
        """The recorder's list was read: show the assistant as it says."""
        if not self._busy:
            self._show(status_from_list(self._store, devices))

    def chosen_policy(self) -> AssistantPolicy:
        current = self._status.policy
        level = self.access_combo.currentData()
        return current.with_changes(access=level, pictures=self.pictures_check.isChecked())

    def _show(self, status: AssistantStatus) -> None:
        self._status = status
        policy = status.policy
        index = self.access_combo.findData(policy.access)
        if index < 0:  # a policy set elsewhere: closest level, shown in the details
            writes = policy.methods - set(READ_METHODS) - set(PICTURE_METHODS)
            index = self.access_combo.findData("manage" if writes else "view")
        self.access_combo.blockSignals(True)
        self.pictures_check.blockSignals(True)
        self.access_combo.setCurrentIndex(index)
        self.pictures_check.setChecked(policy.allow_pictures)
        self.access_combo.blockSignals(False)
        self.pictures_check.blockSignals(False)
        lines = status.lines(cli=False)
        if status.state.problem:
            headline = f"Off: {status.state.problem}"
        elif not status.serving:
            headline = "Off"
        elif status.device_state in ("active", "unknown"):
            headline = "On"
        else:
            headline = "On here, but the recorder does not accept it"
        self.state_label.setText(headline)
        details = [
            line
            for line in lines[1:]
            if not line.startswith("May ask for") or policy.access == "custom"
        ]
        if status.serving:
            details.append(f"In the AI app, add a local (stdio) MCP server: {SERVER_COMMAND}")
        self.detail_label.setText("\n".join(details))
        self._update_controls()

    def _update_controls(self) -> None:
        idle = not self._busy
        on = self._status.serving
        device = self._status.device_state
        approved = on and device in ("active", "unknown")
        self.on_button.setVisible(not approved)
        self.on_button.setText("Turn on again" if on else "Turn on")
        self.on_button.setEnabled(idle)
        self.off_button.setVisible(on or bool(self._status.state.revoke_pending))
        self.off_button.setEnabled(idle)
        self.renew_button.setVisible(approved)
        self.renew_button.setEnabled(idle)
        changed = self.chosen_policy() != self._status.policy
        self.apply_button.setVisible(approved)
        self.apply_button.setEnabled(idle and changed)
        self.access_combo.setEnabled(idle)
        self.pictures_check.setEnabled(idle)

    # -- actions ----------------------------------------------------------

    def _on_enable(self) -> None:
        policy = self.chosen_policy()
        self._run(lambda: enable(self._rpc, self._store, policy=policy))

    def _on_renew(self) -> None:
        policy = self.chosen_policy()
        self._run(lambda: enable(self._rpc, self._store, policy=policy, renew=True))

    def _on_apply(self) -> None:
        policy = self.chosen_policy()
        self._run(lambda: set_policy(self._rpc, self._store, policy))

    def _on_disable(self) -> None:
        if ask(
            self,
            "Turn off the AI assistant",
            _OFF_TEXT,
            yes_text="Turn off",
            no_text="Cancel",
            destructive=True,
        ):
            self._run(lambda: disable(self._rpc, self._store))

    def _run(self, job: Callable[[], Any]) -> None:
        if self._busy:
            return
        self._busy = True
        self.error_label.setText("")
        self._update_controls()
        worker = _Task(job)
        worker.done.connect(self._on_done)
        worker.finished.connect(lambda: _LIVE_WORKERS.discard(worker))
        worker.finished.connect(worker.deleteLater)
        _LIVE_WORKERS.add(worker)
        worker.start()

    def _on_done(self, result: object) -> None:
        self._busy = False
        if isinstance(result, AssistantError):
            self.error_label.setText(str(result))
        elif isinstance(result, Exception):
            logger.warning("The local assistant setup failed: %s", result)
            self.error_label.setText(f"Could not change the AI assistant: {result}")
        # Until the list is read again, the recorder's view is not known.
        self._show(AssistantStatus(self._store.load()))
        # The Cloud panel reads the list again, which updates this panel.
        self.changed.emit()
