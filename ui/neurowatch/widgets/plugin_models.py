"""The models of a detection plugin: ``ModelsCard`` on the plugin's page lists
them with their state, and adds and removes the user's own where the plugin
runs on this computer (``models.detect_models``)."""

from __future__ import annotations

import logging
from collections.abc import Callable
from pathlib import Path

import shiboken6
from PySide6.QtCore import Qt, QTimer, Signal
from PySide6.QtGui import QHideEvent, QShowEvent
from PySide6.QtWidgets import (
    QDialog,
    QDialogButtonBox,
    QFileDialog,
    QFrame,
    QGridLayout,
    QHBoxLayout,
    QLabel,
    QLineEdit,
    QPushButton,
    QVBoxLayout,
    QWidget,
)

from neurowatch.dialogs.message import ask, show_message
from neurowatch.models import detect_models
from neurowatch.models.detect_models import Library, LibraryModel
from neurowatch.models.plugins import PluginModel
from neurowatch.theme import (
    apply_form_theme,
    set_button_variant,
    set_label_role,
    set_status_tone,
    style_button_box,
)
from neurowatch.utils.dialogs import run_dialog
from neurowatch.utils.threads import Worker
from neurowatch.widgets.form_parts import settings_card
from neurowatch.widgets.window_chrome import install_dialog_chrome

logger = logging.getLogger(__name__)

_POLL_MS = 1000


class _Copy(Worker):
    """Copies a model (up to hundreds of MB) off the UI thread."""

    done = Signal(object)  # None, or the exception

    def __init__(self, folder: Path, file: Path, name: str, classes: Path | None) -> None:
        super().__init__()
        self._job = (folder, file, name, classes)

    def run(self) -> None:
        try:
            detect_models.hand_over(*self._job)
        except OSError as error:
            self.done.emit(error)
            return
        self.done.emit(None)


class AddModelDialog(QDialog):
    """Choose a model file and name it. Closes once it is with the plugin."""

    def __init__(self, folder: Path, taken: list[str], parent: QWidget | None = None) -> None:
        super().__init__(parent)
        self._folder = folder
        self._taken = taken
        self._worker: _Copy | None = None
        self.setWindowTitle("Add a detection model")
        self.setMinimumWidth(560)
        apply_form_theme(self)
        layout = install_dialog_chrome(self, "Add a detection model")
        layout.setSpacing(12)
        about = QLabel(
            "Add a model you trained or downloaded, as an ONNX file: YOLOX, YOLOv5 to v12 or "
            "YOLO26, with a fixed square input. NeuroWatch Detect checks it, then loads it. "
            "Add only models you trust."
        )
        about.setWordWrap(True)
        set_label_role(about, "hint")
        layout.addWidget(about)
        form = QGridLayout()
        form.setHorizontalSpacing(12)
        form.setVerticalSpacing(12)
        form.setColumnStretch(1, 1)
        self.file_edit = QLineEdit()
        self.file_edit.setPlaceholderText("The .onnx file")
        self.file_edit.setAccessibleName("Model file")
        self.file_button = QPushButton("Browse…")
        self.name_edit = QLineEdit()
        self.name_edit.setMaxLength(detect_models.MAX_NAME)
        self.name_edit.setPlaceholderText("For example: Site vehicles")
        self.name_edit.setAccessibleName("Model name")
        self.classes_edit = QLineEdit()
        self.classes_edit.setPlaceholderText("Only if the model does not name what it detects")
        self.classes_edit.setAccessibleName("Class file")
        self.classes_button = QPushButton("Browse…")
        rows: tuple[tuple[str, QLineEdit, QPushButton | None], ...] = (
            ("Model", self.file_edit, self.file_button),
            ("Name", self.name_edit, None),
            ("Class file (optional)", self.classes_edit, self.classes_button),
        )
        for row, (text, edit, button) in enumerate(rows):
            form.addWidget(QLabel(text), row, 0)
            form.addWidget(edit, row, 1)
            if button is not None:
                set_button_variant(button, "secondary")
                form.addWidget(button, row, 2)
        self.file_button.clicked.connect(self._browse)
        self.classes_button.clicked.connect(self._browse_classes)
        self.file_edit.textChanged.connect(self._name_from_file)
        layout.addLayout(form)
        self.problem = QLabel("")
        self.problem.setWordWrap(True)
        set_status_tone(self.problem, "error")
        self.problem.hide()
        layout.addWidget(self.problem)
        self.buttons = QDialogButtonBox(
            QDialogButtonBox.StandardButton.Ok | QDialogButtonBox.StandardButton.Cancel
        )
        self.add_button = self.buttons.button(QDialogButtonBox.StandardButton.Ok)
        self.add_button.setText("Add Model")
        self.buttons.accepted.connect(self.accept)
        self.buttons.rejected.connect(self.reject)
        style_button_box(self.buttons)
        layout.addWidget(self.buttons)
        self._suggested = ""

    def _browse(self) -> None:
        path, _ = QFileDialog.getOpenFileName(self, "Choose a model", "", "ONNX models (*.onnx)")
        if path:
            self.file_edit.setText(path)

    def _browse_classes(self) -> None:
        path, _ = QFileDialog.getOpenFileName(
            self, "Choose a class file", "", "JSON files (*.json)"
        )
        if path:
            self.classes_edit.setText(path)

    def _name_from_file(self, text: str) -> None:
        """The file's name, until the user writes one."""
        if self.name_edit.text() not in ("", self._suggested):
            return
        stem = Path(text.strip()).stem if text.strip() else ""
        self._suggested = stem.replace("_", " ").replace("-", " ").strip()[: detect_models.MAX_NAME]
        self.name_edit.setText(self._suggested)

    def _say(self, text: str) -> None:
        self.problem.setText(text)
        self.problem.setVisible(bool(text))

    def accept(self) -> None:
        if self._worker is not None:
            return
        file, name = self.file_edit.text().strip(), self.name_edit.text().strip()
        classes = self.classes_edit.text().strip()
        problem = detect_models.model_problem(file, name, self._taken)
        if problem is None and classes and not Path(classes).is_file():
            problem = "The class file cannot be read."
        self._say(problem or "")
        if problem is not None:
            return
        self._busy(True)
        self._worker = _Copy(self._folder, Path(file), name, Path(classes) if classes else None)
        self._worker.done.connect(self._copied)
        self._worker.start()

    def _busy(self, on: bool) -> None:
        self.buttons.setEnabled(not on)
        self.add_button.setText("Copying…" if on else "Add Model")

    def _copied(self, error: object) -> None:
        self._worker = None
        self._busy(False)
        if error is not None:
            logger.warning("Could not hand a model to the plugin: %s", error)
            self._say(f"The model could not be copied: {error}")
            return
        QDialog.accept(self)

    def reject(self) -> None:
        if self._worker is None:
            super().reject()


