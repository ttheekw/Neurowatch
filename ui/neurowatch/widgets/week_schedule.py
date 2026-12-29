"""When a plugin runs for a camera: always, or in the parts of a week painted
on the grid of the camera's recording schedule."""

from __future__ import annotations

from copy import deepcopy
from typing import Any

from PySide6.QtCore import QTime, Signal
from PySide6.QtGui import QAction, QColor, QMouseEvent, QPainter, QPaintEvent
from PySide6.QtWidgets import (
    QComboBox,
    QHBoxLayout,
    QLabel,
    QMenu,
    QPushButton,
    QTimeEdit,
    QVBoxLayout,
    QWidget,
)

from neurowatch.models.recording_policy import DAYS, weekly_slots
from neurowatch.models.week_schedule import (
    MAX_WINDOWS,
    NEW_WINDOW,
    PAUSED,
    RUNS,
    paint_week,
    week_problem,
    week_rules,
    week_windows,
)
from neurowatch.theme import set_button_variant, set_label_role
from neurowatch.widgets.form_parts import Segmented
from neurowatch.widgets.recording_schedule import RecordingSchedule, mode_color
from neurowatch.widgets.wheel_guard import guard_wheel

NOTHING_PAINTED = (
    "Nothing is painted yet, so it always runs. Drag over the days and hours it should run."
)
HINT = "Drag over days and hours to paint them. An end before the start continues overnight."


class WeekGrid(RecordingSchedule):
    """The recording schedule's grid with two states: runs, and paused."""

    def __init__(self) -> None:
        super().__init__()
        self.default = PAUSED
        self.brush = RUNS
        self.setAccessibleName("When it runs, by day and hour")
        self.setAccessibleDescription(
            "Drag to paint days and times. Arrow keys move; Space paints; Delete pauses."
        )

    def mouseMoveEvent(self, event: QMouseEvent) -> None:
        super().mouseMoveEvent(event)
        day, minute = self._cell(event.position().toPoint())
        state = "Runs" if self._slots[day * 1440 + minute] else "Paused"
        self.setToolTip(f"{DAYS[day]} {minute // 60:02}:{minute % 60:02} · {state}")


class _Swatch(QWidget):
    """A colour of the grid, for its legend."""

    def __init__(self, mode: str, faint: bool = False) -> None:
        super().__init__()
        self._color = QColor(mode_color(mode))
        if faint:
            self._color.setAlpha(80)
        self.setFixedSize(12, 12)

    def paintEvent(self, _event: QPaintEvent) -> None:
        painter = QPainter(self)
        painter.setRenderHint(QPainter.RenderHint.Antialiasing)
        painter.setPen(QColor(0, 0, 0, 0))
        painter.setBrush(self._color)
        painter.drawRoundedRect(self.rect().adjusted(0, 0, -1, -1), 3, 3)


class _Window(QWidget):
    """One window to the minute: its days, start and end."""

    changed = Signal()
    removed = Signal()

    def __init__(self, window: dict[str, Any]) -> None:
        super().__init__()
        row = QHBoxLayout(self)
        row.setContentsMargins(0, 0, 0, 0)
        row.setSpacing(8)
        self._days = QPushButton()
        self._days.setAccessibleName("Days")
        self._days.setMinimumWidth(210)
        menu = QMenu(self._days)
        self._actions: list[QAction] = []
        for number, name in enumerate(DAYS):
            action = menu.addAction(name)
            action.setCheckable(True)
            action.setChecked(number in window["days"])
            action.toggled.connect(self._days_changed)
            self._actions.append(action)
        self._days.setMenu(menu)
        row.addWidget(self._days)
        self._start, self._end = QTimeEdit(), QTimeEdit()
        for edit, key, word in ((self._start, "start", "from"), (self._end, "end", "until")):
            label = QLabel(word)
            set_label_role(label, "hint")
            row.addWidget(label)
            edit.setDisplayFormat("HH:mm")
            edit.setTime(QTime.fromString(window[key], "HH:mm"))
            edit.setAccessibleName("Starts" if key == "start" else "Stops")
            edit.timeChanged.connect(lambda _time: self.changed.emit())
            row.addWidget(edit)
        guard_wheel(self, self._start, self._end)
        remove = QPushButton("Remove")
        set_button_variant(remove, "ghost")
        remove.clicked.connect(self.removed)
        row.addWidget(remove)
        row.addStretch(1)
        self._name_days()

    def _name_days(self) -> None:
        days = [DAYS[day] for day in self.value()["days"]]
        self._days.setText("Every day" if len(days) == 7 else ", ".join(days) or "Choose days…")

    def _days_changed(self) -> None:
        self._name_days()
        self.changed.emit()

    def value(self) -> dict[str, Any]:
        return {
            "days": [day for day, action in enumerate(self._actions) if action.isChecked()],
            "start": self._start.time().toString("HH:mm"),
            "end": self._end.time().toString("HH:mm"),
        }


