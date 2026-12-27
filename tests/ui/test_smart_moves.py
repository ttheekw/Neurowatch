"""Tiles of a SMARTV opened large move smoothly: a tile's picture keeps one
buffer on the way (a new one for every step held the window up: 12 steps a
second with 36 cameras), and each has its own size again however a move ends."""

from __future__ import annotations

import math
from collections.abc import Callable

import pytest
from PySide6.QtCore import QRect, QSize
from PySide6.QtGui import QPaintEvent, QResizeEvent
from PySide6.QtOpenGLWidgets import QOpenGLWidget
from PySide6.QtWidgets import QWidget
from test_smart_wall import CAMS, _close, _open, _scene, _smart_wall, fake_readers  # noqa: F401

from neurowatch.widgets import video_wall as wall_module
from neurowatch.widgets.gpu_video_surface import GpuVideoSurface
from neurowatch.widgets.video_wall import VideoWallWidget


class Surface:
    """A tile's picture without a graphics card: which buffers it was given."""

    def __init__(self, cell: QWidget) -> None:
        self.cell, self.buffer, self.held = cell, cell.size(), False
        self.made: list[QSize] = []

    def hold(self, size: QSize | None = None) -> bool:
        self.held = True
        if size is not None and size != self.buffer:
            self._make(size)
        return True

    def settle(self) -> bool:
        self.held = False
        if self.buffer == self.cell.size():
            return False
        self._make(self.cell.size())
        return True

    def _make(self, size: QSize) -> None:
        self.buffer = QSize(size)
        self.made.append(self.buffer)

    def setGeometry(self, rect: QRect) -> None:  # noqa: N802
        if not self.held and rect.size() != self.buffer:
            self._make(rect.size())

    def isVisible(self) -> bool:  # noqa: N802
        return True

    def isHidden(self) -> bool:  # noqa: N802
        return False

    def __getattr__(self, _name: str) -> Callable[..., None]:
        return lambda *_args: None


@pytest.fixture
def wall(qtbot, monkeypatch) -> VideoWallWidget:
    wall = _smart_wall(qtbot)
    _open(wall)
    _scene(wall)
    wall._glide_timer.stop()
    for cell in wall._cells:
        cell._gpu_surface = Surface(cell)
    # Steps are taken by hand.
    monkeypatch.setattr(wall._glide_timer, "start", lambda: None)
    return wall


def _surfaces(wall: VideoWallWidget) -> list[Surface]:
    return [cell._gpu_surface for cell in wall._cells]


def _step(wall: VideoWallWidget, part: float) -> None:
    wall._glide_from = wall_module.time.monotonic() - part * wall_module._GLIDE_S
    wall._glide_on()


def _settle(wall: VideoWallWidget) -> int:
    """How many ticks until every tile has its own."""
    for tick in range(100):
        if not wall._held:
            return tick
        wall._glide_on()
    raise AssertionError("never settled")


def _right(wall: VideoWallWidget) -> bool:
    return all(s.buffer == s.cell.size() and not s.held for s in _surfaces(wall))


def test_a_move_makes_one_buffer_a_tile_however_many_steps(wall) -> None:
    _scene(wall, "cam-1")
    for step in range(1, 30):
        _step(wall, step / 30)
        assert wall._held and all(c._gpu_surface.held for c, *_ in wall._glide)
    large = next(c for c in wall._cells if c.tile_id == "cam-1")._gpu_surface
    end = next(end for cell, _, end in wall._glide if cell is large.cell)
    assert large.buffer == end.size(), "sharp before it arrives"
    _step(wall, 1.0)
    _settle(wall)
    assert _right(wall) and all(len(s.made) <= 1 for s in _surfaces(wall))


def _finished(wall: VideoWallWidget) -> None:
    _step(wall, 1.0)


def _turned_round(wall: VideoWallWidget) -> None:
    _scene(wall)
    _step(wall, 0.3)
    _scene(wall, "cam-2")
    _step(wall, 1.0)


def _window_resized(wall: VideoWallWidget) -> None:
    wall.resize(wall.width() - 160, wall.height() - 90)
    wall._arrange_scene(glide=False)


@pytest.mark.parametrize("end", [_finished, _turned_round, _window_resized, _close])
def test_however_a_move_ends_each_tile_gets_its_own_size(wall, end) -> None:
    _scene(wall, "cam-1")
    _step(wall, 0.1)
    _step(wall, 0.4)
    end(wall)
    wall._grid.activate()
    _settle(wall)
    assert not wall._glide and not wall._to_size
    assert all(c._gpu_surface.buffer == c.size() for c in wall._cells if c.isVisible())
    assert not any(s.held for s in _surfaces(wall))


