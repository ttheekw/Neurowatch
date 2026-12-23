"""Building blocks for settings pages: titled cards, segmented choices and
option cards. Styled by the dialog theme (``settingsCard``, ``segmented``,
``optionCard``)."""

from __future__ import annotations

from collections.abc import Iterable

from PySide6.QtCore import Qt, Signal
from PySide6.QtGui import QMouseEvent
from PySide6.QtWidgets import (
    QButtonGroup,
    QCheckBox,
    QFrame,
    QHBoxLayout,
    QLabel,
    QPushButton,
    QVBoxLayout,
    QWidget,
)

from neurowatch.theme import set_label_role


def settings_card(
    title: str, subtitle: str = "", parent: QWidget | None = None
) -> tuple[QFrame, QVBoxLayout, QHBoxLayout]:
    """A titled card: returns it, its body layout and its heading row (for
    a button beside the title)."""
    card = QFrame(parent)
    card.setObjectName("settingsCard")
    layout = QVBoxLayout(card)
    layout.setContentsMargins(16, 14, 16, 16)
    layout.setSpacing(10)
    heading = QHBoxLayout()
    heading.setSpacing(8)
    titles = QVBoxLayout()
    titles.setSpacing(2)
    label = QLabel(title)
    label.setObjectName("cardTitle")
    titles.addWidget(label)
    if subtitle:
        hint = QLabel(subtitle)
        hint.setWordWrap(True)
        set_label_role(hint, "hint")
        titles.addWidget(hint)
    heading.addLayout(titles, 1)
    layout.addLayout(heading)
    return card, layout, heading


class Fold(QFrame):
    """A section that opens from its heading. Closed, its heading still says
    what is inside: ``set_summary`` ("Defaults", "Changed: Ends after").
    ``card`` draws it as a settings card, else as a plain part of one."""

    toggled = Signal(bool)

    def __init__(self, title: str, *, card: bool = True, parent: QWidget | None = None) -> None:
        super().__init__(parent)
        self.setObjectName("settingsCard" if card else "foldPart")
        layout = QVBoxLayout(self)
        layout.setContentsMargins(*((6, 5, 6, 5) if card else (0, 0, 0, 0)))
        layout.setSpacing(0)
        self.header = QPushButton()
        self.header.setObjectName("foldHeader")
        self.header.setCheckable(True)
        self.header.setCursor(Qt.CursorShape.PointingHandCursor)
        self.header.setMinimumHeight(38 if card else 32)
        row = QHBoxLayout(self.header)
        row.setContentsMargins(10 if card else 2, 0, 10, 0)
        row.setSpacing(8)
        self._arrow = QLabel("▸")
        self._title = QLabel(title)
        self._title.setObjectName("cardTitle" if card else "foldTitle")
        self._summary = QLabel()
        set_label_role(self._summary, "hint")
        row.addWidget(self._arrow)
        row.addWidget(self._title)
        row.addStretch(1)
        row.addWidget(self._summary)
        for label in (self._arrow, self._title, self._summary):
            label.setAttribute(Qt.WidgetAttribute.WA_TransparentForMouseEvents, True)
        layout.addWidget(self.header)
        self._content = QWidget()
        self.body = QVBoxLayout(self._content)
        self.body.setContentsMargins(*((10, 8, 10, 11) if card else (0, 6, 0, 0)))
        self.body.setSpacing(12)
        self._content.hide()
        layout.addWidget(self._content)
        self.header.toggled.connect(self._toggle)
        self._name()

    @property
    def is_open(self) -> bool:
        return self.header.isChecked()

    def set_open(self, on: bool) -> None:
        self.header.setChecked(on)

    def summary(self) -> str:
        return self._summary.text()

    def set_summary(self, text: str) -> None:
        self._summary.setText(text)
        self._name()

    def _name(self) -> None:
        parts = (self._title.text(), self._summary.text())
        self.header.setAccessibleName(". ".join(p for p in parts if p))

    def _toggle(self, on: bool) -> None:
        self._arrow.setText("▾" if on else "▸")
        self._content.setVisible(on)
        self.toggled.emit(on)


class Segmented(QWidget):
    """One choice of a few, as joined buttons."""

    changed = Signal(object)

    def __init__(
        self, options: Iterable[tuple[str, object]], parent: QWidget | None = None
    ) -> None:
        super().__init__(parent)
        self.setObjectName("segmented")
        layout = QHBoxLayout(self)
        layout.setContentsMargins(0, 0, 0, 0)
        layout.setSpacing(0)
        self._group = QButtonGroup(self)
        self._group.setExclusive(True)
        self._values: list[object] = []
        options = list(options)
        for index, (text, value) in enumerate(options):
            button = QPushButton(text)
            button.setCheckable(True)
            button.setFocusPolicy(Qt.FocusPolicy.TabFocus)
            button.setProperty(
                "segment",
                "only"
                if len(options) == 1
                else "first"
                if index == 0
                else "last"
                if index == len(options) - 1
                else "middle",
            )
            self._group.addButton(button, index)
            self._values.append(value)
            layout.addWidget(button)
        layout.addStretch(1)
        self._group.idToggled.connect(self._toggled)
        if self._values:
            self.set_value(self._values[0])

    def buttons(self) -> list[QPushButton]:
        return [b for b in self._group.buttons() if isinstance(b, QPushButton)]

    def value(self) -> object:
        index = self._group.checkedId()
        return self._values[index] if 0 <= index < len(self._values) else None

    def set_value(self, value: object) -> None:
        if value in self._values:
            button = self._group.button(self._values.index(value))
            if button is not None:
                button.setChecked(True)

    def _toggled(self, index: int, checked: bool) -> None:
        if checked:
            self.changed.emit(self._values[index])


class OptionCard(QFrame):
    """A checkable card: a checkbox with a description and a status line.
    Clicking anywhere on the card toggles it."""

    def __init__(self, text: str, description: str, parent: QWidget | None = None) -> None:
        super().__init__(parent)
        self.setObjectName("optionCard")
        self.setCursor(Qt.CursorShape.PointingHandCursor)
        layout = QVBoxLayout(self)
        layout.setContentsMargins(14, 12, 14, 12)
        layout.setSpacing(6)
        self.checkbox = QCheckBox(text)
        layout.addWidget(self.checkbox)
        self.description = QLabel(description)
        self.description.setWordWrap(True)
        set_label_role(self.description, "hint")
        layout.addWidget(self.description)
        self.status = QLabel()
        self.status.setWordWrap(True)
        self.status.hide()
        layout.addWidget(self.status)
        layout.addStretch(1)
        self.checkbox.toggled.connect(self._sync)
        self._sync(self.checkbox.isChecked())

    def set_status(self, text: str, tone: str = "muted") -> None:
        self.status.setText(text)
        self.status.setProperty("tone", tone)
        self.status.style().unpolish(self.status)
        self.status.style().polish(self.status)
        self.status.setVisible(bool(text))

    def mouseReleaseEvent(self, event: QMouseEvent) -> None:
        if event.button() == Qt.MouseButton.LeftButton and self.isEnabled():
            self.checkbox.toggle()
        super().mouseReleaseEvent(event)

    def _sync(self, checked: bool) -> None:
        self.setProperty("checked", "true" if checked else "false")
        self.style().unpolish(self)
        self.style().polish(self)