class WeekSchedule(QWidget):
    changed = Signal()

    def __init__(self, value: object, parent: QWidget | None = None) -> None:
        super().__init__(parent)
        self._windows = week_windows(week_rules(value))
        self._history: list[list[dict[str, Any]]] = []
        self._rows: list[_Window] = []
        layout = QVBoxLayout(self)
        layout.setContentsMargins(0, 0, 0, 0)
        layout.setSpacing(10)
        self.mode = Segmented((("Always", "always"), ("Only at chosen times", "times")))
        self.mode.setAccessibleName("When it runs")
        self.mode.set_value("times" if self._windows else "always")
        layout.addWidget(self.mode)

        self._body = QWidget()
        body = QVBoxLayout(self._body)
        body.setContentsMargins(0, 0, 0, 0)
        body.setSpacing(10)
        layout.addWidget(self._body)
        tools = QHBoxLayout()
        tools.setSpacing(8)
        paint = QLabel("Paint")
        set_label_role(paint, "hint")
        tools.addWidget(paint)
        self.brush = Segmented((("Runs", RUNS), ("Paused", None)))
        self.brush.setAccessibleName("Paint with")
        tools.addWidget(self.brush)
        tools.addStretch(1)
        self.resolution = QComboBox()
        self.resolution.addItem("Hour steps", 60)
        self.resolution.addItem("15-minute steps", 15)
        self.resolution.setAccessibleName("Paint in steps of")
        guard_wheel(self, self.resolution)
        tools.addWidget(self.resolution)
        self.undo_button = QPushButton("Undo")
        set_button_variant(self.undo_button, "ghost")
        self.undo_button.setEnabled(False)
        tools.addWidget(self.undo_button)
        body.addLayout(tools)
        self.grid = WeekGrid()
        body.addWidget(self.grid)
        legend = QHBoxLayout()
        legend.setSpacing(6)
        for text, swatch in (("Runs", _Swatch(RUNS)), ("Paused", _Swatch(PAUSED, faint=True))):
            legend.addWidget(swatch)
            label = QLabel(text)
            set_label_role(label, "hint")
            legend.addWidget(label)
            legend.addSpacing(10)
        legend.addStretch(1)
        body.addLayout(legend)
        self.note = QLabel()
        self.note.setWordWrap(True)
        set_label_role(self.note, "hint")
        body.addWidget(self.note)
        self.exact = QPushButton("Exact Times…")
        self.exact.setCheckable(True)
        self.exact.setToolTip("Change the times to the minute")
        set_button_variant(self.exact, "ghost")
        exact = QHBoxLayout()
        exact.addWidget(self.exact)
        exact.addStretch(1)
        body.addLayout(exact)
        self._exact_box = QWidget()
        exact_layout = QVBoxLayout(self._exact_box)
        exact_layout.setContentsMargins(0, 0, 0, 0)
        exact_layout.setSpacing(6)
        self._row_layout = QVBoxLayout()
        self._row_layout.setSpacing(6)
        exact_layout.addLayout(self._row_layout)
        self.add = QPushButton("Add Time")
        set_button_variant(self.add, "secondary")
        add = QHBoxLayout()
        add.addWidget(self.add)
        add.addStretch(1)
        exact_layout.addLayout(add)
        self._exact_box.hide()
        body.addWidget(self._exact_box)

        self.exact.toggled.connect(self._exact_box.setVisible)
        self.mode.changed.connect(lambda _mode: self._refresh(emit=True))
        self.brush.changed.connect(lambda _value: self._brush_changed())
        self.resolution.currentIndexChanged.connect(lambda _index: self._brush_changed())
        self.grid.painted.connect(self.paint)
        self.undo_button.clicked.connect(self.undo)
        self.add.clicked.connect(self._add)
        self._fill_rows()
        self._refresh()

    # What is saved: nothing at all is "always".
    def values(self) -> list[dict[str, Any]]:
        return deepcopy(self._windows) if self.mode.value() == "times" else []

    def problem(self) -> str | None:
        """Why the times cannot be saved."""
        problem = week_problem(self.values())
        return f"When it runs: {problem}" if problem else None

    def paint(self, first: int, last: int, start: int, end: int, mode: str | None) -> None:
        try:
            painted = paint_week(self._windows, first, last, start, end, mode is not None)
        except ValueError as error:
            self.note.setText(str(error))
            return
        if weekly_slots(week_rules(painted)) == weekly_slots(week_rules(self._windows)):
            return
        self._history = [*self._history, deepcopy(self._windows)][-20:]
        self._replace(painted)

    def undo(self) -> None:
        if self._history:
            self._replace(self._history.pop())

    def _replace(self, windows: list[dict[str, Any]]) -> None:
        self._windows = windows
        self._fill_rows()
        self._refresh(emit=True)

    def _brush_changed(self) -> None:
        mode = self.brush.value()
        self.grid.brush = mode if isinstance(mode, str) else None
        self.grid.step = int(self.resolution.currentData())
        day, minute = self.grid._cursor
        self.grid._cursor = (day, minute // self.grid.step * self.grid.step)
        self.grid.update()

    def _fill_rows(self) -> None:
        for row in self._rows:
            self._row_layout.removeWidget(row)
            row.hide()
            row.deleteLater()
        self._rows = []
        for window in self._windows:
            self._add_row(window)

    def _add_row(self, window: dict[str, Any]) -> None:
        row = _Window(window)
        row.changed.connect(self._rows_changed)
        row.removed.connect(lambda: self._remove(row))
        self._rows.append(row)
        self._row_layout.addWidget(row)

    def _add(self) -> None:
        self._add_row(NEW_WINDOW)
        self._rows_changed()

    def _remove(self, row: _Window) -> None:
        self._rows.remove(row)
        self._row_layout.removeWidget(row)
        row.hide()
        row.deleteLater()
        self._rows_changed()

    def _rows_changed(self) -> None:
        self._windows = [row.value() for row in self._rows]
        self._refresh(emit=True)

    def _refresh(self, *, emit: bool = False) -> None:
        self._body.setVisible(self.mode.value() == "times")
        problem = week_problem(self._windows)
        self.grid.setEnabled(problem is None)
        if problem is None:
            self.grid.set_schedule(weekly_slots(week_rules(self._windows)), PAUSED)
        self.note.setText(problem or (HINT if self._windows else NOTHING_PAINTED))
        self.undo_button.setEnabled(bool(self._history) and problem is None)
        self.add.setEnabled(len(self._rows) < MAX_WINDOWS)
        if emit:
            self.changed.emit()
