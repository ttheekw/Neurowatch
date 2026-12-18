"""Name a wall layout: Save Layout and Rename Layout (Layouts menu).

The name is checked as it is typed (``models.wall_layouts.validate_name``):
the main button stays disabled and the reason shows under the field while it
cannot be used.
"""

from __future__ import annotations

from collections.abc import Sequence

from PySide6.QtCore import Qt
from PySide6.QtWidgets import QDialog, QDialogButtonBox, QLabel, QLineEdit, QWidget

from neurowatch.models.wall_layouts import MAX_NAME, LayoutNameError, validate_name
from neurowatch.theme import apply_dialog_theme, set_label_role, set_status_tone, style_button_box
from neurowatch.utils.dialogs import run_dialog
from neurowatch.widgets.window_chrome import install_dialog_chrome


class LayoutNameDialog(QDialog):
    """A layout's name, new or changed."""

    def __init__(
        self,
        parent: QWidget | None = None,
        *,
        title: str = "Save Layout",
        action: str = "Save",
        existing: Sequence[str] = (),
        renaming: str | None = None,
        initial: str = "",
    ) -> None:
        super().__init__(parent)
        self._existing = list(existing)
        self._renaming = renaming
        self._name = ""
        self.setWindowTitle(title)
        self.setMinimumWidth(400)
        apply_dialog_theme(self)
        layout = install_dialog_chrome(self, title)
        layout.setSpacing(12)

        label = QLabel("Name")
        set_label_role(label, "sectionLabel")
        layout.addWidget(label)
        self.name_edit = QLineEdit(initial)
        self.name_edit.setMaxLength(MAX_NAME)
        self.name_edit.setPlaceholderText("For example: Night shift")
        self.name_edit.setAccessibleName("Layout name")
        label.setBuddy(self.name_edit)
        layout.addWidget(self.name_edit)

        self.error = QLabel()
        self.error.setWordWrap(True)
        set_status_tone(self.error, "error")
        self.error.hide()
        layout.addWidget(self.error)

        self._buttons = QDialogButtonBox(
            QDialogButtonBox.StandardButton.Save | QDialogButtonBox.StandardButton.Cancel
        )
        save = self._buttons.button(QDialogButtonBox.StandardButton.Save)
        save.setText(action)
        self.save_button = save
        self._buttons.accepted.connect(self.accept)
        self._buttons.rejected.connect(self.reject)
        style_button_box(self._buttons)
        layout.addWidget(self._buttons)

        self.name_edit.textChanged.connect(self._check)
        self.name_edit.setFocus(Qt.FocusReason.OtherFocusReason)
        self.name_edit.selectAll()
        self._check()

    def name(self) -> str:
        """The name as it is saved (spaces tidied), once accepted."""
        return self._name

    def _check(self) -> bool:
        text = self.name_edit.text()
        try:
            self._name = validate_name(text, self._existing, renaming=self._renaming)
        except LayoutNameError as exc:
            self._name = ""
            # An empty field just started: nothing to say yet.
            self.error.setText(str(exc))
            self.error.setVisible(bool(text.strip()))
            self.save_button.setEnabled(False)
            return False
        self.error.hide()
        self.save_button.setEnabled(True)
        return True

    def accept(self) -> None:
        if self._check():
            super().accept()


def ask_layout_name(
    parent: QWidget | None,
    *,
    title: str,
    action: str,
    existing: Sequence[str],
    renaming: str | None = None,
    initial: str = "",
) -> str | None:
    """Ask for a layout name; None when cancelled."""
    dialog = LayoutNameDialog(
        parent, title=title, action=action, existing=existing, renaming=renaming, initial=initial
    )
    accepted = run_dialog(dialog) == QDialog.DialogCode.Accepted
    return dialog.name() if accepted else None
