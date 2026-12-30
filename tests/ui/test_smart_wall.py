"""Smart streams on the video wall are tiles of their own kind, never cameras:
laid out with the cameras, and out of everything that is meant for one."""

from __future__ import annotations

import json
import math
import time
from collections.abc import Callable
from dataclasses import replace
from pathlib import Path
from typing import Any

import pytest
from PySide6.QtCore import QPoint
from test_wall_layout_edit import (  # noqa: F401
    _cams,
    _FakeFrameReaderThread,
    _wall,
    fake_readers,
)
from test_wall_layouts_window import (  # noqa: F401
    _FakeClient,
    _load,
    _press,
    layouts_file,
    make_win,
    messages,
    win,
)

from neurowatch.ipc.smart_watch import SmartWatchWorker
from neurowatch.models import smart_layout
from neurowatch.models.camera import WallPosition
from neurowatch.models.restream import CombinedStream
from neurowatch.models.smart_tile import (
    SMART_PREFIX,
    SmartScene,
    SmartTile,
    is_smart,
    smart_scene,
    smart_tiles,
)
from neurowatch.widgets.cell_widget import CellStatus
from neurowatch.widgets.video_wall import VideoWallWidget

SHOP = SmartTile("s1", "Shop", "smart_s1", (0, 0, 1, 1, 1))
TILE = SHOP.tile_id
#: The same while somebody plays it over restreaming.
PLAYED = replace(SHOP, playing=True)


