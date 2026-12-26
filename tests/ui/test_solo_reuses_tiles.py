"""One camera alone uses the wall's own tiles: rebuilding 64 of them stopped the window for half a second."""

from __future__ import annotations

from collections.abc import Callable, Iterator

import pytest
from PySide6.QtCore import QEvent, Qt
from PySide6.QtGui import QKeyEvent
from PySide6.QtWidgets import QApplication

from neurowatch.main import MainWindow
from neurowatch.models.camera import CameraConfig
from neurowatch.widgets.video_wall import VideoWallWidget


class _Client:
    endpoint = _endpoint = "unix:/nonexistent/test-solo.sock"

    def __init__(self, *_args: object, **_kwargs: object) -> None: ...

    def is_online(self) -> bool:
        return True

    def call(self, method: str, _params: object = None) -> object:
        if method == "config.get":
            return {
                "version": 3,
                "site_name": "Test Site",
                "wall": {"rows": 3, "cols": 3, "auto_fit": True, "page_interval_sec": 0},
                "ui": {"theme": "dark", "fullscreen": False},
            }
        return [] if method == "camera.list" else {}


@pytest.fixture
def win(monkeypatch, qtbot) -> Iterator[MainWindow]:
    monkeypatch.setattr("neurowatch.main.SyncIpcClient", _Client)
    monkeypatch.setattr("neurowatch.ipc.frame_reader.SHM_PREFIX", "/nonexistent/nw-test-")
    window = MainWindow()
    qtbot.addWidget(window)
    window._cameras = [
        CameraConfig(id=f"cam-{i}", name=f"Cam {i}", url="rtsp://x", sub_url="rtsp://x/s")
        for i in range(18)
    ]
    window._refresh_all()
    yield window
    window.close()
    window.deleteLater()
    QApplication.sendPostedEvents(None, QEvent.Type.DeferredDelete)


def _escape(window) -> None:
    key = QKeyEvent(QEvent.Type.KeyPress, Qt.Key.Key_Escape, Qt.KeyboardModifier.NoModifier)
    QApplication.sendEvent(window, key)


def _check_alone_and_back(
    wall: VideoWallWidget, cam_id: str, page: int, enter: Callable, leave: Callable
) -> None:
    tiles, shown = list(wall._cells), wall.desktop_demand()
    requests: list[tuple[str, str]] = []
    wall.camera_quality_requested.connect(lambda cam, stream: requests.append((cam, stream)))

    enter()
    assert wall.solo_camera_id == cam_id
    assert wall._cells == tiles, "the same tiles, none rebuilt"
    assert wall.desktop_demand() == [cam_id], "the other cameras are not decoded"
    assert [c._camera.id for c in wall._cells if c._camera is not None] == [cam_id]
    assert [c for c in wall._cells if not c.isHidden()] == [wall._cells[0]]
    assert requests == [(cam_id, "main")]

    leave()
    assert wall.solo_camera_id is None and wall.page == page
    assert wall._cells == tiles
    assert wall.desktop_demand() == shown
    assert not any(c.isHidden() for c in wall._cells)
    assert [r for r in requests if r[0] == cam_id] == [(cam_id, "main"), (cam_id, "sub")]
    # (Unanswered requests are asked again: no backend runs here.)
    assert all(stream == "sub" for cam, stream in requests if cam != cam_id)


def test_the_main_wall_shows_one_camera_on_its_own_tiles(win) -> None:
    win._wall.set_page(1)
    _check_alone_and_back(
        win._wall,
        "cam-12",
        1,
        lambda: win._on_expand_cell("cam-12"),
        lambda: win._on_expand_cell("cam-12"),
    )


def test_the_alarm_view_shows_one_camera_on_the_walls_tiles(win) -> None:
    _check_alone_and_back(
        win._wall, "cam-3", 0, lambda: win.alarm_show("main", "cam-3"), win._exit_solo
    )


@pytest.mark.parametrize("how", ["click", "alarm"])
def test_an_extra_window_shows_one_camera_on_its_own_tiles(win, how) -> None:
    window = win._open_detached_window(1)
    enter = {
        "click": lambda: window.wall.cell_expand_requested.emit("cam-12"),
        "alarm": lambda: window.show_single("cam-12"),
    }[how]
    _check_alone_and_back(window.wall, "cam-12", 0, enter, lambda: _escape(window))


def test_removing_the_camera_shown_alone_brings_the_wall_back(win) -> None:
    win._wall.set_page(1)
    win._on_expand_cell("cam-2")
    win._cameras = [c for c in win._cameras if c.id != "cam-2"]
    win._refresh_all()
    assert win._wall.solo_camera_id is None and win._pre_solo_grid is None
    assert win._wall.page == 1
    assert (win._wall._rows, win._wall._cols) == (3, 3) and len(win._wall._cells) == 9
    assert not any(c.isHidden() for c in win._wall._cells)


def test_a_new_grid_while_one_camera_is_alone(win) -> None:
    win._on_expand_cell("cam-2")
    win._exit_solo()
    win._wall.set_grid(4, 4)
    assert len(win._wall._cells) == 16 and win._wall.capacity == 16
