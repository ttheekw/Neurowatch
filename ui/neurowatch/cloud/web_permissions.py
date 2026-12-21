"""Settings → Cloud → what the web portal may do here beyond its usual requests.

One choice, off by default: whether the recorder's owners and admins may add
this computer's USB cameras (a laptop's own webcam too) from the web. The
recorder keeps it (``web_portal.add_usb_cameras``) and refuses the portal's
requests while it is off; no portal request can change it. Shown while the
recorder is linked, and only when the recorder knows the setting.

Requests run on a background thread.
"""

from __future__ import annotations

import logging
from collections.abc import Callable
from typing import Any

from PySide6.QtCore import QThread, Signal
from PySide6.QtWidgets import QCheckBox, QFrame, QLabel, QVBoxLayout, QWidget

from neurowatch.theme import set_label_role, set_status_tone
from neurowatch.utils.threads import Worker

logger = logging.getLogger(__name__)

_TIMEOUT_S = 5.0
_HINT = (
    "Off, USB cameras can be added only in this app. On, an owner or admin with an approved "
    "browser or phone can see their names in the web portal and add them, without anyone at "
    "this computer. AI assistants never can. Cameras already added are not affected. "
    "Saved as soon as you tick it."
)

# Workers outlive a closed Settings dialog; keep them until they finish.
_LIVE_WORKERS: set[QThread] = set()


class _Call(Worker):
    done = Signal(object)  # the answer, or the exception

    def __init__(self, job: Callable[[], Any]) -> None:
        super().__init__()
        self._job = job

    def run(self) -> None:
        try:
            self.done.emit(self._job())
        except Exception as exc:
            self.done.emit(exc)


class WebPermissionsPanel(QFrame):
    """The USB camera choice. ``refresh`` reads it; a change is saved at once."""

    def __init__(
        self, rpc: Callable[[str, dict[str, Any], float], Any], parent: QWidget | None = None
    ) -> None:
        super().__init__(parent)
        self._rpc = rpc
        self._busy = False
        self.setObjectName("settingsCard")
        box = QVBoxLayout(self)
        box.setContentsMargins(14, 12, 14, 12)
        box.setSpacing(6)
        title = QLabel("USB cameras from the web")
        set_label_role(title, "emphasis")
        box.addWidget(title)
        self.usb_check = QCheckBox(
            "Let owners and admins add this computer's USB cameras from the web"
        )
        self.usb_check.setEnabled(False)
        box.addWidget(self.usb_check)
        hint = QLabel(_HINT)
        hint.setWordWrap(True)
        set_label_role(hint, "hint")
        box.addWidget(hint)
        self.error_label = QLabel("")
        self.error_label.setWordWrap(True)
        set_status_tone(self.error_label, "error")
        self.error_label.setVisible(False)
        box.addWidget(self.error_label)
        self.usb_check.toggled.connect(self._on_toggled)
        self.setVisible(False)

    def refresh(self) -> None:
        self._run(lambda: self._rpc("config.get", {}, _TIMEOUT_S), self._on_read)

    def _on_toggled(self, on: bool) -> None:
        self._show_error("")

        def save() -> Any:
            changes = {"web_portal": {"add_usb_cameras": on}}
            self._rpc("config.set", changes, _TIMEOUT_S)
            return self._rpc("config.get", {}, _TIMEOUT_S)

        self._run(save, self._on_saved)

    def _run(self, job: Callable[[], Any], then: Callable[[object], None]) -> None:
        if self._busy:
            return
        self._busy = True
        self.usb_check.setEnabled(False)
        worker = _Call(job)
        worker.done.connect(then)
        worker.finished.connect(lambda: _LIVE_WORKERS.discard(worker))
        worker.finished.connect(worker.deleteLater)
        _LIVE_WORKERS.add(worker)
        worker.start()

    def _on_read(self, result: object) -> None:
        self._busy = False
        settings = result.get("web_portal") if isinstance(result, dict) else None
        known = isinstance(settings, dict)
        # A recorder without the setting never lets the portal add them.
        self.setVisible(known)
        if isinstance(settings, dict):
            self._show_choice(settings.get("add_usb_cameras") is True)

    def _on_saved(self, result: object) -> None:
        self._busy = False
        settings = result.get("web_portal") if isinstance(result, dict) else None
        if not isinstance(settings, dict):
            logger.warning("Saving the web portal's USB camera choice failed: %s", result)
            self._show_error("The choice could not be saved. It is as it was before.")
            self._show_choice(not self.usb_check.isChecked())
            return
        self._show_choice(settings.get("add_usb_cameras") is True)

    def _show_choice(self, on: bool) -> None:
        """Show what the recorder has, without saving it again."""
        self.usb_check.blockSignals(True)
        self.usb_check.setChecked(on)
        self.usb_check.blockSignals(False)
        self.usb_check.setEnabled(True)

    def _show_error(self, text: str) -> None:
        self.error_label.setText(text)
        self.error_label.setVisible(bool(text))
