"""Inputs for the extra fields of one area or one class of a plugin's settings
(:class:`~neurowatch.models.plugins.ExtraField`): a number, a check box, a
multi-choice list, a row of numbers or a list of per-kind settings. Used by
the zone editor and the classes picker."""

from __future__ import annotations

from typing import Any

from PySide6.QtCore import QSignalBlocker, Qt, Signal
from PySide6.QtWidgets import (
    QCheckBox,
    QComboBox,
    QDoubleSpinBox,
    QFrame,
    QHBoxLayout,
    QLabel,
    QPushButton,
    QSpinBox,
    QVBoxLayout,
    QWidget,
)

from neurowatch.models.plugins import ExtraField
from neurowatch.theme import as_switch, set_button_variant, set_label_role
from neurowatch.widgets.choice_list import ChoiceList, FieldGrid, setting_block
from neurowatch.widgets.wheel_guard import guard_wheel


def number_spin(
    item: ExtraField, *, low: float | None = None, high: float | None = None
) -> QWidget:
    """A spin box for an integer or number field, within its bounds."""
    low = item.minimum if low is None else low
    high = item.maximum if high is None else high
    if item.kind == "int":
        spin = QSpinBox()
        spin.setRange(
            int(low) if low is not None else -1_000_000,
            int(high) if high is not None else 1_000_000,
        )
        spin.setSpecialValueText(item.zero)
        guard_wheel(spin, spin)
        return spin
    double = QDoubleSpinBox()
    double.setDecimals(2)
    double.setRange(
        float(low) if low is not None else -1e6, float(high) if high is not None else 1e6
    )
    double.setSpecialValueText(item.zero)
    guard_wheel(double, double)
    return double


class ChoicesInput(QWidget):
    """A multi-choice field: a few check boxes, or with many options a
    searchable scrolling list (:class:`ChoiceList`)."""

    changed = Signal()

    def __init__(self, item: ExtraField, parent: QWidget | None = None) -> None:
        super().__init__(parent)
        layout = QVBoxLayout(self)
        layout.setContentsMargins(0, 0, 0, 0)
        self.list = ChoiceList(item.choices, item.choice_labels, noun=item.title.lower())
        self.list.changed.connect(self.changed)
        self.boxes = self.list.boxes
        layout.addWidget(self.list)


class _Numbers(QWidget):
    changed = Signal()

    def __init__(self, item: ExtraField, parent: QWidget | None = None) -> None:
        super().__init__(parent)
        row = QHBoxLayout(self)
        row.setContentsMargins(0, 0, 0, 0)
        row.setSpacing(6)
        self.spins: list[QSpinBox | QDoubleSpinBox] = []
        for index in range(item.length):
            spin = number_spin(item)
            assert isinstance(spin, (QSpinBox, QDoubleSpinBox))
            spin.setAccessibleName(f"{item.title} {index + 1}")
            spin.valueChanged.connect(lambda _v: self.changed.emit())
            self.spins.append(spin)
            row.addWidget(spin)
        row.addStretch(1)


class _ObjectRow(QFrame):
    """One chosen kind's settings: its name, then its values side by side."""

    changed = Signal()

    def __init__(self, item: ExtraField, ident: str) -> None:
        super().__init__()
        self.setObjectName("kindLimits")
        self.ident = ident
        self.fields = item.item_fields
        self.inputs: dict[str, QWidget] = {}
        layout = QVBoxLayout(self)
        layout.setContentsMargins(12, 6, 12, 12)
        layout.setSpacing(4)
        header = QHBoxLayout()
        name = item.choice_labels.get(ident, ident)
        label = QLabel(name)
        label.setTextFormat(Qt.TextFormat.PlainText)
        label.setWordWrap(True)
        set_label_role(label, "emphasis")
        header.addWidget(label, 1)
        self.remove = QPushButton("Remove")
        self.remove.setAccessibleName(f"Remove {name} from {item.title}")
        set_button_variant(self.remove, "ghost")
        header.addWidget(self.remove)
        layout.addLayout(header)
        grid = FieldGrid(cell_width=165, max_columns=4)
        for extra in self.fields:
            widget = make_input(extra)
            widget.setAccessibleName(f"{extra.title} for {name}")
            widget.setToolTip(extra.description)
            self.inputs[extra.key] = widget
            grid.add(setting_block(extra.title, widget, with_title=extra.kind != "bool"))
            connect_changed(widget, self.changed.emit)
        layout.addWidget(grid)

    def set_entry(self, entry: dict[str, Any]) -> None:
        for extra in self.fields:
            set_value(self.inputs[extra.key], extra, entry[extra.key])

    def value(self) -> dict[str, Any]:
        return {"id": self.ident, **{key: get_value(widget) for key, widget in self.inputs.items()}}


