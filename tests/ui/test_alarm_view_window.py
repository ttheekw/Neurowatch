"""Bring alarms forward in the main window and the extra windows, fed real
event notice shapes, on a fake clock."""

from __future__ import annotations

from collections.abc import Callable, Iterator
from pathlib import Path
from typing import ClassVar

import pytest
from PySide6.QtCore import QEvent, QObject, Qt, Signal
from PySide6.QtWidgets import QApplication

from neurowatch.main import MainWindow
from neurowatch.models.alarm_view import HOLD_S
from neurowatch.models.camera import CameraConfig
from neurowatch.widgets import layouts_menu as layouts_menu_module

NOW_MS = 1_800_000_000_000


class _FakeReader(QObject):
    frame_ready = Signal(str, bytes, int, int, str)

    def __init__(self, cam_id: str, max_emit_fps: float | None = None, parent=None) -> None:
        super().__init__(parent)
        self.cam_id = cam_id

    def start(self) -> None:
        pass

    def stop(self) -> None:
        pass

    def set_max_emit_fps(self, max_emit_fps: float | None) -> None:
        pass


class _FakeClient:
    _endpoint = "unix:/nonexistent/test-alarm-view.sock"
    calls: ClassVar[list[tuple[str, object]]] = []

    def __init__(self, endpoint: str | None = None) -> None:
        pass

    def is_online(self) -> bool:
        return True

    def call(self, method, params=None):
        _FakeClient.calls.append((method, params))
        if method == "config.get":
            return {
                "version": 3,
                "site_name": "Test Site",
                "wall": {"rows": 3, "cols": 3, "auto_fit": True, "page_interval_sec": 0},
                "ui": {"theme": "dark", "fullscreen": False},
            }
        if method == "camera.list":
            return []
        if method == "camera.status_all":
            return {}
        return {"ok": True}


class _Clock:
    def __init__(self) -> None:
        self.now = 1000.0

    def __call__(self) -> float:
        return self.now


@pytest.fixture
def make_win(
    monkeypatch: pytest.MonkeyPatch, qtbot, tmp_path: Path
) -> Iterator[Callable[[], MainWindow]]:
    path = tmp_path / "wall-layouts.json"
    _FakeClient.calls = []
    monkeypatch.setattr("neurowatch.main.layouts_path", lambda: path)
    monkeypatch.setattr("neurowatch.main.SyncIpcClient", _FakeClient)
    monkeypatch.setattr("neurowatch.ipc.frame_reader.SHM_PREFIX", "/nonexistent/nw-test-")
    monkeypatch.setattr("neurowatch.widgets.video_wall.FrameReaderThread", _FakeReader)
    monkeypatch.setattr(layouts_menu_module, "show_message", lambda *a, **k: None)
    made: list[MainWindow] = []

    def make() -> MainWindow:
        window = MainWindow()
        qtbot.addWidget(window)
        made.append(window)
        return window

    yield make
    for window in made:
        window.close()
        window.deleteLater()
    QApplication.sendPostedEvents(None, QEvent.Type.DeferredDelete)


@pytest.fixture
def clock() -> _Clock:
    return _Clock()


@pytest.fixture
def win(make_win, clock) -> MainWindow:
    window = make_win()
    window._alarm_view._clock = clock
    window._alarm_view._wall_ms = lambda: NOW_MS
    return window


def _load(win: MainWindow, count: int) -> None:
    win._cameras = [
        CameraConfig(id=f"cam-{i}", name=f"Cam {i}", url="rtsp://x") for i in range(count)
    ]
    win._refresh_all()


def _switch_on(win: MainWindow) -> None:
    win._layouts_menu.rebuild()
    win._layouts_menu.alarm_action.trigger()
    assert win._alarm_view.state.settings.enabled
    win._on_events_started_over([])


def _event(event_id: int, camera: str, kind: str = "intrusion", start_ms: int = NOW_MS) -> dict:
    return {
        "id": event_id,
        "kind": kind,
        "camera_id": camera,
        "start_ms": start_ms,
        "end_ms": None,
    }


def _start(win: MainWindow, event_id: int, camera: str, **kwargs) -> None:
    win._on_event_notices([{"phase": "start", "event": _event(event_id, camera, **kwargs)}])


def _end(win: MainWindow, event_id: int, camera: str) -> None:
    event = dict(_event(event_id, camera), end_ms=NOW_MS + 1000)
    win._on_event_notices([{"phase": "end", "event": event}])


def test_off_by_default_nothing_changes(win) -> None:
    _load(win, 12)
    win._on_events_started_over([])
    assert not win._alarm_view.state.settings.enabled
    win._layouts_menu.rebuild()
    assert not win._layouts_menu.alarm_action.isChecked()
    _start(win, 1, "cam-10")
    assert win._wall.solo_camera_id is None
    assert win._pre_solo_grid is None
    assert not win._alarm_view.filtering


def test_main_wall_shows_the_camera_alone_and_gives_the_view_back(win, clock, qtbot) -> None:
    _load(win, 12)
    win.show()
    qtbot.waitExposed(win)
    _switch_on(win)
    assert "cam-10" not in win._view_lease.cameras  # on page 2, not shown

    _start(win, 1, "cam-10")
    assert win._wall.solo_camera_id == "cam-10"
    assert win._pre_solo_grid == (3, 3, 0)
    assert not win.isFullScreen()
    assert win._alarm_view.filtering
    assert "cam-10" in win._view_lease.cameras

    _end(win, 1, "cam-10")
    clock.now += HOLD_S - 1
    win._alarm_view._on_timer()
    assert win._wall.solo_camera_id == "cam-10"  # still holding

    clock.now += 1
    win._alarm_view._on_timer()
    assert win._wall.solo_camera_id is None
    assert win._pre_solo_grid is None
    assert (win._wall._rows, win._wall._cols, win._wall.page) == (3, 3, 0)
    assert not win._alarm_view.filtering
    assert "cam-10" not in win._view_lease.cameras


