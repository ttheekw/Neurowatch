"""Scroll a part of a page that was just opened into view."""

from __future__ import annotations

from PySide6.QtCore import QEasingCurve, QObject, QPoint, QPropertyAnimation, QTimer
from PySide6.QtWidgets import QScrollArea, QScrollBar, QWidget

#: Room kept above and below what is shown, and how long the scrolling takes.
MARGIN = 12
DURATION_MS = 200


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


def _glide(bar: QScrollBar, target: int) -> None:
    target = max(bar.minimum(), min(bar.maximum(), target))
    if target == bar.value():
        return
    glide = QPropertyAnimation(bar, b"value", bar)
    glide.setDuration(DURATION_MS)
    glide.setEasingCurve(QEasingCurve.Type.OutCubic)
    glide.setStartValue(bar.value())
    glide.setEndValue(target)
    # The user's own scrolling wins.
    bar.sliderPressed.connect(glide.stop)
    bar.actionTriggered.connect(lambda _action: glide.stop())
    glide.start(QPropertyAnimation.DeletionPolicy.DeleteWhenStopped)
