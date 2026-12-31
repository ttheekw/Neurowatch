"""Building blocks of a plugin's settings form: a searchable, scrolling
multi-choice list, a grid that wraps its cells to the width it has, and a
setting block (title, control, visible description)."""

from __future__ import annotations

from collections.abc import Mapping, Sequence

from PySide6.QtCore import Qt, QTimer, Signal
from PySide6.QtGui import QResizeEvent, QShowEvent
from PySide6.QtWidgets import (
    QCheckBox,
    QComboBox,
    QDoubleSpinBox,
    QGridLayout,
    QHBoxLayout,
    QLabel,
    QLineEdit,
    QPushButton,
    QScrollArea,
    QSpinBox,
    QVBoxLayout,
    QWidget,
)

from neurowatch.models.plugins import chosen_first, needs_scroll, short_list
from neurowatch.theme import set_button_variant, set_label_role
from neurowatch.utils.forms import name_box


class _FlowBody(QWidget):
    """The check boxes of a :class:`ChoiceList`, in as many columns as fit.
    They are placed when the width is first known and again only when the
    column count changes."""

    placed = Signal(int)  # the rows it now has

    def __init__(self, min_column: int) -> None:
        super().__init__()
        self._boxes: list[QCheckBox] = []
        self._min_column = min_column
        self._columns = 0
        self._grid = QGridLayout(self)
        self._grid.setContentsMargins(8, 6, 8, 6)
        self._grid.setHorizontalSpacing(12)
        self._grid.setVerticalSpacing(6)
        self.empty: QLabel | None = None

    def set_boxes(self, boxes: Sequence[QCheckBox]) -> None:
        """The check boxes to show (made after the list first appeared)."""
        self._boxes = list(boxes)
        for box in self._boxes:
            box.setParent(self)
        if self._columns:
            self._place(self._columns)
        elif self.width() > 1:
            self._place(self.columns_for(self.width()))

    def columns_for(self, width: int) -> int:
        return max(1, (width - 16) // self._min_column)

    def resizeEvent(self, event: QResizeEvent) -> None:
        super().resizeEvent(event)
        columns = self.columns_for(self.width())
        if columns != self._columns:
            self._place(columns)

    def replace(self) -> None:
        """Lay out again after boxes were hidden or shown (no gaps)."""
        if self._columns:
            self._place(self._columns)

    def _place(self, columns: int) -> None:
        self._columns = columns
        while self._grid.count():
            self._grid.takeAt(0)
        for row in range(self._grid.rowCount()):
            self._grid.setRowStretch(row, 0)
        shown = [box for box in self._boxes if not box.isHidden()]
        for index, box in enumerate(shown):
            self._grid.addWidget(box, index // columns, index % columns)
        for column in range(columns):
            self._grid.setColumnStretch(column, 1)
        rows = -(-len(shown) // columns)
        if self.empty is not None:
            self._grid.addWidget(self.empty, rows, 0, 1, columns)
        self._grid.setRowStretch(rows + 1, 1)
        self.placed.emit(rows)


class ChoiceList(QWidget):
    """Any number of choices as check boxes in as many columns as fit. More
    than a few: only the chosen ones and the ``suggested`` ones, with a search
    box and "Show all N" for the rest, in a box that scrolls. A choice shown
    once stays where it is while it is ticked. ``boxes`` is keyed by choice."""

    changed = Signal()

    #: Height of the scrolling list, and the least width of a column.
    LIST_HEIGHT = 200
    ROW_HEIGHT = 26
    MIN_COLUMN = 160

    def __init__(
        self,
        choices: Sequence[str],
        labels: Mapping[str, str] | None = None,
        chosen: Sequence[str] = (),
        *,
        noun: str = "options",
        suggested: Sequence[str] = (),
        parent: QWidget | None = None,
    ) -> None:
        super().__init__(parent)
        labels = labels or {}
        self.scrolls = needs_scroll(len(choices))
        outer = QVBoxLayout(self)
        outer.setContentsMargins(0, 0, 0, 0)
        outer.setSpacing(6)
        self._choices = list(choices)
        self._labels = dict(labels)
        self._suggested = list(suggested)
        self._initial = [c for c in self._choices if c in set(chosen)]
        self._boxes: dict[str, QCheckBox] | None = None
        #: What the closed list shows: grows when something else is ticked.
        self._shown: set[str] = set()
        self._body = _FlowBody(self.MIN_COLUMN)
        body = self._body
        if not self.scrolls:
            outer.addWidget(body)
            self._ensure()
            return
        row = QHBoxLayout()
        row.setSpacing(12)
        self.search = QLineEdit()
        self.search.setPlaceholderText(f"Search {noun}")
        self.search.setClearButtonEnabled(True)
        self.search.setAccessibleName(f"Search {noun}")
        self.search.textChanged.connect(self._filter)
        row.addWidget(self.search, 1)
        self.show_all = show_all_button(len(self._choices))
        self.show_all.toggled.connect(self._filter)
        row.addWidget(self.show_all)
        self.summary = QLabel()
        set_label_role(self.summary, "hint")
        row.addWidget(self.summary)
        outer.addLayout(row)
        self.empty = QLabel(f"No {noun} match.")
        set_label_role(self.empty, "hint")
        self.empty.setParent(body)
        self.empty.hide()
        body.empty = self.empty
        scroll = QScrollArea()
        scroll.setWidgetResizable(True)
        scroll.setObjectName("kindList")
        body.setObjectName("kindRows")
        scroll.viewport().setAutoFillBackground(False)
        scroll.setHorizontalScrollBarPolicy(Qt.ScrollBarPolicy.ScrollBarAlwaysOff)
        scroll.setWidget(body)
        scroll.setMinimumHeight(self.ROW_HEIGHT + 14)
        scroll.setMaximumHeight(self.LIST_HEIGHT)
        self._scroll = scroll
        body.placed.connect(self._fit)
        outer.addWidget(scroll)
        self._summarise()

    @property
    def boxes(self) -> dict[str, QCheckBox]:
        """The check boxes by choice; a long list makes them when it first
        appears (or when asked), so opening a form stays quick."""
        return self._ensure()

    def _ensure(self) -> dict[str, QCheckBox]:
        if self._boxes is None:
            picked = set(self._initial)
            boxes: dict[str, QCheckBox] = {}
            for choice in self._choices:
                box = self._box(choice)
                box.setChecked(choice in picked)
                box.toggled.connect(self._toggled)
                boxes[choice] = box
            self._boxes = boxes
            order = chosen_first(self._choices, self._initial) if self.scrolls else self._choices
            self._body.set_boxes([boxes[c] for c in order])
            if self.scrolls:
                self._shown = set(short_list(self._choices, self._initial, self._suggested))
                self._filter()
        return self._boxes

    def showEvent(self, event: QShowEvent) -> None:
        super().showEvent(event)
        if self._boxes is None:
            QTimer.singleShot(0, self._ensure)

    def set_values(self, chosen: Sequence[str]) -> None:
        picked = set(chosen)
        for choice, box in self.boxes.items():
            box.setChecked(choice in picked)
        if self.scrolls:
            self._shown = set(short_list(self._choices, list(chosen), self._suggested))
            self._filter()

    def values(self) -> list[str]:
        if self._boxes is None:
            return list(self._initial)
        return [choice for choice, box in self._boxes.items() if box.isChecked()]

    def set_suggested(self, suggested: Sequence[str]) -> None:
        """Choices to offer beside the chosen ones (what the detector looks for)."""
        if not self.scrolls or list(suggested) == self._suggested:
            return
        self._suggested = list(suggested)
        if self._boxes is not None:
            self._shown = set(short_list(self._choices, self.values(), self._suggested))
            self._filter()

    def _toggled(self, _on: bool) -> None:
        if self.scrolls:
            self._shown.update(self.values())
            self._summarise()
        self.changed.emit()

    def _box(self, choice: str) -> QCheckBox:
        return QCheckBox(self._labels.get(choice, choice))

    def _matches(self, choice: str, needle: str) -> bool:
        label = self._labels.get(choice, choice)
        return needle in label.casefold() or needle in choice.casefold()

    def _summarise(self) -> None:
        self.summary.setText(f"{len(self.values())} chosen")

    def _filter(self, *_args: object) -> None:
        needle = self.search.text().strip().casefold()
        everything = self.show_all.isChecked()
        shown = 0
        for choice, box in self.boxes.items():
            if needle:
                visible = self._matches(choice, needle)
            else:
                visible = everything or choice in self._shown
            box.setVisible(visible)
            shown += visible
        self.empty.setVisible(shown == 0)
        self._body.replace()

    def _fit(self, rows: int) -> None:
        """As tall as the rows it shows, up to ``LIST_HEIGHT``."""
        self._scroll.setFixedHeight(
            min(self.LIST_HEIGHT, max(1, rows) * (self.ROW_HEIGHT + 6) + 14)
        )


class CameraChoiceList(ChoiceList):
    """The cameras something applies to, the chosen ones first. More than a few
    get a search and scroll in their own box, so a window stays as tall with 256
    cameras as with a dozen. ``boxes`` and ``values`` go by camera id."""

    #: Longer names end in "…"; the tooltip has all of it.
    NAME_WIDTH = 120

    def __init__(
        self,
        cameras: Sequence[tuple[str, str]],
        chosen: Sequence[str] = (),
        parent: QWidget | None = None,
    ) -> None:
        super().__init__(
            [camera_id for camera_id, _name in cameras],
            dict(cameras),
            chosen,
            noun="cameras",
            parent=parent,
        )
        if self.scrolls:
            # Every camera is a likely choice: none waits behind "Show all".
            self.show_all.setChecked(True)
            self.show_all.hide()
            self._fit(len(cameras))
        self.setContentsMargins(24, 0, 0, 0)

    def _box(self, choice: str) -> QCheckBox:
        return name_box(self._labels[choice], self.NAME_WIDTH)

    def _matches(self, choice: str, needle: str) -> bool:
        return needle in self._labels[choice].casefold()  # its id means nothing to people


def show_all_button(count: int) -> QPushButton:
    """Opens a long list that otherwise shows only what is in use."""
    button = QPushButton(f"Show all {count}")
    button.setCheckable(True)
    set_button_variant(button, "ghost")
    button.toggled.connect(lambda on: button.setText("Show fewer" if on else f"Show all {count}"))
    return button


class FieldGrid(QWidget):
    """Cells laid out in as many columns as fit (at most ``max_columns``, each
    at least ``cell_width`` wide), re-flowed when the width changes. Cells
    hidden with ``hide()`` leave no gap after :meth:`relayout`."""

    def __init__(
        self, cell_width: int = 230, max_columns: int = 3, parent: QWidget | None = None
    ) -> None:
        super().__init__(parent)
        self._cell_width = cell_width
        self._max_columns = max_columns
        self._cells: list[QWidget] = []
        self._wide: set[QWidget] = set()
        self._columns = 0
        self._grid = QGridLayout(self)
        self._grid.setContentsMargins(0, 0, 0, 0)
        self._grid.setHorizontalSpacing(16)
        self._grid.setVerticalSpacing(10)

    def add(self, cell: QWidget, *, wide: bool = False) -> None:
        """``wide``: the cell has a row of its own."""
        cell.setParent(self)  # a parentless widget counts as hidden
        if wide:
            self._wide.add(cell)
        self._cells.append(cell)
        self._columns = 0
        self.relayout()

    def columns_for(self, width: int) -> int:
        return max(1, min(self._max_columns, width // self._cell_width))

    def relayout(self) -> None:
        columns = self.columns_for(self.width() if self.width() > 1 else 10_000)
        self._columns = columns
        for cell in self._cells:
            # Not takeAt(): its item would live on and stay the one Qt tells about
            # a new height, so a cell that grows later would be squashed.
            self._grid.removeWidget(cell)
        row = column = 0
        for cell in self._cells:
            if cell.isHidden():
                continue
            wide = cell in self._wide
            if column and (wide or column == columns):
                row, column = row + 1, 0
            span = columns if wide else 1
            self._grid.addWidget(cell, row, column, 1, span, Qt.AlignmentFlag.AlignTop)
            column += span
        for column in range(self._max_columns):
            self._grid.setColumnStretch(column, 1 if column < columns else 0)

    def resizeEvent(self, event: object) -> None:
        super().resizeEvent(event)  # type: ignore[arg-type]
        if self.columns_for(self.width()) != self._columns:
            self.relayout()


def setting_block(
    title: str, control: QWidget, description: str = "", *, with_title: bool = True
) -> QWidget:
    """A setting: its title, its control and, in muted wrapped text, its
    description (``with_title`` False for a check box that carries its own)."""
    block = QWidget()
    layout = QVBoxLayout(block)
    layout.setContentsMargins(0, 0, 0, 0)
    layout.setSpacing(4)
    if with_title:
        label = QLabel(title)
        label.setWordWrap(True)
        set_label_role(label, "emphasis")
        layout.addWidget(label)
    if isinstance(control, (QSpinBox, QDoubleSpinBox, QComboBox)):
        control.setMinimumWidth(120)
        layout.addWidget(control, 0, Qt.AlignmentFlag.AlignLeft)
    else:
        layout.addWidget(control)
    if description:
        note = QLabel(description)
        note.setWordWrap(True)
        set_label_role(note, "hint")
        layout.addWidget(note)
    return block
