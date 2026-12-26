"""Smart streams on the video wall are tiles of their own kind, never cameras:
laid out with the cameras, and out of everything that is meant for one."""

from __future__ import annotations

from collections.abc import Callable
from typing import Any

import pytest
from PySide6.QtCore import QPoint
from test_wall_layout_edit import _cams, _wall, fake_readers  # noqa: F401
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
from neurowatch.models.camera import WallPosition
from neurowatch.models.restream import CombinedStream
from neurowatch.models.smart_tile import SMART_PREFIX, SmartTile, is_smart, smart_tiles
from neurowatch.widgets.cell_widget import CellStatus
from neurowatch.widgets.video_wall import VideoWallWidget

SHOP = SmartTile("s1", "Shop", "smart_s1", (0, 0, 1, 1, 1))
TILE = SHOP.tile_id


def _smart_wall(qtbot, cameras: int = 3, tile: SmartTile = SHOP, **grid: int) -> VideoWallWidget:
    """The cameras have places saved, around the tile's."""
    cams = _cams(cameras)
    cols = grid.get("cols", 3)
    taken = tile.position[:3] if tile.position else None
    cells = ((n // (grid.get("rows", 3) * cols), n // cols % 3, n % cols) for n in range(99))
    for cam, (page, row, col) in zip(cams, (c for c in cells if c != taken), strict=False):
        cam.wall_position = WallPosition(page, row, col)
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
        SmartTile("c", "Smart stream", "smart_c", None),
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
    wall = _smart_wall(qtbot)
    cell = _cell(wall)
    assert cell._badge()[0] != "LIVE"
    _picture(wall)
    assert cell._status == CellStatus.STREAMING
    assert cell._badge()[0] == "SMART"
    assert "Smart stream" in cell.toolTip()
    menu = cell._build_smart_menu(TILE)
    texts = [action.text() for action in menu.actions() if not action.isSeparator()]
    assert texts[0] == "Smart Streams…"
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


def test_a_smart_tile_does_not_leave_the_main_window(qtbot) -> None:
    wall = _smart_wall(qtbot)
    wall.set_move_targets([("Window 2", "w2")])
    outside = wall.mapToGlobal(QPoint(-500, -500))
    wall._begin_layout_drag("move", TILE, _cell(wall), wall.mapToGlobal(QPoint(5, 5)))
    assert not wall._drag_leaves_window(outside)
    wall._end_layout_drag()


def test_only_a_page_that_is_shown_is_drawn(qtbot) -> None:
    tile = SmartTile("s1", "Shop", "smart_s1", (1, 0, 0, 1, 1))
    wall = _smart_wall(qtbot, 4, tile, rows=2, cols=2)
    assert wall.page_count == 2 and wall.smart_demand() == []
    wall.set_page(1)
    assert wall.smart_demand() == ["s1"] and wall.desktop_demand() == []
    assert wall._cells[0].tile_id == TILE


def test_alone_and_back(qtbot) -> None:
    wall = _smart_wall(qtbot)
    wall.set_solo_smart(TILE)
    wall.set_grid(1, 1)
    assert wall.solo and wall.smart_demand() == ["s1"] and wall.desktop_demand() == []
    assert wall._solo_camera_id is None and wall._cells[0].tile_id == TILE
    wall.set_grid(3, 3)
    wall.set_solo_camera(None)
    assert not wall.solo and set(wall.desktop_demand()) == {"cam-0", "cam-1", "cam-2"}


def test_a_tile_switched_off_goes_and_its_reader_stops(qtbot, monkeypatch) -> None:
    wall = _smart_wall(qtbot)
    _picture(wall)
    stopped: list[bool] = []
    monkeypatch.setattr(wall._smart_readers[TILE], "stop", lambda: stopped.append(True))
    assert wall.set_smart_tiles([])
    assert stopped == [True] and not wall._smart_readers and not wall._smart_frames
    assert all(cell.smart is None for cell in wall._cells) and wall.smart_demand() == []


def test_a_tile_whose_pictures_stop_says_so(qtbot, monkeypatch) -> None:
    wall = _smart_wall(qtbot)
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
    win._on_cell_single_click(TILE)
    win._sync_view_demand()
    qtbot.wait(50)
    assert placed and placed[-1]["s1"][:3] == (0, 0, 0)
    assert not any(_named(params) for _, params in _FakeClient.calls), _FakeClient.calls
    assert not any(_named(ids) for ids in leased), leased
    assert not any(is_smart(camera.id) for camera in win._cameras)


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


def test_the_switch_is_saved_for_smart_streams_only() -> None:
    raw = {"id": "s1", "name": "Shop", "kind": "smart", "path": "shop", "wall": {"shown": True}}
    stream = CombinedStream.from_json(raw)
    assert stream.on_wall and stream.to_json()["wall"] == {"shown": True}, "its place is not sent"
    stream.kind = "stitched"
    assert stream.to_json()["wall"] == {"shown": False}
    assert not CombinedStream.from_json({"kind": "smart"}).on_wall
