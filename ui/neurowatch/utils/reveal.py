"""Open a part of a page in one step, and scroll it into view."""

from __future__ import annotations

from collections.abc import Iterator
from contextlib import contextmanager

from PySide6.QtCore import (
    QCoreApplication,
    QEasingCurve,
    QEvent,
    QObject,
    QPoint,
    QPropertyAnimation,
    Qt,
    QTimer,
)
from PySide6.QtWidgets import QScrollArea, QScrollBar, QWidget

#: Room kept above and below what is shown, and how long the scrolling takes.
MARGIN = 12
DURATION_MS = 200
#: Rounds of layouts that settle a page: what opens gets its width in one, its
#: columns and wrapped texts their height in the next, each parent one more.
_LAYOUT_ROUNDS = 8


@contextmanager
def in_one_step(widget: QWidget) -> Iterator[None]:
    """Show or hide parts of the scrolled page ``widget`` is on: the page is
    painted once, laid out in full. Otherwise the steps in between show (a
    part opens too tall, then shrinks) and everything below it flickers."""
    area: QScrollArea | None = None
    parent = widget.parentWidget()
    while parent is not None:
        if isinstance(parent, QScrollArea):
            area = parent
        parent = parent.parentWidget()
    if area is None or not area.isVisible() or not area.updatesEnabled():
        yield
        return
    area.setUpdatesEnabled(False)
    try:
        yield
        for _ in range(_LAYOUT_ROUNDS):
            QCoreApplication.sendPostedEvents(None, QEvent.Type.LayoutRequest.value)
    finally:
        area.setUpdatesEnabled(True)


def keep_scroll_bar_space(area: QScrollArea) -> None:
    """The page keeps its width when it grows past ``area``: the scroll bar's
    space is always there, and its handle shows only when it can scroll."""
    area.setVerticalScrollBarPolicy(Qt.ScrollBarPolicy.ScrollBarAlwaysOn)
    bar = area.verticalScrollBar()
    bar.setStyleSheet("QScrollBar::handle:vertical:disabled { background: transparent; }")
    bar.rangeChanged.connect(lambda low, high: bar.setEnabled(high > low))
    bar.setEnabled(bar.maximum() > bar.minimum())


def reveal(widget: QWidget, context: QObject | None = None) -> None:
    """Scroll every scroll area around ``widget`` so all of it shows, or its
    top when it is taller than the area. Runs once the page has laid out what
    just opened; nothing moves when it is in view already."""
    QTimer.singleShot(0, context or widget, lambda: _settle(widget))


def _settle(widget: QWidget) -> None:
    if not widget.isVisible():
        return
    # Wrapped texts get their height, and the scroll bars their range, in a
    # second pass of the layouts.
    QTimer.singleShot(0, widget, lambda: _scroll(widget))


def _scroll(widget: QWidget) -> None:
    parent = widget.parentWidget()
    while parent is not None:
        if isinstance(parent, QScrollArea):
            page = parent.widget()
            if page is not None and page.isAncestorOf(widget):
                top = widget.mapTo(page, QPoint(0, 0)).y()
                bar = parent.verticalScrollBar()
                height = parent.viewport().height()
                _glide(bar, scroll_target(bar.value(), height, top, widget.height()))
        parent = parent.parentWidget()


def scroll_target(value: int, view: int, top: int, height: int) -> int:
    """Where a view ``view`` high, scrolled to ``value``, must scroll to show
    ``height`` pixels from ``top``: no further than needed, the top first."""
    if top + height + MARGIN > value + view:
        value = top + height + MARGIN - view
    return min(value, max(0, top - MARGIN))


class _Glide(QPropertyAnimation):
    """The one animation of a scroll bar, kept as long as the bar: the bar's
    signals stay connected to it, so it must not go when it has run."""

    def __init__(self, bar: QScrollBar) -> None:
        super().__init__(bar, b"value", bar)
        self.setDuration(DURATION_MS)
        self.setEasingCurve(QEasingCurve.Type.OutCubic)
        # The user's own scrolling wins.
        bar.sliderPressed.connect(self.stop)
        bar.actionTriggered.connect(self._give_way)

    def _give_way(self, _action: int) -> None:
        self.stop()


def _glide(bar: QScrollBar, target: int) -> None:
    target = max(bar.minimum(), min(bar.maximum(), target))
    glide = bar.findChild(_Glide)
    if glide is not None:
        glide.stop()
    if target == bar.value():
        return
    if glide is None:
        glide = _Glide(bar)
    glide.setStartValue(bar.value())
    glide.setEndValue(target)
    glide.start()