class ModelsCard(QWidget):
    """The plugin's models. ``offered``: as its settings schema lists them, all
    there is to show when it runs on another computer. ``users(prefix)`` names
    the cameras that use a model."""

    def __init__(
        self,
        offered: list[PluginModel],
        users: Callable[[PluginModel], list[str]],
        *,
        folder: Path | None,
        connected: Callable[[], bool],
        parent: QWidget | None = None,
    ) -> None:
        super().__init__(parent)
        self._offered = offered
        self._users = users
        self._folder = folder
        self._connected = connected
        self._shown: object = None
        layout = QVBoxLayout(self)
        layout.setContentsMargins(0, 0, 0, 0)
        card, body, heading = settings_card(
            "Models",
            "What looks at the pictures. Each camera chooses its models in its settings.",
        )
        self.add_button = QPushButton("Add Model…")
        set_button_variant(self.add_button, "secondary")
        self.add_button.clicked.connect(self._add)
        heading.addWidget(self.add_button, 0, Qt.AlignmentFlag.AlignTop)
        self._rows = QVBoxLayout()
        self._rows.setSpacing(0)
        body.addLayout(self._rows)
        self.note = QLabel(
            "To add a model, use NeuroWatch on the computer NeuroWatch Detect runs on, or "
            "nw-detect models add there."
        )
        self.note.setWordWrap(True)
        set_label_role(self.note, "hint")
        body.addWidget(self.note)
        layout.addWidget(card)
        self._timer = QTimer(self)
        self._timer.setInterval(_POLL_MS)
        self._timer.timeout.connect(self.refresh)
        self.refresh()

    def showEvent(self, event: QShowEvent) -> None:
        super().showEvent(event)
        if self._folder is not None:
            self._timer.start()

    def hideEvent(self, event: QHideEvent) -> None:
        super().hideEvent(event)
        self._timer.stop()

    def refresh(self) -> None:
        """Show the models as they are now (rows are made only on a change)."""
        library = detect_models.read_library(self._folder) if self._folder is not None else None
        here = library is not None
        if library is None:
            library = Library(
                tuple(
                    LibraryModel(m.ident, m.name, m.ready, m.kinds, error=m.error)
                    for m in self._offered
                )
            )
        state = (library, here, self._connected())
        if state == self._shown:
            return
        self._shown = state
        self._library = library
        self.add_button.setVisible(here)
        self.note.setVisible(not here)
        while (item := self._rows.takeAt(0)) is not None:
            widget = item.widget()
            if widget is not None:
                widget.hide()
                widget.deleteLater()
        for model in library.models:
            self._rows.addWidget(self._model_row(model, here))
        for handover in library.handovers:
            if handover.error:
                row = self._row(
                    handover.name, f"Not added: {handover.error}", "Can't be used", "error"
                )
                dismiss = QPushButton("Dismiss")
                set_button_variant(dismiss, "ghost")
                dismiss.clicked.connect(lambda _c=False, t=handover.token: self._dismiss(t))
                self._line(row).addWidget(dismiss)
            elif self._connected():
                row = self._row(
                    handover.name, "NeuroWatch Detect is checking it.", "Loading…", "info"
                )
            else:
                row = self._row(
                    handover.name,
                    "It is checked when NeuroWatch Detect starts.",
                    "Waiting",
                    "muted",
                )
            self._rows.addWidget(row)

    @staticmethod
    def _line(row: QFrame) -> QHBoxLayout:
        line = row.layout()
        assert isinstance(line, QHBoxLayout)
        return line

    def _row(self, name: str, about: str, state: str, tone: str) -> QFrame:
        row = QFrame()
        row.setObjectName("pluginRow")
        line = QHBoxLayout(row)
        line.setContentsMargins(0, 10, 0, 10)
        line.setSpacing(12)
        texts = QVBoxLayout()
        texts.setSpacing(2)
        title = QLabel(name)
        set_label_role(title, "emphasis")
        note = QLabel(about)
        note.setWordWrap(True)
        set_label_role(note, "hint")
        for label in (title, note):
            label.setTextFormat(Qt.TextFormat.PlainText)
            texts.addWidget(label)
        line.addLayout(texts, 1)
        badge = QLabel(state)
        badge.setObjectName("pluginState")
        set_status_tone(badge, tone)
        line.addWidget(badge, 0, Qt.AlignmentFlag.AlignVCenter)
        return row

    def _known(self, ident: str) -> PluginModel | None:
        return next((m for m in self._offered if m.ident == ident), None)

    def _model_row(self, model: LibraryModel, here: bool) -> QFrame:
        known = self._known(model.ident)
        cameras = self._users(known) if known is not None else []
        used = "Not used by a camera" if not cameras else f"Used by {', '.join(cameras)}"
        about = " · ".join(p for p in (model.about, used) if p) if model.ready else model.error
        if not model.ready:
            row = self._row(model.name, about or "It did not load.", "Can't be used", "error")
        elif self._connected():
            row = self._row(model.name, about, "Ready", "success")
        else:
            row = self._row(model.name, about, "Not running", "muted")
        if here and model.ident:
            remove = QPushButton("Remove…")
            set_button_variant(remove, "ghost")
            remove.setAccessibleName(f"Remove {model.name}")
            remove.clicked.connect(lambda _c=False, m=model: self._remove(m, cameras))
            self._line(row).addWidget(remove)
        return row

    def _add(self) -> None:
        if self._folder is None:
            return
        taken = [m.name for m in self._library.models]
        taken += [h.name for h in self._library.handovers if not h.error]
        # The window's, not this card's: the page is rebuilt when the plugin
        # connects again (after the model before), and takes its card with it.
        run_dialog(AddModelDialog(self._folder, taken, self.window()))
        if shiboken6.isValid(self):
            self.refresh()

    def _dismiss(self, token: str) -> None:
        if self._folder is not None:
            detect_models.dismiss(self._folder, token)
            self.refresh()

    def _remove(self, model: LibraryModel, cameras: list[str]) -> None:
        if self._folder is None:
            return
        using = f"{', '.join(cameras)} will stop looking for what it detects. " if cameras else ""
        window, folder = self.window(), self._folder
        if not ask(
            window,
            "Remove model",
            f"Remove {model.name}? {using}NeuroWatch's copy of the file is deleted; the file "
            "you added it from stays.",
            yes_text="Remove",
            no_text="Cancel",
            destructive=True,
        ):
            return
        try:
            detect_models.remove_model(folder, model.ident)
        except (OSError, ValueError) as error:
            show_message(window, "Remove model", f"It could not be removed: {error}", kind="error")
        if shiboken6.isValid(self):
            self.refresh()
