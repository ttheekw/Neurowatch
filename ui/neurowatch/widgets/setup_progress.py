"""A compact step-by-step list for a camera check or setup in progress.

Each row shows one step the recorder reports (``ProgressStep``): a mark for
its state, its label and what it found or what went wrong, and under a
failed or warned step what to do next. The rows are reused as the list is
polled again, so an update is a few label changes on the UI thread and
never a network call.
"""

from __future__ import annotations

from collections.abc import Sequence

from PySide6.QtCore import Qt
from PySide6.QtWidgets import QGridLayout, QLabel, QVBoxLayout, QWidget

from neurowatch.models.discovery import ProgressStep
from neurowatch.theme import set_label_role, set_status_tone

#: Mark and tone per step state.
MARKS: dict[str, tuple[str, str]] = {
    "pending": ("○", "muted"),
    "running": ("◌", "info"),
    "ok": ("✓", "success"),
    "warning": ("!", "warning"),
    "failed": ("✕", "error"),
    "skipped": ("–", "muted"),
}


class _Row:
    def __init__(self, grid: QGridLayout, row: int) -> None:
        self.mark = QLabel()
        self.mark.setFixedWidth(16)
        self.mark.setAlignment(Qt.AlignmentFlag.AlignHCenter | Qt.AlignmentFlag.AlignTop)
        self.text = QLabel()
        self.text.setWordWrap(True)
        self.text.setTextFormat(Qt.TextFormat.PlainText)
        self.hint = QLabel()
        self.hint.setWordWrap(True)
        self.hint.setTextFormat(Qt.TextFormat.PlainText)
        set_label_role(self.hint, "hint")
        grid.addWidget(self.mark, row * 2, 0)
        grid.addWidget(self.text, row * 2, 1)
        grid.addWidget(self.hint, row * 2 + 1, 1)
        self.state = ""

    def show(self, step: ProgressStep) -> None:
        mark, tone = MARKS.get(step.status, MARKS["pending"])
        self.mark.setText(mark)
        text = step.label if not step.detail else f"{step.label} — {step.detail}"
        if step.status == "running":
            text = f"{step.label}…" if not step.detail else f"{step.label}… {step.detail}"
        self.text.setText(text)
        if step.status != self.state:
            set_status_tone(self.mark, tone)
            set_status_tone(self.text, "muted" if step.status in ("pending", "skipped") else tone)
            self.state = step.status
        hint = step.hint if step.status in ("failed", "warning") else None
        self.hint.setText(hint or "")
        self.hint.setVisible(bool(hint))
        self.mark.setVisible(True)
        self.text.setVisible(True)

    def hide(self) -> None:
        for label in (self.mark, self.text, self.hint):
            label.setVisible(False)


class SetupProgress(QWidget):
    """The steps of one check or setup; hidden while there are none."""

    def __init__(self, parent: QWidget | None = None) -> None:
        super().__init__(parent)
        self.setObjectName("setupProgress")
        outer = QVBoxLayout(self)
        outer.setContentsMargins(0, 2, 0, 2)
        outer.setSpacing(0)
        self._grid = QGridLayout()
        self._grid.setContentsMargins(0, 0, 0, 0)
        self._grid.setHorizontalSpacing(6)
        self._grid.setVerticalSpacing(1)
        self._grid.setColumnStretch(1, 1)
        outer.addLayout(self._grid)
        self._rows: list[_Row] = []
        self._steps: tuple[ProgressStep, ...] = ()
        self.setVisible(False)

    def set_steps(self, steps: Sequence[ProgressStep]) -> None:
        self._steps = tuple(steps)
        while len(self._rows) < len(self._steps):
            self._rows.append(_Row(self._grid, len(self._rows)))
        for row, step in zip(self._rows, self._steps, strict=False):
            row.show(step)
        for row in self._rows[len(self._steps) :]:
            row.hide()
        self.setVisible(bool(self._steps))

    def clear(self) -> None:
        self.set_steps(())

    def steps(self) -> tuple[ProgressStep, ...]:
        return self._steps

    def current(self) -> ProgressStep | None:
        """The step running now, else the last one that finished."""
        running = [s for s in self._steps if s.status == "running"]
        if running:
            return running[0]
        done = [s for s in self._steps if s.status not in ("pending", "skipped")]
        return done[-1] if done else None

    def row_texts(self) -> list[str]:
        """Each shown row's mark and text (for tests and accessibility)."""
        return [
            f"{row.mark.text()} {row.text.text()}"
            for row, _ in zip(self._rows, self._steps, strict=False)
        ]

    def hints(self) -> list[str]:
        return [
            row.hint.text()
            for row, _ in zip(self._rows, self._steps, strict=False)
            if row.hint.text()
        ]