def _smart_wall(qtbot, cameras: int = 3, tile: SmartTile = SHOP, **grid: int) -> VideoWallWidget:
    """The cameras have places saved, around the tile's."""
    cams = _cams(cameras)
    cols = grid.get("cols", 3)
    taken = tile.position[:3] if tile.position else None
    cells = ((n // (grid.get("rows", 3) * cols), n // cols % 3, n % cols) for n in range(99))
    for cam, (page, row, col) in zip(cams, (c for c in cells if c != taken), strict=False):
        cam.wall_position = WallPosition(page, row, col)
        cam.sub_url = f"rtsp://10.0.0.1/{cam.id}/sub"
    wall = _wall(qtbot, cams, **grid)
    assert wall.set_smart_tiles([tile])
    return wall


def _cell(wall: VideoWallWidget, tile_id: str = TILE):
    return next(cell for cell in wall._cells if cell.tile_id == tile_id)


def _picture(wall: VideoWallWidget, key: str = SHOP.key) -> None:
    wall._on_smart_frame(key, bytes(16 * 8 * 3), 16, 8, "rgb")


def test_the_answer_of_the_recorder_is_read_and_junk_left_out() -> None:
    position = {"page": 1, "row": 0, "col": 2, "row_span": 2, "col_span": 3}
    good = {"id": "a", "name": "Shop", "key": "smart_a", "position": position}
    raw = [
        good,
        {"id": "b"},
        7,
        {"id": "c", "name": "", "key": "smart_c", "position": {"page": -1}},
    ]
    tiles = smart_tiles({"tiles": raw})
    assert tiles == [
        SmartTile("a", "Shop", "smart_a", (1, 0, 2, 2, 3)),
        SmartTile("c", "SMARTV", "smart_c", None),
    ]
    assert tiles[0].tile_id == SMART_PREFIX + "a" and tiles[0].tile_span == (2, 3)
    assert smart_tiles(None) == [] and smart_tiles({"ok": True}) == []


def test_a_smart_tile_is_in_the_layout_and_in_nothing_made_for_cameras(qtbot) -> None:
    wall = _smart_wall(qtbot)
    assert [cell.tile_id for cell in wall._cells[:4]] == ["cam-0", TILE, "cam-1", "cam-2"]
    cell = _cell(wall)
    assert cell.camera is None and cell.smart == SHOP
    cameras = {"cam-0", "cam-1", "cam-2"}
    assert {c.id for c in wall._cameras} == cameras
    assert set(wall.desktop_demand()) == cameras and set(wall.page_demand(0)) == cameras
    assert {p.cam_id for p in wall.placements()} == cameras
    assert {p.cam_id for p in wall.placements_for_grid(2, 2)} == cameras
    assert set(wall._cell_by_cam_id) == cameras and TILE not in wall._readers
    assert wall.smart_demand() == ["s1"]
    assert wall.smart_places() == {"s1": (0, 0, 1, 1, 1)}


def test_a_smart_tile_says_what_it_is(qtbot) -> None:
    wall = _smart_wall(qtbot, tile=PLAYED)
    cell = _cell(wall)
    assert cell._badge()[0] != "LIVE"
    _picture(wall)
    assert cell._status == CellStatus.STREAMING
    assert cell._badge()[0] == "SMARTV"
    assert "SMARTV" in cell.toolTip()
    menu = cell._build_smart_menu(TILE)
    texts = [action.text() for action in menu.actions() if not action.isSeparator()]
    assert texts[:2] == ["Play", "SMARTV…"]
    for camera_only in ("Edit", "Remove", "PTZ", "Stream", "Bookmark", "Snapshot", "Record"):
        assert not any(text.startswith(camera_only) for text in texts), texts
    menu.deleteLater()


def test_nothing_done_to_a_smart_tile_is_signalled_as_a_camera(qtbot) -> None:
    wall = _smart_wall(qtbot)
    sent: list[tuple[str, tuple[Any, ...]]] = []
    ours = {"smart_clicked", "smart_expand_requested", "smart_open_requested"}
    for name in dir(type(wall)):
        if (name.startswith(("cell_", "camera_")) and name.endswith(("_requested", "_click"))) or (
            name in ours
        ):
            getattr(wall, name).connect(lambda *args, n=name: sent.append((n, args)))
    cell = _cell(wall)
    centre = cell.rect().center()
    from PySide6.QtCore import Qt

    qtbot.mouseClick(cell, Qt.MouseButton.LeftButton, pos=centre)
    qtbot.mouseDClick(cell, Qt.MouseButton.LeftButton, pos=centre)
    names = {name for name, _ in sent}
    assert names <= ours and "smart_expand_requested" in names, sent


def test_a_smart_tile_moves_and_a_camera_can_swap_with_it(qtbot) -> None:
    wall = _smart_wall(qtbot)
    moved = wall._move_result(TILE, 0)
    assert moved is not None
    assert wall.smart_places(moved.placements)["s1"][:3] == (0, 0, 0)
    back = wall._move_result("cam-0", 1)
    assert back is not None
    at = {p.cam_id: (p.row, p.col) for p in back.placements}
    assert at["cam-0"] == (0, 1) and at[TILE] == (0, 0)


def test_a_smart_tile_leaves_only_when_there_is_another_window(qtbot) -> None:
    wall = _smart_wall(qtbot)
    outside = wall.mapToGlobal(QPoint(-500, -500))
    wall._begin_layout_drag("move", TILE, _cell(wall), wall.mapToGlobal(QPoint(5, 5)))
    assert not wall._drag_leaves_window(outside)
    wall.set_move_targets([("w2", "Window 2")])
    assert wall._drag_leaves_window(outside)
    wall._end_layout_drag()


def test_only_a_page_that_is_shown_is_drawn(qtbot) -> None:
    tile = SmartTile("s1", "Shop", "smart_s1", (1, 0, 0, 1, 1))
    wall = _smart_wall(qtbot, 4, tile, rows=2, cols=2)
    assert wall.page_count == 2 and wall.smart_demand() == []
    wall.set_page(1)
    assert wall.smart_demand() == ["s1"] and wall.desktop_demand() == []
    assert wall._cells[0].tile_id == TILE


def _rates(monkeypatch) -> dict[str, float]:
    """Ring -> the pictures a second its newest reader is asked for."""
    rates: dict[str, float] = {}

    class Reader(_FakeFrameReaderThread):
        def __init__(self, key: str, max_emit_fps: float, parent=None) -> None:
            super().__init__(key, max_emit_fps, parent)
            self.key = key
            rates[key] = max_emit_fps

        def set_max_emit_fps(self, value: float) -> None:
            rates[self.key] = value

        def stop(self) -> None:
            rates.pop(self.key, None)

    monkeypatch.setattr("neurowatch.widgets.video_wall.FrameReaderThread", Reader)
    return rates


def test_a_played_tile_goes_on_while_its_page_is_hidden(qtbot, monkeypatch) -> None:
    """2026-12-30: with its page it stopped, and its cameras came back one by one."""
    rates = _rates(monkeypatch)
    tile = SmartTile("s1", "Shop", "smart_s1", (1, 0, 0, 1, 1), playing=True, play=True)
    wall = _smart_wall(qtbot, 4, tile, rows=2, cols=2)
    asked: list[object] = []
    wall.view_demand_changed.connect(asked.append)
    hidden = float(wall._preview_fps.hidden)
    assert wall.smart_demand() == [] and wall.smart_kept() == ["s1"]
    assert rates[tile.key] == hidden, "kept warm as a hidden page's cameras are"
    _picture(wall)
    wall.set_page(1)
    assert not _cell(wall).shows_card and rates[tile.key] > hidden, "whole at once"
    reader = wall._smart_readers[TILE]
    wall.set_page(0)
    assert wall._smart_readers == {TILE: reader} and rates[tile.key] == hidden
    # Behind a camera shown alone, and behind another tab.
    wall.set_solo_camera("cam-0")
    assert wall.smart_kept() == ["s1"] and wall._smart_readers == {TILE: reader}
    wall.set_solo_camera(None)
    wall.set_page(1)
    assert rates[tile.key] > hidden
    wall.hide()
    assert rates[tile.key] == hidden and wall._smart_readers == {TILE: reader}
    wall.show()
    assert rates[tile.key] > hidden
    # Stop, on a page nobody sees: nothing is asked for any more, and that is said.
    wall.set_page(0)
    asked.clear()
    wall.set_smart_tiles([replace(tile, play=False)])
    assert wall.smart_kept() == [] and asked and not wall._smart_readers
    # Played again, then taken off the wall.
    wall.set_smart_tiles([tile])
    asked.clear()
    wall.set_smart_tiles([])
    assert wall.smart_kept() == [] and asked and not wall._smart_readers


def test_one_nobody_plays_here_does_not_go_on(qtbot, monkeypatch) -> None:
    rates = _rates(monkeypatch)
    tile = SmartTile("s1", "Shop", "smart_s1", (1, 0, 0, 1, 1), playing=True)
    wall = _smart_wall(qtbot, 4, tile, rows=2, cols=2)
    wall.set_page(1)
    assert tile.key in rates, "a player has it made: it is shown"
    wall.set_page(0)
    assert wall.smart_kept() == [] and tile.key not in rates


# -- one opened large --------------------------------------------------------


CAMS = ("cam-0", "cam-1", "cam-2")


def _open(wall: VideoWallWidget) -> None:
    """As the window does it."""
    wall.set_solo_smart(TILE)


def _close(wall: VideoWallWidget) -> None:
    wall.set_grid(3, 3)
    wall.set_solo_camera(None)


def _shown(wall: VideoWallWidget) -> list[str | None]:
    return [cell.tile_id for cell in wall._cells if not cell.isHidden()]


def _scene(wall: VideoWallWidget, *forward: str, main: bool = True, cameras=CAMS) -> None:
    wall.set_smart_scene(SmartScene("s1", tuple(cameras), forward, main), wall._cameras)


def test_the_app_and_the_recorder_lay_out_alike() -> None:
    root = Path(__file__).parents[2] / "crates/nw-backend/src/restream/fixtures"
    for case in json.loads((root / "smart_layout.json").read_text()):
        size = case["width"], case["height"]
        if case["big"] == 0:
            large, around = [], smart_layout.grid(case["small"], *size)
        else:
            large, around = smart_layout.focus(case["big"], case["small"], *size)
        assert [list(r) for r in large] == case["large"], case
        assert [list(r) for r in around] == case["around"], case


def test_a_stream_nobody_plays_shows_its_card_and_reads_no_picture(qtbot) -> None:
    wall = _smart_wall(qtbot)
    cell = _cell(wall)
    assert cell.shows_card and not wall._smart_readers
    _picture(wall)
    assert cell.shows_card, "a late picture is not shown"
    wall.set_smart_tiles([PLAYED])
    assert set(wall._smart_readers) == {TILE}
    _picture(wall)
    assert not cell.shows_card and _cell(wall) is cell
    wall.set_smart_tiles([SHOP])
    assert cell.shows_card and not wall._smart_readers and not wall._smart_frames


def _menu(cell) -> dict[str, Any]:
    menu = cell._build_smart_menu(TILE)
    return {action.text(): action for action in menu.actions() if action.text()}


def test_play_and_stop_are_in_the_tiles_menu(qtbot, monkeypatch) -> None:
    wall = _smart_wall(qtbot)
    asked: list[tuple[str, bool]] = []
    wall.smart_play_requested.connect(lambda *what: asked.append(what))
    cell = _cell(wall)
    assert "Play" in cell.toolTip()
    _menu(cell)["Play"].trigger()
    wall.set_smart_tiles([replace(SHOP, play=True, playing=True)])
    assert "Play" not in _menu(cell) and _cell(wall) is cell, "the wall is not built again"
    _menu(cell)["Stop"].trigger()
    assert asked == [(TILE, True), (TILE, False)]
    wall.set_smart_tiles([replace(SHOP, cameras=36)])
    assert any("36 cameras" in text and "CPU" in text for text in _menu(cell))
    monkeypatch.setattr("neurowatch.ipc.auth.may", lambda role: role == "viewer")
    assert not any(text.startswith(("Play", "Stop")) for text in _menu(cell))
    assert "choose Play" not in _refreshed(cell)


def _refreshed(cell) -> str:
    cell._refresh_tooltip()
    return cell.toolTip()


def test_a_played_tile_comes_back_with_its_page_on_its_last_picture(qtbot) -> None:
    tile = SmartTile("s1", "Shop", "smart_s1", (1, 0, 0, 1, 1), playing=True, play=True)
    wall = _smart_wall(qtbot, 4, tile, rows=2, cols=2)
    wall.set_page(1)
    _picture(wall)
    assert not _cell(wall).shows_card
    wall.set_page(0)
    assert wall.smart_demand() == [] and wall.smart_kept() == ["s1"], "it goes on unseen"
    wall.set_smart_tiles([replace(tile, playing=False)])
    assert not wall._smart_readers
    wall._smart_frame_at[TILE] -= 60
    wall.set_page(1)
    cell = _cell(wall)
    assert not cell.shows_card, "no logo in between"
    wall.set_smart_tiles([tile])
    wall.check_smart()
    assert not cell.shows_card and cell._status == CellStatus.STREAMING
    assert set(wall._smart_readers) == {TILE}
    # Stop: the logo again, at once.
    wall.set_smart_tiles([replace(tile, playing=False, play=False)])
    assert cell.shows_card and not wall._smart_frames and not wall._smart_readers


def test_opened_it_is_made_of_the_cameras_own_tiles(qtbot) -> None:
    wall = _smart_wall(qtbot, 4)
    readers = dict(wall._readers)
    demands: list[list[str]] = []
    wall.view_demand_changed.connect(demands.append)
    _open(wall)
    assert wall.solo and wall.smart_open == "s1" and wall._cells[0].shows_card
    assert set(wall.desktop_demand()) == {*CAMS, "cam-3"}, "none stops to start again"
    kept = list(wall._cells)
    _scene(wall)
    assert _shown(wall) == list(CAMS) and wall._cells == kept, "no tile is built again"
    assert wall.desktop_demand() == list(CAMS) and wall.smart_demand() == []
    assert all(CAMS[0] in demand for demand in demands), demands
    assert all(wall._readers[i] is readers[i] for i in readers), "no reader started again"
    _close(wall)
    assert not wall.solo and wall.smart_open is None and wall._cells == kept
    assert set(wall.desktop_demand()) == {*CAMS, "cam-3"} and TILE in wall._cell_by_smart


def test_a_camera_comes_forward_in_the_same_tile_on_its_main_stream(qtbot) -> None:
    wall = _smart_wall(qtbot, 8)
    cams = [c.id for c in wall._cameras]
    _open(wall)
    _scene(wall, cameras=cams)
    cells = list(wall._cells)
    asked: list[tuple[str, str]] = []
    wall.camera_quality_requested.connect(lambda *what: asked.append(what))
    _scene(wall, "cam-5", cameras=cams)
    assert wall._cells == cells and asked == [("cam-5", "main")]
    wall._glide_from = -math.inf
    wall._glide_on()
    areas = {c.tile_id: c.width() * c.height() for c in cells}
    assert areas["cam-5"] > 4 * max(a for i, a in areas.items() if i != "cam-5")
    assert not wall._glide_timer.isActive()
    assert wall._reader_fps("cam-5") >= wall._reader_fps("cam-1")
    _scene(wall, cameras=cams)
    assert asked == [("cam-5", "main"), ("cam-5", "sub")]
    asked.clear()
    _scene(wall, "cam-2", cameras=cams, main=False)
    assert asked == [], "enlarged on the sub stream"
    _scene(wall, "cam-2", cameras=cams)
    _close(wall)
    assert asked == [("cam-2", "main"), ("cam-2", "sub")], "closed: as before"


def test_every_way_out_gives_the_grid_back(qtbot) -> None:
    ways: list[Callable[[VideoWallWidget], object]] = [
        _close,
        lambda wall: (wall.set_smart_tiles([]), wall.set_grid(3, 3)),
        lambda wall: (wall.set_solo_camera("cam-1"), _close(wall)),
    ]
    for leave in ways:
        wall = _smart_wall(qtbot)
        _open(wall)
        _scene(wall, "cam-1")
        leave(wall)
        assert not wall.solo and wall.smart_open is None and not wall._glide_timer.isActive()
        assert len(wall._cells) == 9
        wall._grid.activate()
        sizes = [cell.size() for cell in wall._cells]
        assert max(s.width() for s in sizes) - min(s.width() for s in sizes) <= 1, sizes
        assert set(wall._quality_by_id.values()) == {"sub"}, wall._quality_by_id
        assert set(wall.desktop_demand()) == set(CAMS)
        assert all(wall._grid.indexOf(cell) >= 0 for cell in wall._cells)


def test_camera_names_are_hidden_only_while_a_smartv_that_hides_them_is_large(qtbot) -> None:
    def names(wall: VideoWallWidget) -> set[bool]:
        return {cell._name_shown for cell in wall._cells}

    def scene(wall: VideoWallWidget, *forward: str, show_names: bool) -> None:
        shown = SmartScene("s1", CAMS, forward, True, show_names)
        wall.set_smart_scene(shown, wall._cameras)

    ways: list[Callable[[VideoWallWidget], object]] = [
        _close,
        lambda wall: wall.set_solo_camera("cam-1"),
        lambda wall: wall.set_smart_tiles([]),
        lambda wall: scene(wall, show_names=True),
    ]
    for leave in ways:
        wall = _smart_wall(qtbot)
        assert names(wall) == {True}
        _open(wall)
        scene(wall, show_names=False)
        assert names(wall) == {False}
        scene(wall, "cam-1", show_names=False)
        assert names(wall) == {False}, "one that comes forward stays without its name"
        leave(wall)
        assert names(wall) == {True}
    wall = _smart_wall(qtbot)
    _open(wall)
    scene(wall, show_names=True)
    cells = list(wall._cells)
    scene(wall, show_names=False)
    assert names(wall) == {False} and wall._cells == cells, "changed while it is large"


def test_a_label_without_the_name_keeps_the_recording_dot_and_the_badges(qtbot) -> None:
    wall = _smart_wall(qtbot)
    cell = _cell(wall, "cam-1")
    cell.set_recording("recording")
    cell.set_motion(("Motion",))
    cell.grab()
    named = cell._overlay_cache["label"][1].toImage()
    cell.set_name_shown(False)
    cell.grab()
    bare = cell._overlay_cache["label"][1].toImage()
    assert 0 < bare.width() < named.width()
    dot = bare.pixelColor(bare.height() // 2, bare.height() // 2)
    assert dot.red() > 150 and dot.green() < 100, "still recording"
    colours = {bare.pixelColor(x, 2).rgba() for x in range(bare.height(), bare.width())}
    assert cell._badge()[1].rgba() in colours, "still says its state"


def test_an_answer_for_a_closed_one_changes_nothing(qtbot) -> None:
    wall = _smart_wall(qtbot)
    _scene(wall, "cam-1")
    assert not wall.solo and _cell(wall).shows_card
    _open(wall)
    wall.set_smart_scene(SmartScene("other", CAMS), wall._cameras)
    assert wall._cells[0].shows_card


def test_one_that_is_played_shows_the_ready_picture_until_nobody_does(qtbot) -> None:
    wall = _smart_wall(qtbot, tile=PLAYED)
    wall.set_large_video(True)
    _open(wall)
    assert wall.smart_demand() == ["s1"] and wall.smart_open is None
    _scene(wall, "cam-1")
    assert wall.desktop_demand() == [], "no camera is decoded for it"
    _picture(wall)
    wall.set_smart_tiles([SHOP])
    assert wall.smart_open == "s1" and not wall._cells[0].shows_card
    _scene(wall)
    assert wall.desktop_demand() == list(CAMS), "decoded behind the last picture"
    assert not wall._cells[0].shows_card
    now = time.monotonic()
    wall._last_frame_at.update(dict.fromkeys(CAMS, now))
    _scene(wall)
    assert _shown(wall) == list(CAMS)


def test_a_played_one_opened_large_is_made_of_tiles_unless_video_was_chosen(qtbot) -> None:
    wall = _smart_wall(qtbot, tile=PLAYED)
    _open(wall)
    assert wall.smart_open == "s1" and wall.smart_made is None
    _scene(wall, "cam-1")
    assert _shown(wall) == list(CAMS)
    assert wall.smart_demand() == [], "its video is asked for no more"
    _close(wall)
    assert wall.smart_demand() == ["s1"]


def test_one_video_is_asked_for_though_nobody_plays_it(qtbot, monkeypatch) -> None:
    wall = _smart_wall(qtbot)
    wall.set_large_video(True)
    _open(wall)
    assert wall.smart_made == "s1" and wall.smart_open is None
    assert wall.smart_demand() == ["s1"] and wall.desktop_demand() == []
    assert wall._cells[0].shows_card, "until its first picture"
    wall.set_smart_tiles([PLAYED])
    _picture(wall)
    wall.set_large_video(False)
    assert wall.smart_made == "s1", "changed for the next one opened"
    # Hidden, the recorder stops making it: it waits to be shown again.
    monkeypatch.setattr(wall, "_on_screen", lambda: False)
    wall.set_smart_tiles([SHOP])
    wall._live_by = -math.inf
    wall.check_smart()
    assert wall.smart_made == "s1"
    _close(wall)
    assert wall.smart_made is None


def test_a_video_the_recorder_does_not_make_becomes_tiles(qtbot) -> None:
    wall = _smart_wall(qtbot)
    wall.set_large_video(True)
    _open(wall)
    wall.check_smart()
    assert wall.smart_made == "s1", "given a moment"
    wall._live_by = -math.inf
    wall.check_smart()
    assert wall.smart_made is None and wall.smart_open == "s1"


def test_more_cameras_than_tiles_get_their_surfaces_a_few_at_a_time(qtbot, monkeypatch) -> None:
    wall = _smart_wall(qtbot, 9, rows=2, cols=2)
    cams = [c.id for c in wall._cameras]
    frame = (bytes(24), 4, 4, "nv12:1")
    wall._gpu_enabled = True
    wall._last_frame_by_id.update(dict.fromkeys(cams, frame))
    painted: list[str] = []
    monkeypatch.setattr(wall, "_render_frame", lambda cam_id, _frame: painted.append(cam_id))
    _open(wall)
    _scene(wall, cameras=cams)
    assert _shown(wall) == cams and painted == [] and wall._fill_timer.isActive()
    wall._fill_on()
    assert painted == cams[:2]
    for _ in cams:
        wall._fill_on()
    assert painted == cams and not wall._fill_timer.isActive()
    _close(wall)
    assert len(wall._cells) == 9


def test_a_camera_of_another_window_is_shown_but_keeps_its_stream(qtbot) -> None:
    wall = _smart_wall(qtbot)
    elsewhere = replace(_cams(1)[0], id="cam-9")
    asked: list[tuple[str, str]] = []
    wall.camera_quality_requested.connect(lambda *what: asked.append(what))
    _open(wall)
    scene = SmartScene("s1", ("cam-0", "cam-9"), ("cam-9",), True)
    wall.set_smart_scene(scene, [*wall._cameras, elsewhere])
    assert _shown(wall) == ["cam-0", "cam-9"]
    assert wall.desktop_demand() == ["cam-0", "cam-9"] and asked == []
    _close(wall)
    assert "cam-9" not in wall._readers and "cam-9" not in wall._cam_by_id
    assert "cam-9" not in {p.cam_id for p in wall.placements()}


def _elsewhere(qtbot, *frames: tuple[str, int, float]) -> VideoWallWidget:
    """Another window with these cameras' (format, first byte, age) pictures."""
    other = _smart_wall(qtbot, 0)
    now = time.monotonic()
    for n, (pixel_format, first, age) in enumerate(frames):
        cam = f"cam-{8 + n}"
        other._last_frame_by_id[cam] = (bytes([first]) * 48, 4, 4, pixel_format)
        other._last_frame_at[cam] = now - age
        other._frame_identities[cam] = (first, 0, 0)
    return other


def test_cameras_of_another_window_open_on_its_last_picture(qtbot) -> None:
    """Their tiles were empty until the next one came (core R12, 2026-12-27)."""
    wall = _smart_wall(qtbot)
    known = [*wall._cameras, *(replace(_cams(1)[0], id=i) for i in ("cam-8", "cam-9"))]
    old = _elsewhere(qtbot, ("rgb", 1, 9.0), ("nv12:1", 2, 0.0))
    new = _elsewhere(qtbot, ("rgb", 3, 5.0))
    wall._gpu_enabled = False
    _open(wall)
    scene = SmartScene("s1", ("cam-0", "cam-8", "cam-9"), (), True)
    wall.set_smart_scene(scene, known, [old, wall, new])
    cell = next(c for c in wall._cells if c.tile_id == "cam-8")
    assert cell._pixmap is not None and cell._frame_identity == (3, 0, 0), "the newest"
    assert cell._refreshing, "it is five seconds old"
    assert "cam-9" not in wall._last_frame_by_id, "a picture for the graphics card, without one"
    # Its own next picture goes on from there, and closing keeps none.
    wall._on_frame_ready("cam-8", bytes(48), 4, 4, "rgb")
    wall._flush_pending_frames()
    assert not cell._refreshing
    _close(wall)
    assert "cam-8" not in wall._last_frame_by_id and "cam-8" in new._last_frame_by_id


def test_a_borrowed_picture_for_the_graphics_card_is_painted(qtbot, monkeypatch) -> None:
    wall = _smart_wall(qtbot)
    wall._gpu_enabled = True
    painted: list[str] = []
    monkeypatch.setattr(wall, "_render_frame", lambda cam_id, _frame: painted.append(cam_id))
    _open(wall)
    guest = replace(_cams(1)[0], id="cam-8")
    other = _elsewhere(qtbot, ("nv12:1", 2, 0.0))
    wall.set_smart_scene(SmartScene("s1", ("cam-8",), (), True), [guest], [other])
    assert wall._fill_timer.isActive()
    wall._fill_on()
    assert painted == ["cam-8"]


def test_the_opened_stream_of_an_answer_is_read() -> None:
    raw = {"id": "s1", "cameras": ["a", 7, "b"], "forward": ["b"], "enlarged": "main"}
    assert smart_scene({"opened": raw}) == SmartScene("s1", ("a", "b"), ("b",), True)
    hidden = smart_scene({"opened": {**raw, "show_names": False}})
    assert hidden == SmartScene("s1", ("a", "b"), ("b",), True, show_names=False)
    for junk in (None, {}, {"opened": None}, {"opened": {"id": 3}}):
        assert smart_scene(junk) is None


def test_a_tile_switched_off_goes_and_its_reader_stops(qtbot, monkeypatch) -> None:
    wall = _smart_wall(qtbot, tile=PLAYED)
    _picture(wall)
    stopped: list[bool] = []
    monkeypatch.setattr(wall._smart_readers[TILE], "stop", lambda: stopped.append(True))
    assert wall.set_smart_tiles([])
    assert stopped == [True] and not wall._smart_readers and not wall._smart_frames
    assert all(cell.smart is None for cell in wall._cells) and wall.smart_demand() == []


def test_a_tile_whose_pictures_stop_says_so(qtbot, monkeypatch) -> None:
    wall = _smart_wall(qtbot, tile=PLAYED)
    _picture(wall)
    wall.check_smart()
    assert _cell(wall)._status == CellStatus.STREAMING
    wall._smart_frame_at[TILE] -= 60
    wall.check_smart()
    assert _cell(wall)._status == CellStatus.RECONNECTING


# -- the window --------------------------------------------------------------


def _show(win, tile: SmartTile = SHOP) -> None:  # noqa: F811
    win._on_smart_tiles([tile], win._smart_watch.generation)


def _named(value: object) -> bool:
    """Whether a smart stream is anywhere in a request."""
    return "s1" in repr(value) or SMART_PREFIX in repr(value)


def test_no_camera_request_ever_carries_a_smart_stream(win, qtbot, monkeypatch) -> None:  # noqa: F811
    placed: list[dict[str, tuple]] = []
    monkeypatch.setattr(win._smart_watch, "place", lambda places: placed.append(dict(places)))
    leased: list[list[str]] = []
    monkeypatch.setattr(win._view_lease, "set_cameras", lambda ids: leased.append(list(ids)))
    _load(win, 4)
    _show(win, SmartTile("s1", "Shop", "smart_s1"))  # the first free place
    wall = win._wall
    assert TILE in [cell.tile_id for cell in wall._cells]
    assert not any(is_smart(camera.id) for camera in win._cameras)

    _FakeClient.calls = []
    result = wall._move_result(TILE, 0)
    assert result is not None
    win._on_wall_layout_edit(result.placements, result.spans, result.page)
    win._on_expand_smart(TILE)
    win._on_smart_scene(SmartScene("s1", tuple(c.id for c in win._cameras), ("cam-1",), True))
    assert len(wall.desktop_demand()) == 4
    win._on_cell_single_click(TILE)
    assert not wall.solo and win._pre_solo_grid is None
    win._sync_view_demand()
    qtbot.wait(50)
    assert placed and placed[-1]["s1"][:3] == (0, 0, 0)
    assert not any(_named(params) for _, params in _FakeClient.calls), _FakeClient.calls
    assert not any(_named(ids) for ids in leased), leased
    assert not any(is_smart(camera.id) for camera in win._cameras)


def test_play_reaches_the_recorder_and_the_tile_at_once(win, monkeypatch) -> None:  # noqa: F811
    asked: list[tuple[str, bool]] = []
    monkeypatch.setattr(win._smart_watch, "play", lambda *what: asked.append(what))
    _load(win, 4)
    _show(win)
    win._wall.smart_play_requested.emit(TILE, True)
    assert asked == [("s1", True)] and win._smart_tiles[TILE].play
    assert _cell(win._wall).smart.play
    win._wall.smart_play_requested.emit("smart:gone", True)
    monkeypatch.setattr("neurowatch.main.may", lambda role: role == "viewer")
    win._wall.smart_play_requested.emit(TILE, False)
    assert asked == [("s1", True)]


def test_the_recorder_is_told_to_go_on_with_a_played_one(win, monkeypatch) -> None:  # noqa: F811
    asked: list[Any] = []
    monkeypatch.setattr(win._smart_watch, "set_shown", lambda *what: asked.append(what))
    _load(win, 4)
    _show(win)
    win._sync_view_demand()
    assert asked[-1][4] == set(), "not one that nobody plays"
    win._wall.smart_play_requested.emit(TILE, True)
    for tab in ("events", "live"):
        win._title_bar.select_tab(tab)
        win._sync_view_demand()
        assert asked[-1][0] == ([] if tab == "events" else ["s1"])
        assert asked[-1][4] == {"s1"}, tab
    win.showMinimized()
    win._sync_view_demand()
    assert asked[-1][0] == [] and asked[-1][4] == set(), "not for a minimized window"
    win.showNormal()
    win._wall.smart_play_requested.emit(TILE, False)
    win._sync_view_demand()
    assert asked[-1][4] == set()


def test_the_setting_reaches_every_window_and_the_recorder(win, monkeypatch) -> None:  # noqa: F811
    asked: list[object] = []
    monkeypatch.setattr(win._smart_watch, "set_shown", lambda *what: asked.append(what))
    _show(win)
    win._apply_settings()
    win._wall.set_solo_smart(TILE)
    win._sync_view_demand()
    assert asked[-1][1] == "s1" and asked[-1][3] == [], "tiles, by default"
    win._wall.set_solo_camera(None)
    win._config.setdefault("ui", {})["smartv_large"] = "video"
    win._apply_settings()
    assert all(wall._large_video for wall in win._walls())
    win._wall.set_solo_smart(TILE)
    win._sync_view_demand()
    assert asked[-1][1] is None and asked[-1][3] == ["s1"]


def test_settings_choose_tiles_or_one_video(qtbot, monkeypatch) -> None:
    from neurowatch.dialogs.settings_dialog import SettingsDialog

    monkeypatch.setattr(SettingsDialog, "_scan_drives", lambda self: None)
    monkeypatch.setattr(SettingsDialog, "_read_archive_status", lambda self: None)
    for saved, shown in ((None, "tiles"), ("video", "video"), ("newer", "tiles")):
        dialog = SettingsDialog({"ui": {} if saved is None else {"smartv_large": saved}})
        qtbot.addWidget(dialog)
        assert dialog.get_config()["ui"]["smartv_large"] == shown
    dialog._smartv_large.set_value("video")
    assert dialog.get_config()["ui"]["smartv_large"] == "video"


def test_a_saved_layout_comes_back_and_the_smart_tile_gives_way(win) -> None:  # noqa: F811
    _load(win, 4)
    wall = win._wall
    before = [(p.cam_id, p.page, *p.slot) for p in wall.placements()]
    win._save_wall_layout("Day", False)
    _show(win, SmartTile("s1", "Shop", "smart_s1", (0, 0, 0, 1, 1)))
    assert [(p.cam_id, p.page, *p.slot) for p in wall.placements()] != before
    _press(win, win, 0)
    assert [(p.cam_id, p.page, *p.slot) for p in wall.placements()] == before
    assert set(wall.smart_places()) == {"s1"}, "and is still there"


def test_an_answer_from_before_a_move_does_not_undo_it(win) -> None:  # noqa: F811
    _load(win, 2)
    _show(win)
    before = win._smart_watch.generation
    win._keep_smart_places({"s1": (0, 1, 1, 1, 1)})
    win._on_smart_tiles([SHOP], before)
    assert win._wall.smart_tiles[0].position == (0, 1, 1, 1, 1)


# -- asking the recorder -----------------------------------------------------


class _Recorder:
    def __init__(self) -> None:
        self.calls: list[tuple[str, dict[str, Any]]] = []
        self.answer: Callable[[], object] = lambda: {"tiles": []}

    def call(self, method: str, params: dict[str, Any]) -> object:
        self.calls.append((method, params))
        return self.answer()


@pytest.fixture
def watch(qtbot):
    recorder = _Recorder()
    worker = SmartWatchWorker(None, client_id="ui-1", client_factory=lambda: recorder)
    yield worker, recorder
    worker.stop()


def test_the_worker_asks_renews_places_and_lets_go(qtbot, watch, monkeypatch) -> None:
    monkeypatch.setattr("neurowatch.ipc.smart_watch.RENEW_INTERVAL_S", 0.02)
    worker, recorder = watch
    worker.start()
    qtbot.waitUntil(lambda: len(recorder.calls) == 1)
    assert recorder.calls[0][1]["ids"] == []
    worker.set_shown(["s1"])
    qtbot.waitUntil(lambda: sum(c[1].get("ids") == ["s1"] for c in recorder.calls) >= 3)
    worker.place({"s1": (1, 2, 3, 1, 2)})
    qtbot.waitUntil(lambda: any(c[0] == "restream.place_tiles" for c in recorder.calls))
    saved = next(c[1] for c in recorder.calls if c[0] == "restream.place_tiles")
    position = {"page": 1, "row": 2, "col": 3, "row_span": 1, "col_span": 2}
    assert saved == {"tiles": [{"id": "s1", "position": position}]}
    worker.stop()
    assert recorder.calls[-1] == ("restream.watch", {"client_id": "ui-1", "ids": [], "ttl_ms": 0})


def test_the_worker_says_play_before_it_asks_again(qtbot, watch) -> None:
    worker, recorder = watch
    worker.set_shown(["s1"])
    before = worker.generation
    worker.play("s1", True)
    assert worker.generation > before, "an answer from before Play does not undo it"
    worker.start()
    qtbot.waitUntil(lambda: len(recorder.calls) >= 2)
    assert recorder.calls[0] == ("restream.play_tile", {"id": "s1", "play": True})
    assert recorder.calls[1][0] == "restream.watch"


def test_the_worker_says_which_to_make_while_on_screen(qtbot, watch) -> None:
    worker, recorder = watch
    worker.set_shown(["s1"], None, {"2": (["s2"], None)}, ["s2"])
    worker.start()
    qtbot.waitUntil(lambda: len(recorder.calls) >= 2)
    asked = {call["client_id"]: call["make"] for _, call in recorder.calls}
    assert asked == {"ui-1": [], "ui-1-2": ["s2"]}
    worker.set_shown(["s1"], None, {"2": (["s2"], None)})
    qtbot.waitUntil(lambda: recorder.calls[-1][1]["make"] == [] and len(recorder.calls) >= 4)


def test_the_worker_goes_on_asking_for_a_played_one_off_screen(qtbot, watch, monkeypatch) -> None:
    monkeypatch.setattr("neurowatch.ipc.smart_watch.RENEW_INTERVAL_S", 0.02)
    worker, recorder = watch
    worker.set_shown([], None, None, (), ["s1"])
    assert worker.shown == (), "it is not on screen"
    worker.start()
    qtbot.waitUntil(lambda: sum(c[1].get("ids") == ["s1"] for c in recorder.calls) >= 3)
    worker.set_shown(["s1", "s2"], None, None, (), ["s1"])
    qtbot.waitUntil(lambda: recorder.calls[-1][1]["ids"] == ["s1", "s2"])
    worker.set_shown([])
    qtbot.waitUntil(lambda: recorder.calls[-1][1]["ids"] == [])


def test_a_recorder_that_is_away_costs_nothing(qtbot, watch) -> None:
    worker, recorder = watch

    def away() -> object:
        raise ConnectionError("no recorder")

    recorder.answer = away
    seen: list[object] = []
    worker.tiles.connect(lambda tiles, _generation: seen.append(tiles))
    worker.start()
    qtbot.waitUntil(lambda: len(recorder.calls) >= 1)
    worker.refresh()
    qtbot.waitUntil(lambda: len(recorder.calls) >= 2)
    assert seen == [] and worker.isRunning(), "the wall keeps what it shows"


def test_an_opened_one_is_asked_for_often_and_answered(qtbot, watch) -> None:
    worker, recorder = watch
    opened = {"id": "s1", "cameras": ["cam-0"], "forward": [], "enlarged": "sub"}
    recorder.answer = lambda: {"tiles": [], "opened": opened}
    seen: list[object] = []
    worker.scene.connect(seen.append)
    worker.set_shown([], "s1")
    worker.start()
    qtbot.waitUntil(lambda: len(seen) >= 2, timeout=2000)
    assert recorder.calls[0][1]["open"] == "s1" and seen[0] == SmartScene("s1", ("cam-0",))
    worker.set_shown([])
    qtbot.waitUntil(lambda: recorder.calls[-1][1].get("open") is None)


def test_the_switch_is_saved_for_smart_streams_only() -> None:
    raw = {"id": "s1", "name": "Shop", "kind": "smart", "path": "shop", "wall": {"shown": True}}
    stream = CombinedStream.from_json(raw)
    assert stream.on_wall and stream.to_json()["wall"] == {"shown": True}, "its place is not sent"
    stream.kind = "stitched"
    assert stream.to_json()["wall"] == {"shown": False}
    assert not CombinedStream.from_json({"kind": "smart"}).on_wall


def test_every_camera_of_one_opened_large_is_as_smooth_as_in_a_small_wall(qtbot) -> None:
    """More than 16 cameras are a crowded wall; SMARTV is watched, so not there."""
    wall = _smart_wall(qtbot, 20, rows=5, cols=5)
    limits = wall._preview_fps
    assert limits.wall > limits.dense
    assert {wall._reader_fps(c.id) for c in wall._cameras} == {float(limits.dense)}
    _open(wall)
    _scene(wall, "cam-1", cameras=[c.id for c in wall._cameras])
    assert len(wall._scene_ids()) == 20
    assert {wall._reader_fps(c.id) for c in wall._cameras} == {float(limits.wall)}
    assert wall._render_timer.interval() == round(500 / limits.wall), "painted as often"
    _close(wall)
    wall.set_grid(5, 5)
    assert {wall._reader_fps(c.id) for c in wall._cameras} == {float(limits.dense)}


def test_a_playing_tile_keeps_its_rate_on_a_crowded_wall(qtbot) -> None:
    wall = _smart_wall(qtbot, 24, rows=5, cols=5)
    small, dense = wall._target_ui_fps(1), wall._reader_fps("cam-0")
    assert dense < small
    before = wall._render_timer.interval()
    wall.set_smart_tiles([PLAYED])
    asked: dict[str, float | None] = {}
    for key, reader in ((TILE, wall._smart_readers[TILE]), ("cam-0", wall._readers["cam-0"])):
        reader.set_max_emit_fps = lambda fps, key=key: asked.update({key: fps})
    wall._retune()
    assert asked == {TILE: small, "cam-0": dense}, "the cameras stay as they were"
    assert wall._render_timer.interval() < before, "it is painted as often"
    wall.set_smart_tiles([SHOP])
    assert wall._render_timer.interval() == before, "and that ends with it"


def test_one_that_begins_to_play_while_a_tile_is_dragged_shows_it(qtbot) -> None:
    wall = _smart_wall(qtbot)
    wall._begin_layout_drag("move", TILE, _cell(wall), wall.mapToGlobal(QPoint(5, 5)))
    assert wall.layout_drag_active
    wall.set_smart_tiles([PLAYED])
    assert wall.layout_drag_active and set(wall._smart_readers) == {TILE}
    assert not wall.set_smart_tiles([]), "the tiles themselves stay until it is dropped"
    assert _cell(wall).smart is not None
    wall._end_layout_drag()
    assert wall.set_smart_tiles([])
