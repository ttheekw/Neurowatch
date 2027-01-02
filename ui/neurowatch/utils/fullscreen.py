"""Full screen on Windows: one pixel more than the screen, so menus show.

Windows hands a window that covers the screen exactly straight to the display
when it draws with OpenGL, as the video wall does. A menu opened over it can
then be missing, above all for remote control software, which sees what
Windows composes. A window that does not match the screen is composed with the
others, menus included. The extra row is outside the screen: at the bottom, or
at the top where another screen continues below.
"""

from __future__ import annotations

import sys

from PySide6.QtCore import QEvent, QObject, QRect, Qt, QTimer
from PySide6.QtGui import QGuiApplication, QWindowStateChangeEvent
from PySide6.QtWidgets import QWidget

from neurowatch.utils.screens import screen_of


def taller_than(screen: QRect, others: list[QRect]) -> QRect:
    """``screen`` and one row more, on a side no other screen continues."""

    def free(row: QRect) -> bool:
        return not any(other.intersects(row) for other in others)

    below = QRect(screen.left(), screen.bottom() + 1, screen.width(), 1)
    above = QRect(screen.left(), screen.top() - 1, screen.width(), 1)
    if not free(below) and free(above):
        return screen.united(above)
    return screen.united(below)


class _TallerFullScreen(QObject):
    """Keeps one window taller than its screen while it is in full screen.

    Qt on Windows takes a window for a full screen one by its exact size, so
    two of its reports are wrong here and are put right: a taller window shown
    again after it was minimized counts as normal, and a normal window that is
    as large as the screen counts as full screen.
    """

    def __init__(self, window: QWidget) -> None:
        super().__init__(window)
        self._window = window
        self._full = False  # NeuroWatch asked for full screen
        self._left = False  # and has just asked to leave it
        window.installEventFilter(self)

    def eventFilter(self, watched: QObject, event: QEvent) -> bool:  # noqa: N802
        # At exit Qt still delivers events while Python has already cleared
        # this object's attributes: ignore them, never raise.
        if watched is getattr(self, "_window", None):
            if isinstance(event, QWindowStateChangeEvent):
                self._state_changed(event)
            elif event.type() == QEvent.Type.Show:
                QTimer.singleShot(0, self, self._fit)
        return False

    def _state_changed(self, event: QWindowStateChangeEvent) -> None:
        window = self._window
        if window.isMinimized():
            return
        full = window.isFullScreen()
        shown_again = bool(event.oldState() & Qt.WindowState.WindowMinimized)
        if self._full and shown_again and not full and not window.isMaximized():
            QTimer.singleShot(0, self, self._full_again)
        elif not event.spontaneous():  # asked for by NeuroWatch
            self._left, self._full = self._full and not full, full
            QTimer.singleShot(0, self, self._fit)
        elif full and self._left:
            self._left = False
            QTimer.singleShot(0, self, window.showNormal)
        else:
            QTimer.singleShot(0, self, self._fit)

    def _full_again(self) -> None:
        window = getattr(self, "_window", None)
        if window is not None and self._full and not window.isFullScreen():
            window.showFullScreen()

    def _fit(self) -> None:
        window = getattr(self, "_window", None)
        if window is None or not self._full or not window.isVisible():
            return
        handle, screen = window.windowHandle(), screen_of(window)
        if handle is None or screen is None:
            return
        if window.isFullScreen() and not window.isMinimized():
            area = screen.geometry()
            others = [s.geometry() for s in QGuiApplication.screens() if s.geometry() != area]
            handle.setGeometry(taller_than(area, others))


def show_menus_over_full_screen(window: QWidget) -> None:
    """Call once for a window that can go full screen; does nothing but on Windows."""
    if sys.platform == "win32":
        _TallerFullScreen(window)