def test_a_tile_that_goes_during_a_move_is_forgotten(wall) -> None:
    _scene(wall, "cam-1")
    _step(wall, 0.1)
    gone = wall._cells[-1]
    _scene(wall, "cam-1", cameras=CAMS[:-1])
    if gone not in wall._cells:
        assert gone not in wall._held and gone not in [move[0] for move in wall._glide]
    _finished(wall)
    _settle(wall)
    wall.set_grid(4, 4)
    assert not wall._held or all(cell in wall._cells for cell in wall._held)


def test_pictures_go_on_during_a_move_a_few_a_step_the_large_one_first(wall, monkeypatch) -> None:
    drawn: list[str] = []
    monkeypatch.setattr(wall, "_render_frame", lambda cam_id, *_: drawn.append(cam_id))
    monkeypatch.setattr(wall_module, "_DRAWN_A_STEP", 1)
    _scene(wall, "cam-2")
    _step(wall, 0.05)  # its larger buffer
    frame = (b"x", 1, 1, "nv12:1")
    wall._pending_frames.update(dict.fromkeys(CAMS, frame))
    wall._flush_pending_frames()
    assert drawn == [], "not all at once: that leaves no time to move"
    for step in range(len(CAMS) + len(wall._to_size)):
        _step(wall, 0.1 + step / 20)
    assert drawn[0] == "cam-2" and sorted(drawn) == sorted(CAMS)
    drawn.clear()
    wall._pending_frames["cam-1"] = frame
    _finished(wall)
    wall._flush_pending_frames()
    assert drawn == ["cam-1"], "as ever once they have arrived"


def test_without_a_graphics_card_nothing_waits(qtbot, monkeypatch) -> None:
    wall = _smart_wall(qtbot)
    _open(wall)
    _scene(wall)
    drawn: list[str] = []
    monkeypatch.setattr(wall, "_render_frame", lambda cam_id, *_: drawn.append(cam_id))
    _scene(wall, "cam-1")
    assert wall._glide and not wall._held
    wall._pending_frames.update(dict.fromkeys(CAMS, (b"x", 1, 1, "rgb")))
    wall._flush_pending_frames()
    assert sorted(drawn) == sorted(CAMS)
    wall._glide_from = -math.inf
    wall._glide_on()
    assert not wall._glide_timer.isActive()


def test_the_surface_makes_a_buffer_only_when_told(qtbot, monkeypatch) -> None:
    made: list[QSize] = []
    painted: list[bool] = []
    monkeypatch.setattr(QOpenGLWidget, "resizeEvent", lambda self, _event: made.append(self.size()))
    monkeypatch.setattr(QOpenGLWidget, "paintEvent", lambda _self, _event: painted.append(True))
    tile = QWidget()
    qtbot.addWidget(tile)
    tile.resize(100, 60)
    surface = GpuVideoSurface(tile, lambda w, h: QRect(0, 0, w, h), lambda _painter: None)
    assert not surface.hold(), "nothing shown yet"
    surface.show()
    surface.setGeometry(tile.rect())
    surface.resizeEvent(QResizeEvent(surface.size(), QSize()))
    made.clear()

    def move(width: int, height: int) -> None:
        tile.resize(width, height)
        surface.setGeometry(tile.rect())
        surface.resizeEvent(QResizeEvent(surface.size(), QSize()))
        surface.paintEvent(QPaintEvent(surface.rect()))

    assert surface.hold() and made == []
    surface.hold(QSize(400, 240))
    assert made == [QSize(400, 240)] and surface.size() == QSize(100, 60)
    painted.clear()
    move(200, 120)
    move(300, 180)
    assert len(made) == 1 and len(painted) == 1, "painted for the new buffer, then only scaled"
    surface._dirty = True
    move(350, 210)
    assert len(painted) == 2, "a new picture"
    surface._dirty = False
    move(400, 240)
    assert not surface.settle() and len(made) == 1
    surface.paintEvent(QPaintEvent(surface.rect()))
    assert len(painted) == 3, "its labels were drawn for a size on the way"
    surface.hold()
    move(100, 60)
    assert surface.settle() and made[-1] == QSize(100, 60)
