"""Windows: a full screen window is a row taller than its screen, so menus
opened over it are composed with it (remote control shows them)."""

from __future__ import annotations

from types import SimpleNamespace

import pytest
from PySide6.QtCore import QRect, Qt
from PySide6.QtGui import QGuiApplication
from PySide6.QtWidgets import QApplication, QWidget

from neurowatch.main import MainWindow
from neurowatch.utils import fullscreen
from neurowatch.utils.fullscreen import show_menus_over_full_screen, taller_than
from neurowatch.widgets.detached_wall import DetachedWallWindow

SCREEN = QRect(0, 0, 1920, 1080)
FULL = Qt.WindowState.WindowFullScreen
MINIMIZED = Qt.WindowState.WindowMinimized


@pytest.fixture
def windows(monkeypatch: pytest.MonkeyPatch) -> None:
    monkeypatch.setattr(fullscreen, "sys", SimpleNamespace(platform="win32"))


@pytest.fixture
def sizes(monkeypatch: pytest.MonkeyPatch) -> list[QRect]:
    """What full screen windows are asked to be: the offscreen platform gives
    a full screen window its screen's size whatever it is asked."""
    asked: list[QRect] = []

    def record(screen: QRect, others: list[QRect]) -> QRect:
        asked.append(taller_than(screen, others))
        return asked[-1]

    monkeypatch.setattr(fullscreen, "taller_than", record)
    return asked


def settle() -> None:
    for _ in range(3):
        QApplication.processEvents()


def test_the_extra_row_is_where_no_other_screen_is() -> None:
    beside, below = QRect(1920, 0, 1920, 1080), QRect(0, 1080, 1920, 1080)
    above = QRect(0, -1080, 1920, 1080)
    assert taller_than(SCREEN, []) == QRect(0, 0, 1920, 1081)
    assert taller_than(SCREEN, [beside]) == QRect(0, 0, 1920, 1081)
    assert taller_than(SCREEN, [below]) == QRect(0, -1, 1920, 1081)
    assert taller_than(SCREEN, [above, below]) == QRect(0, 0, 1920, 1081)


def test_full_screen_is_a_row_taller_and_normal_is_as_before(app, windows, sizes) -> None:
    window = QWidget()
    show_menus_over_full_screen(window)
    window.setGeometry(40, 50, 400, 300)
    window.show()
    screen = QGuiApplication.primaryScreen().geometry()
    for _ in range(2):
        window.showFullScreen()
        settle()
        assert window.isFullScreen()
        assert sizes and sizes.pop() == screen.adjusted(0, 0, 0, 1)
        window.showNormal()
        settle()
        sizes.clear()
        settle()
        assert not sizes, "a normal window is left alone"
        assert window.geometry() == QRect(40, 50, 400, 300)
    window.close()


def test_a_window_opened_in_full_screen_is_taller_too(app, windows, sizes) -> None:
    window = QWidget()
    show_menus_over_full_screen(window)
    window.showFullScreen()
    settle()
    assert sizes[-1].height() == QGuiApplication.primaryScreen().geometry().height() + 1
    window.close()


def report(window: QWidget, before: Qt.WindowState, *, by_windows: bool = True) -> None:
    """What Qt tells the window after Windows, or NeuroWatch, changed it."""
    keeper = window.findChild(fullscreen._TallerFullScreen)
    keeper._state_changed(SimpleNamespace(oldState=lambda: before, spontaneous=lambda: by_windows))


@pytest.mark.parametrize("by_windows", [True, False], ids=["taskbar", "tray"])
def test_shown_again_after_minimizing_it_is_full_screen_again(app, windows, by_windows) -> None:
    """Qt calls a window larger than its screen a normal one then."""
    window = QWidget()
    show_menus_over_full_screen(window)
    window.show()
    report(window, MINIMIZED, by_windows=by_windows)
    settle()
    assert not window.isFullScreen(), "it was not full screen before"
    window.showFullScreen()
    settle()
    window.removeEventFilter(window.findChild(fullscreen._TallerFullScreen))
    window.showNormal()  # what Qt makes of it
    report(window, FULL | MINIMIZED, by_windows=by_windows)
    settle()
    assert window.isFullScreen()
    window.close()


def test_a_normal_window_as_large_as_the_screen_leaves_full_screen(app, windows) -> None:
    """On a small or scaled screen the normal size can be the screen's. Qt
    calls that full screen again, and F11 would never leave it."""
    window = QWidget()
    show_menus_over_full_screen(window)
    window.showFullScreen()
    settle()
    window.showNormal()
    settle()
    window.removeEventFilter(window.findChild(fullscreen._TallerFullScreen))
    window.showFullScreen()  # what Qt makes of it
    report(window, FULL)
    settle()
    assert not window.isFullScreen()
    window.close()


def test_other_systems_keep_the_screen_s_size(app, monkeypatch) -> None:
    monkeypatch.setattr(fullscreen, "sys", SimpleNamespace(platform="linux"))
    window = QWidget()
    show_menus_over_full_screen(window)
    assert window.findChild(fullscreen._TallerFullScreen) is None


def test_both_kinds_of_window_with_a_wall_have_it(app, monkeypatch) -> None:
    asked: list[type] = []

    class AskedError(Exception):
        pass

    def note(window: QWidget) -> None:
        asked.append(type(window))
        raise AskedError  # nothing more of the window is built, nothing started

    monkeypatch.setattr("neurowatch.main.show_menus_over_full_screen", note)
    monkeypatch.setattr("neurowatch.widgets.detached_wall.show_menus_over_full_screen", note)
    with pytest.raises(AskedError):
        MainWindow()
    with pytest.raises(AskedError):
        DetachedWallWindow(2, [], [], 2, 2)
    assert asked == [MainWindow, DetachedWallWindow]