def test_only_the_window_showing_the_camera_changes(win, clock) -> None:
    _load(win, 20)
    window = win._open_detached_window(1)
    assert window is not None
    assert window.show_single("cam-10")  # the user's own single view there
    _switch_on(win)

    _start(win, 1, "cam-12")
    assert window.single_camera == "cam-12"
    assert win._wall.solo_camera_id is None
    assert win._pre_solo_grid is None

    _end(win, 1, "cam-12")
    clock.now += HOLD_S
    win._alarm_view._on_timer()
    assert window.single_camera == "cam-10"  # the user's view is back


def test_input_in_that_window_keeps_the_users_view(win, clock, qtbot) -> None:
    _load(win, 20)
    window = win._open_detached_window(1)
    assert window is not None
    win.show()
    qtbot.waitExposed(win)
    qtbot.waitExposed(window)
    _switch_on(win)

    _start(win, 1, "cam-3")
    assert win._wall.solo_camera_id == "cam-3"
    # The filter sits on the alarmed window's handle, not on the application.
    assert win._alarm_view._handle is win.windowHandle()
    # Input in another window changes nothing. Input is sent the way the
    # system sends it, to the window, which hands it to its widgets.
    qtbot.keyClick(window.windowHandle(), Qt.Key.Key_Shift)
    assert win._alarm_view.state.showing == ("main", "cam-3")

    _end(win, 1, "cam-3")
    qtbot.keyClick(win.windowHandle(), Qt.Key.Key_Shift)  # the user takes over
    assert win._alarm_view.state.showing is None
    assert not win._alarm_view.filtering
    clock.now += HOLD_S
    win._alarm_view._on_timer()
    assert win._wall.solo_camera_id == "cam-3"  # what the user sees stays

    # A click in an extra window showing an alarm ends it too.
    win._exit_solo()
    _start(win, 2, "cam-12")
    assert window.single_camera == "cam-12"
    assert win._alarm_view._handle is window.windowHandle()
    qtbot.mouseClick(window.windowHandle(), Qt.MouseButton.LeftButton)
    assert win._alarm_view.state.showing is None
    assert not win._alarm_view.filtering


def test_old_unchosen_and_stale_events_never_trigger(win) -> None:
    _load(win, 12)
    _switch_on(win)
    win._on_events_started_over([_event(7, "cam-1")])  # going on at connect

    _start(win, 7, "cam-1")
    _start(win, 8, "cam-2", kind="motion")  # not chosen by default
    _start(win, 9, "cam-3", start_ms=NOW_MS - 60_000)  # not news
    detection = dict(_event(10, "cam-4"), detection=True)
    win._on_event_notices([{"phase": "start", "event": detection}])
    win._on_event_notices([{"phase": "update", "event": _event(11, "cam-5")}])
    assert win._wall.solo_camera_id is None
    assert win._alarm_view.state.showing is None

    _start(win, 12, "cam-6")
    assert win._wall.solo_camera_id == "cam-6"


def test_not_while_another_tab_shows(win) -> None:
    _load(win, 12)
    _switch_on(win)
    win._on_tab_changed("playback")
    _start(win, 1, "cam-4")
    assert win._wall.solo_camera_id is None
    assert win._content_stack.currentIndex() == 1  # no tab change for an alarm


def test_instant_event_holds_then_restores(win, clock) -> None:
    _load(win, 12)
    _switch_on(win)
    event = _event(1, "cam-2")
    ended = dict(event, end_ms=NOW_MS)
    win._on_event_notices([{"phase": "start", "event": event}, {"phase": "end", "event": ended}])
    assert win._wall.solo_camera_id == "cam-2"
    assert win._alarm_view.state.phase == "holding"
    clock.now += HOLD_S
    win._alarm_view._on_timer()
    assert win._wall.solo_camera_id is None


def test_a_removed_camera_gives_the_view_back(win) -> None:
    _load(win, 12)
    _switch_on(win)
    _start(win, 1, "cam-10")
    win._cameras = [c for c in win._cameras if c.id != "cam-10"]
    win._refresh_all()
    assert win._alarm_view.state.showing is None
    assert win._pre_solo_grid is None
    assert (win._wall._rows, win._wall._cols) == (3, 3)


def test_settings_are_kept_after_a_restart(win, make_win) -> None:
    _load(win, 4)
    _switch_on(win)
    win._layouts_menu.kind_actions["motion"].trigger()
    assert "motion" in win._alarm_view.state.settings.kinds

    again = make_win()
    settings = again._alarm_view.state.settings
    assert settings.enabled
    assert "motion" in settings.kinds
    again._layouts_menu.rebuild()
    assert again._layouts_menu.alarm_action.isChecked()
    assert again._layouts_menu.kind_actions["motion"].isChecked()


def test_shutdown_removes_the_input_filter(win, qtbot) -> None:
    _load(win, 12)
    win.show()
    qtbot.waitExposed(win)
    _switch_on(win)
    _start(win, 1, "cam-1")
    assert win._alarm_view.filtering
    win._alarm_view.shutdown()
    assert not win._alarm_view.filtering
    assert win._alarm_view.state.showing is None