class ObjectsInput(QWidget):
    """Settings for kinds to add, each only once."""

    changed = Signal()

    def __init__(self, item: ExtraField) -> None:
        super().__init__()
        self._item = item
        self._suggested: list[str] = []
        self.rows: dict[str, _ObjectRow] = {}
        layout = QVBoxLayout(self)
        layout.setContentsMargins(0, 0, 0, 0)
        layout.setSpacing(8)
        picker = QHBoxLayout()
        self.choice = QComboBox()
        self.choice.setAccessibleName(f"Object kind for {item.title}")
        self.choice.setSizeAdjustPolicy(
            QComboBox.SizeAdjustPolicy.AdjustToMinimumContentsLengthWithIcon
        )
        self.choice.setMinimumContentsLength(18)
        picker.addWidget(self.choice, 1)
        self.add = QPushButton("Add")
        self.add.setAccessibleName(f"Add object kind to {item.title}")
        set_button_variant(self.add, "secondary")
        self.add.clicked.connect(self._add)
        self.choice.currentIndexChanged.connect(self._choice_changed)
        picker.addWidget(self.add)
        layout.addLayout(picker)
        self._rows_layout = QVBoxLayout()
        self._rows_layout.setSpacing(8)
        layout.addLayout(self._rows_layout)
        self._update_choices()

    def _choice_changed(self) -> None:
        self.add.setEnabled(self.choice.currentData() is not None)

    def _update_choices(self) -> None:
        first = [ident for ident in self._item.choices if ident in self._suggested]
        others = [ident for ident in self._item.choices if ident not in self._suggested]
        available = [ident for ident in first + others if ident not in self.rows]
        self.choice.clear()
        self.choice.addItem("Choose an object kind" if available else "All kinds added")
        for ident in available:
            self.choice.addItem(self._item.choice_labels.get(ident, ident), ident)
        self.choice.setEnabled(bool(available))
        self._choice_changed()

    def set_suggested(self, suggested: list[str]) -> None:
        """Kinds to offer first: those the camera detects."""
        if suggested != self._suggested:
            self._suggested = list(suggested)
            self._update_choices()

    def _append(self, entry: dict[str, Any]) -> None:
        ident = entry["id"]
        row = _ObjectRow(self._item, ident)
        row.set_entry(entry)
        row.changed.connect(self.changed)
        row.remove.clicked.connect(lambda _checked=False: self._remove(ident))
        self.rows[ident] = row
        self._rows_layout.addWidget(row)

    def _discard(self, ident: str) -> None:
        row = self.rows.pop(ident)
        self._rows_layout.removeWidget(row)
        row.setParent(None)
        row.deleteLater()

    def _add(self) -> None:
        ident = self.choice.currentData()
        if ident in self._item.choices and ident not in self.rows:
            self._append(self._item.value_of([{"id": ident}])[0])
            self._update_choices()
            self.changed.emit()

    def _remove(self, ident: str) -> None:
        self._discard(ident)
        self._update_choices()
        self.changed.emit()

    def set_entries(self, entries: list[dict[str, Any]]) -> None:
        # Selection and canvas edits reload the values. Reuse the controls
        # when the same kinds are present, and never signal a user edit.
        with QSignalBlocker(self):
            if list(self.rows) != [entry["id"] for entry in entries]:
                for ident in list(self.rows):
                    self._discard(ident)
                for entry in entries:
                    self._append(entry)
                self._update_choices()
            else:
                for entry in entries:
                    self.rows[entry["id"]].set_entry(entry)

    def values(self) -> list[dict[str, Any]]:
        return [row.value() for row in self.rows.values()]


def make_input(item: ExtraField) -> QWidget:
    """The input for ``item`` (no value set yet; see :func:`set_value`)."""
    if item.kind == "bool":
        box = as_switch(QCheckBox(item.title))
        return box
    if item.kind == "many":
        return ChoicesInput(item)
    if item.kind == "numbers":
        return _Numbers(item)
    if item.kind == "objects":
        return ObjectsInput(item)
    spin = number_spin(item)
    spin.setAccessibleName(item.title)
    return spin


def set_value(widget: QWidget, item: ExtraField, value: object) -> None:
    """Show ``value`` (the default where it is missing or does not fit)."""
    shown: Any = item.value_of(value)
    if isinstance(widget, QCheckBox):
        widget.setChecked(bool(shown))
    elif isinstance(widget, ChoicesInput):
        widget.list.set_values(shown)
    elif isinstance(widget, _Numbers):
        for spin, number in zip(widget.spins, shown, strict=True):
            spin.setValue(number)
    elif isinstance(widget, ObjectsInput):
        widget.set_entries(shown)
    elif isinstance(widget, QSpinBox):
        widget.setValue(int(shown))
    elif isinstance(widget, QDoubleSpinBox):
        widget.setValue(float(shown))


def get_value(widget: QWidget) -> Any:
    if isinstance(widget, QCheckBox):
        return widget.isChecked()
    if isinstance(widget, ChoicesInput):
        return [choice for choice, box in widget.boxes.items() if box.isChecked()]
    if isinstance(widget, _Numbers):
        return [round(spin.value(), 3) for spin in widget.spins]
    if isinstance(widget, ObjectsInput):
        return widget.values()
    if isinstance(widget, QSpinBox):
        return widget.value()
    if isinstance(widget, QDoubleSpinBox):
        return round(widget.value(), 3)
    return None


def connect_changed(widget: QWidget, slot: Any) -> None:
    """Call ``slot()`` when the user changes the input."""
    if isinstance(widget, QCheckBox):
        widget.toggled.connect(lambda _on: slot())
    elif isinstance(widget, (ChoicesInput, _Numbers, ObjectsInput)):
        widget.changed.connect(slot)
    elif isinstance(widget, (QSpinBox, QDoubleSpinBox)):
        widget.valueChanged.connect(lambda _v: slot())
