"""A tile is part of its wall, never a window of its own, whatever is done to
the wall and in whatever order (2026-12-27: a grid picked while SMARTV was open
large put every camera on the desktop as a window)."""

from __future__ import annotations

import random

import pytest
from test_smart_wall import SHOP, TILE, _show
from test_wall_layout_edit import _cams, fake_readers  # noqa: F401
from test_wall_layouts_window import (  # noqa: F401
    layouts_file,
    make_win,
    messages,
    win,
)

from neurowatch.main import MainWindow
from neurowatch.models.smart_tile import SmartScene
from neurowatch.widgets.video_wall import VideoWallWidget


def _start(win: MainWindow, cameras: int) -> None:  # noqa: F811
    win._cameras = _cams(cameras)
    for camera in win._cameras:
        camera.sub_url = f"rtsp://10.0.0.1/{camera.id}/sub"
    win._refresh_walls(page=0)
    _show(win)
    win.show()


def _open_smart(win: MainWindow) -> None:  # noqa: F811
    win._on_expand_smart(TILE)
    win._on_smart_scene(SmartScene("s1", tuple(c.id for c in win._cameras), (), True))


def _check(wall: VideoWallWidget, after: object) -> None:
    for cell in wall._cells:
        assert cell.parentWidget() is wall and not cell.isWindow(), f"a loose tile after {after}"


@pytest.mark.parametrize("large", ["smart", "camera", None])
def test_a_grid_picked_with_a_tile_large_is_the_grid_shown(win, large) -> None:  # noqa: F811
    _start(win, 3)
    win._on_grid_changed(3, 3)
    if large == "smart":
        _open_smart(win)
        assert len([c for c in win._wall._cells if c.isVisible()]) == 3
    elif large == "camera":
        win._on_expand_cell(win._cameras[0].id)
    win._on_grid_changed(2, 2)
    _check(win._wall, f"a grid picked with {large} large")
    assert not win._wall.solo and win._pre_solo_grid is None
    assert (win._wall._rows, win._wall._cols) == (2, 2)
    assert len([c for c in win._wall._cells if c.isVisible()]) == 4
    win._exit_solo()  # nothing left to leave: the pick stays
    assert (win._wall._rows, win._wall._cols) == (2, 2)


def test_the_wall_alone_keeps_its_tiles_with_smart_large(win) -> None:  # noqa: F811
    """The wall itself, whoever sets its grid."""
    _start(win, 3)
    _open_smart(win)
    win._wall.set_grid(2, 2)
    _check(win._wall, "set_grid with SMARTV large")


@pytest.mark.parametrize("seed", range(6))
def test_no_order_of_actions_lets_a_tile_out(win, seed) -> None:  # noqa: F811
    _start(win, 7)
    rng = random.Random(seed)

    def grid() -> None:
        win._on_grid_changed(*rng.choice([(1, 1), (2, 2), (3, 3), (4, 4)]))

    def wall_grid() -> None:
        win._wall.set_grid(*rng.choice([(1, 1), (2, 2), (3, 3)]))

    def page() -> None:
        if not win._wall.solo:
            win._wall.set_page(rng.randrange(win._wall.page_count))

    def camera_large() -> None:
        win._on_expand_cell(rng.choice(win._cameras).id)

    def smart_large() -> None:
        if TILE in [t.tile_id for t in win._wall.smart_tiles]:
            _open_smart(win)

    def smart_on_or_off() -> None:
        on = rng.random() < 0.7
        win._on_smart_tiles([SHOP] if on else [], win._smart_watch.generation)

    def out() -> None:
        if len(win._detached) < 2:
            win._open_detached_window(0, grid=rng.choice([None, (1, 1), (2, 2)]))

    def back() -> None:
        if win._detached:
            rng.choice(win._detached).close()

    def smart_moves() -> None:
        holder = rng.choice([None, *win._detached])
        if TILE in win._smart_tiles and win._holder_of(TILE) is not holder:
            win._move_camera(TILE, holder)

    def fit() -> None:
        win._on_auto_fit_toggled(rng.random() < 0.5)

    actions = [
        grid, wall_grid, page, camera_large, smart_large, smart_on_or_off, out, back, fit,
        smart_moves,
        win._exit_solo,
    ]  # fmt: skip
    done: list[str] = []
    for _ in range(60):
        action = rng.choice(actions)
        done.append(action.__name__)
        action()
        for wall in win._walls():
            _check(wall, done[-6:])
