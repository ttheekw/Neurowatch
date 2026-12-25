"""Modeless window with one camera's picture health ([`PictureHealthPanel`])."""

from __future__ import annotations

from PySide6.QtCore import Qt, Signal
from PySide6.QtGui import QCloseEvent
from PySide6.QtWidgets import QDialog, QLabel, QWidget

from neurowatch.theme import apply_dialog_theme, set_label_role
from neurowatch.widgets.picture_health_panel import PictureHealthPanel
from neurowatch.widgets.window_chrome import install_dialog_chrome

INTRO = (
    "NeuroWatch compares this camera's picture with a reference picture now and then, to"
    " notice when it is covered, moved, out of focus or stuck in night mode."
)


class PictureHealthDialog(QDialog):
    closed = Signal()

    def __init__(
        self,
        endpoint: str | None,
        camera_id: str,
        camera_name: str,
        parent: QWidget | None = None,
    ) -> None:
        super().__init__(parent)
        self.setAttribute(Qt.WidgetAttribute.WA_DeleteOnClose)
        self.setModal(False)
        self._closed = False
        apply_dialog_theme(self)
        layout = install_dialog_chrome(self, f"Picture Health · {camera_name}")
        intro = QLabel(INTRO)
        intro.setWordWrap(True)
        set_label_role(intro, "hint")
        layout.addWidget(intro)
        self.panel = PictureHealthPanel(endpoint, camera_id, self)
        layout.addWidget(self.panel)
        self.finished.connect(self._stop)

    def _stop(self) -> None:
        if self._closed:
            return
        self._closed = True
        self.panel.stop()
        self.closed.emit()

    def closeEvent(self, event: QCloseEvent) -> None:
        self._stop()
        super().closeEvent(event)
