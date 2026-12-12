"""Add a floor plan (a name and a PNG or JPEG image) or rename one.

The recorder stores it (``floor_plans.add`` / ``floor_plans.update``); the
call runs on a worker thread and the dialog closes once the recorder has
saved it. The recorder checks the image again (type, size, pixels).
"""

from __future__ import annotations

import base64
import logging
import os
from collections.abc import Callable
from typing import Any

from PySide6.QtCore import Qt, Signal
from PySide6.QtWidgets import (
    QDialog,
    QDialogButtonBox,
    QFileDialog,
    QFormLayout,
    QHBoxLayout,
    QLabel,
    QLineEdit,
    QPushButton,
    QWidget,
)

from neurowatch.ipc.sync_client import SyncIpcClient
from neurowatch.models.floor_plans import (
    MAX_NAME_CHARS,
    FloorPlan,
    check_image_file,
    check_name,
)
from neurowatch.theme import (
    apply_dialog_theme,
    set_button_variant,
    set_label_role,
    set_status_tone,
    style_button_box,
)
from neurowatch.utils.threads import Worker
from neurowatch.widgets.window_chrome import install_dialog_chrome

logger = logging.getLogger(__name__)

#: Calls the recorder: ``rpc(method, params)``.
Rpc = Callable[[str, dict[str, Any]], Any]
IMAGE_FILTER = "Images (*.png *.jpg *.jpeg)"


#: Calls that carry an image (up to about 7 MB of text) may take longer.
_IMAGE_CALLS = frozenset({"floor_plans.add", "floor_plans.image"})


def client_rpc(endpoint: str | None) -> Rpc:
    def call(method: str, params: dict[str, Any]) -> Any:
        timeout = 30.0 if method in _IMAGE_CALLS else None
        return SyncIpcClient(endpoint=endpoint).call(method, params, timeout=timeout)

    return call


class Job(Worker):
    """Runs ``job(rpc)`` off the UI thread."""

    done = Signal(object)  # the job's result, or Exception

    def __init__(self, rpc: Rpc, job: Callable[[Rpc], Any]) -> None:
        super().__init__()
        self._rpc = rpc
        self._job = job

    def run(self) -> None:
        try:
            self.done.emit(self._job(self._rpc))
        except Exception as exc:  # shown on the page, never raised in Qt
            self.done.emit(exc)


def read_image(path: str) -> tuple[bytes | None, str | None]:
    """The file's bytes, or why it cannot be a plan."""
    try:
        size = os.path.getsize(path)
    except OSError as exc:
        return None, f"The file could not be read: {exc.strerror or exc}"
    if problem := check_image_file(size):
        return None, problem
    try:
        with open(path, "rb") as file:
            return file.read(), None
    except OSError as exc:
        return None, f"The file could not be read: {exc.strerror or exc}"


class FloorPlanDialog(QDialog):
    """A new plan, or with ``plan`` a new name for it."""

    saved = Signal(object)  # the plan dict the recorder returned

    def __init__(self, rpc: Rpc, parent: QWidget | None = None, *, plan: FloorPlan | None = None):
        super().__init__(parent)
        self._rpc = rpc
        self._plan = plan
        self._image: bytes | None = None
        self._worker: Job | None = None
        title = "Rename floor plan" if plan else "Add floor plan"
        self.setWindowTitle(title)
        self.setMinimumWidth(440)
        apply_dialog_theme(self)
        layout = install_dialog_chrome(self, title)
        layout.setSpacing(12)

        form = QFormLayout()
        form.setHorizontalSpacing(14)
        form.setVerticalSpacing(10)
        self._name = QLineEdit(plan.name if plan else "")
        self._name.setMaxLength(MAX_NAME_CHARS)
        self._name.setPlaceholderText("For example: Ground floor")
        self._name.setAccessibleName("Floor plan name")
        self._name.textChanged.connect(self._update_save)
        form.addRow("Name", self._name)

        self._file_label = QLabel("No image chosen")
        self._file_label.setAccessibleName("Chosen image")
        set_label_role(self._file_label, "hint")
        self._choose = QPushButton("Choose image…")
        self._choose.setAccessibleName("Choose the floor plan image")
        set_button_variant(self._choose, "secondary")
        self._choose.clicked.connect(self._pick_file)
        if plan is None:
            row = QHBoxLayout()
            row.setSpacing(8)
            row.addWidget(self._choose)
            row.addWidget(self._file_label, stretch=1)
            form.addRow("Image", row)
        layout.addLayout(form)

        if plan is None:
            hint = QLabel("A PNG or JPEG file of up to 5 MB, such as a scan or a drawing.")
            hint.setWordWrap(True)
            set_label_role(hint, "hint")
            layout.addWidget(hint)

        self._error = QLabel()
        self._error.setWordWrap(True)
        set_status_tone(self._error, "error")
        self._error.hide()
        layout.addWidget(self._error)

        self._buttons = QDialogButtonBox(
            QDialogButtonBox.StandardButton.Save | QDialogButtonBox.StandardButton.Cancel
        )
        save = self._buttons.button(QDialogButtonBox.StandardButton.Save)
        save.setText("Rename" if plan else "Add plan")
        self._save = save
        self._buttons.accepted.connect(self._submit)
        self._buttons.rejected.connect(self.reject)
        style_button_box(self._buttons)
        layout.addWidget(self._buttons)
        self._name.setFocus(Qt.FocusReason.OtherFocusReason)
        self._update_save()

    # ------------------------------------------------------------------

    def _pick_file(self) -> None:
        path, _ = QFileDialog.getOpenFileName(self, "Choose floor plan image", "", IMAGE_FILTER)
        if path:
            self.set_image_file(path)

    def set_image_file(self, path: str) -> None:
        """Use the image at ``path`` (checked for size here)."""
        data, problem = read_image(path)
        self._image = data
        self._file_label.setText(os.path.basename(path) if data else "No image chosen")
        self._show_error(problem)
        if data and not self._name.text().strip():
            self._name.setText(os.path.splitext(os.path.basename(path))[0][:MAX_NAME_CHARS])
        self._update_save()

    def set_name(self, name: str) -> None:
        self._name.setText(name)

    def _update_save(self) -> None:
        ready = check_name(self._name.text()) is None
        if self._plan is None:
            ready = ready and self._image is not None
        self._save.setEnabled(ready and self._worker is None)

    def _show_error(self, text: str | None) -> None:
        self._error.setText(text or "")
        self._error.setVisible(bool(text))

    def request(self) -> tuple[str, dict[str, Any]]:
        """The call that saves what the dialog shows."""
        name = self._name.text().strip()
        if self._plan is not None:
            return "floor_plans.update", {"id": self._plan.id, "name": name}
        image = base64.b64encode(self._image or b"").decode("ascii")
        return "floor_plans.add", {"name": name, "image_b64": image}

    def _submit(self) -> None:
        if self._worker is not None:
            return
        if problem := check_name(self._name.text()):
            self._show_error(problem)
            return
        method, params = self.request()
        self._show_error(None)
        worker = Job(self._rpc, lambda rpc: rpc(method, params))
        self._worker = worker
        self._update_save()
        worker.done.connect(self._finished)
        worker.start()

    def _finished(self, result: object) -> None:
        self._worker = None
        self._update_save()
        if not isinstance(result, dict):
            logger.warning("Floor plan not saved: %s", result)
            self._show_error(f"The floor plan was not saved: {result}")
            return
        self.saved.emit(result)
        self.accept()

    def done(self, result: int) -> None:
        if self._worker is not None and self._worker.isRunning():
            self._worker.wait(3000)
        super().done(result)
