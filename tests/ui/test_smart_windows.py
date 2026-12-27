"""A SMARTV moves between the main window and extra windows as a camera does,
and is in exactly one of them, whatever happens to either."""

from __future__ import annotations

from collections.abc import Callable
from dataclasses import replace

import pytest
from PySide6.QtCore import QPoint
from test_smart_wall import SHOP, TILE, _named
from test_wall_layouts_window import (  # noqa: F401
    _FakeClient,
    _load,
    _press,
    layouts_file,
    make_win,
    messages,
    win,
)

from neurowatch.dialogs.new_window_dialog import NewWindowDialog
from neurowatch.ipc.smart_watch import SmartWatchWorker
from neurowatch.main import MainWindow
from neurowatch.models.smart_tile import SMART_PREFIX, SmartScene, SmartTile, is_smart
from neurowatch.models.window_session import saved_windows
from neurowatch.widgets.detached_wall import DetachedWallWindow
from neurowatch.widgets.video_wall import VideoWallWidget

YARD = SmartTile("s2", "Yard", "smart_s2", None)


def _answer(win: MainWindow, *tiles: SmartTile) -> None:  # noqa: F811
    """What the recorder says is switched on, with the places it was given."""
    known = win._smart_tiles
    tiles = tuple(
        replace(t, position=known[t.tile_id].position) if t.tile_id in known else t for t in tiles
    )
    win._on_smart_tiles(list(tiles), win._smart_watch.generation)


def _start(win: MainWindow, cameras: int = 12) -> DetachedWallWindow:  # noqa: F811
    """The main window with a SMARTV, and Window 2 with some cameras."""
    _load(win, cameras)
    _answer(win, replace(SHOP, position=None))
    window = win._open_detached_window(1)
    assert window is not None
    win.show()
    assert window.tile_ids == ["cam-9", "cam-10", "cam-11", TILE], "it went with its page"
    assert win._move_camera(TILE, None)
    assert _holders(win, TILE) == ["main"]
    return window


def _holders(win: MainWindow, tile_id: str) -> list[str]:  # noqa: F811
    walls = {"main": win._wall} | {f"w{w.number}": w.wall for w in win._detached}
    return [key for key, wall in walls.items() if tile_id in _tiles(wall)]


def _tiles(wall: VideoWallWidget) -> list[str]:
    return [p.cam_id for p in wall.tile_placements()]


def _everywhere_once(win: MainWindow, *smart: str) -> None:  # noqa: F811
    for tile_id in [*smart, *(c.id for c in win._cameras)]:
        assert len(_holders(win, tile_id)) == 1, f"{tile_id} is in {_holders(win, tile_id)}"


def _slot(wall: VideoWallWidget, tile_id: str) -> int:
    return next(i for i, cell in enumerate(wall._cells) if cell.tile_id == tile_id)


@pytest.fixture
def two(win) -> DetachedWallWindow:  # noqa: F811
    return _start(win)


def test_move_to_takes_it_to_a_window_and_back(win, two) -> None:  # noqa: F811
    win._navigate_to_page(win._wall._placements[TILE].page)
    cell = win._wall._cells[_slot(win._wall, TILE)]
    menus = {a.text(): a for a in cell._build_smart_menu(TILE).actions()}
    assert "Move to" in menus
    before = win._wall.tile_placements()
    cell.move_to_requested.emit(TILE, f"window-{two.number}")
    assert _holders(win, TILE) == [f"w{two.number}"]
    assert TILE in two.tile_ids and TILE not in two.camera_ids
    assert "SMARTV" in two.windowTitle()
    _everywhere_once(win, TILE)
    two.wall.cell_move_requested.emit(TILE, "main")
    assert _holders(win, TILE) == ["main"]
    assert {p.cam_id for p in win._wall.tile_placements()} == {p.cam_id for p in before}
    _everywhere_once(win, TILE)


def test_it_is_dragged_out_like_a_camera(win, two) -> None:  # noqa: F811
    wall = win._wall
    win._navigate_to_page(wall._placements[TILE].page)
    cell = wall._cells[_slot(wall, TILE)]
    wall._begin_layout_drag("move", TILE, cell, wall.mapToGlobal(QPoint(5, 5)))
    outside = wall.window().mapToGlobal(QPoint(-500, -500))
    assert wall._drag_leaves_window(outside)
    wall._end_layout_drag()


def test_it_swaps_with_a_camera_both_ways(win, two) -> None:  # noqa: F811
    camera = two.camera_ids[0]
    place = two.pages()[0][camera]
    two.wall.drop_camera(TILE, _slot(two.wall, camera))
    assert _holders(win, TILE) == [f"w{two.number}"] and _holders(win, camera) == ["main"]
    at = two.wall._placements[TILE]
    assert (at.page, at.row, at.col) == (place.page, place.row, place.col)
    _everywhere_once(win, TILE)
    # A camera of the main window dropped on it: it goes there.
    other = win._wall.placements()[0].cam_id
    two.wall.drop_camera(other, _slot(two.wall, TILE))
    assert _holders(win, TILE) == ["main"] and _holders(win, other) == [f"w{two.number}"]
    _everywhere_once(win, TILE)


def test_a_page_takes_its_smartv_along_and_may_be_nothing_else(win) -> None:  # noqa: F811
    _load(win, 9)
    _answer(win, replace(SHOP, position=None))
    assert win._wall.page_count == 2 and _page_of(win, 1) == [TILE]
    assert win._can_open_window(0) and win._can_open_window(1) and win._can_open_window()
    window = win._open_detached_window(1)
    assert window is not None and window.tile_ids == [TILE] and window.camera_ids == []
    assert win._wall.page_count == 1
    assert "0 camera" not in window.windowTitle()
    window.update_cameras(win._cameras)
    _answer(win, SHOP)
    assert not window._closing, "it holds a SMARTV"


def _beside_a_smartv(win: MainWindow, monkeypatch) -> DetachedWallWindow:  # noqa: F811
    """2x2 with a 2x2 SMARTV on page 1 and four cameras on page 2, which "New
    Window" moves out. As reported: it listed only page 1 (2026-12-27)."""
    _load(win, 4)
    win._on_grid_changed(2, 2)
    _answer(win, replace(SHOP, position=(0, 0, 0, 2, 2)))
    win.show()
    cameras = next(p for p in (0, 1) if TILE not in _page_of(win, p))
    listed: list[int] = []

    def choose(dialog: NewWindowDialog) -> int:
        listed.extend(dialog._pages)
        dialog._group.button(cameras).setChecked(True)
        return NewWindowDialog.DialogCode.Accepted

    monkeypatch.setattr("neurowatch.main.run_dialog", choose)
    win._on_new_window()
    assert listed == [0, 1]
    (window,) = win._detached
    assert window.camera_ids == ["cam-0", "cam-1", "cam-2", "cam-3"]
    assert _tiles(win._wall) == [TILE]
    _everywhere_once(win, TILE)
    return window


def test_the_page_of_cameras_leaves_the_smartv_alone(win, monkeypatch) -> None:  # noqa: F811
    said: list[str] = []
    monkeypatch.setattr(
        "neurowatch.main.show_message", lambda _parent, _title, text, **_kw: said.append(text)
    )
    window = _beside_a_smartv(win, monkeypatch)
    # It is the last tile here now, whatever is asked.
    assert not win._can_open_window()
    assert not win._move_camera(TILE, window)
    assert said == ["The main window keeps at least one tile."]
    window.wall.drop_camera(TILE, 0)
    _everywhere_once(win, TILE)
    # A camera comes back; then the SMARTV may go, and that camera may not.
    assert win._move_camera("cam-1", None) and win._move_camera(TILE, window)
    assert not win._move_camera("cam-1", window) and _tiles(win._wall) == ["cam-1"]
    _everywhere_once(win, TILE)


def test_a_smartv_alone_that_is_switched_off_leaves_free_places(win, monkeypatch) -> None:  # noqa: F811
    window = _beside_a_smartv(win, monkeypatch)
    _answer(win)
    assert _tiles(win._wall) == [] and win._wall.page_count == 1
    assert win._detached == [window] and len(window.camera_ids) == 4, "they play on there"
    win._on_grid_changed(3, 3)
    assert not win._can_open_window()
    # Any way back works: one camera, then the window closed.
    assert win._move_camera("cam-2", None) and _tiles(win._wall) == ["cam-2"]
    window.animate_close = False
    window.close()
    assert sorted(_tiles(win._wall)) == ["cam-0", "cam-1", "cam-2", "cam-3"]


def test_a_smartv_alone_after_a_restart_and_with_saved_layouts(make_win, monkeypatch) -> None:  # noqa: F811
    first = make_win()
    window = _beside_a_smartv(first, monkeypatch)
    first._save_wall_layout("Apart", False)
    window.animate_close = False
    window.close()
    assert not first._detached
    _press(first, first, 0)
    assert [w.camera_ids for w in first._detached] == [["cam-0", "cam-1", "cam-2", "cam-3"]]
    assert _tiles(first._wall) == [TILE]
    desktop = first._windows_session()
    first.close()

    again = make_win()
    _load(again, 4)
    again._config["desktop"] = desktop
    again.show()
    again.restore_windows()
    assert _tiles(again._wall) == [], "the recorder has not said yet that there is one"
    _answer(again, SHOP)
    assert _tiles(again._wall) == [TILE] and len(again._detached[0].camera_ids) == 4
    _everywhere_once(again, TILE)


def test_cameras_removed_beside_a_smartv_alone(win, monkeypatch) -> None:  # noqa: F811
    window = _beside_a_smartv(win, monkeypatch)
    window.animate_close = False
    for left in (2, 0):
        win._cameras = win._cameras[:left]
        win._refresh_walls()
        window.update_cameras(win._cameras)
        assert _tiles(win._wall) == [TILE]
    assert not window.tile_ids


def _page_of(win: MainWindow, page: int) -> list[str]:  # noqa: F811
    return [p.cam_id for p in win._wall.tile_placements() if p.page == page]


def test_the_last_camera_of_the_main_window_is_not_swapped_away(win) -> None:  # noqa: F811
    _load(win, 5)
    _answer(win, replace(SHOP, position=None))
    win._on_grid_changed(2, 2)
    window = win._open_detached_window(1)
    assert window is not None and window.tile_ids == ["cam-4", TILE]
    for camera in ("cam-1", "cam-2", "cam-3"):
        assert win._move_camera(camera, window)
    assert [c.id for c in win._main_wall_cameras()] == ["cam-0"]
    assert win._wall._layout_editable()
    win._wall.drop_camera(TILE, _slot(win._wall, "cam-0"))
    assert _holders(win, "cam-0") == ["main"]


def test_closing_the_window_brings_it_back_to_its_place(win) -> None:  # noqa: F811
    _load(win, 4)
    _answer(win, replace(SHOP, position=None))
    win._on_grid_changed(2, 2)
    before = win._wall.tile_placements()
    window = win._open_detached_window(1)
    assert window is not None and window.tile_ids == [TILE]
    window.animate_close = False
    window.close()
    assert win._wall.tile_placements() == before


def test_two_windows_each_have_one_large(win, two) -> None:  # noqa: F811
    _answer(win, SHOP, YARD)
    assert win._move_camera(YARD.tile_id, two)
    win._on_expand_smart(TILE)
    two.wall.smart_expand_requested.emit(YARD.tile_id)
    assert win._wall.smart_open == "s1" and two.wall.smart_open == "s2"
    win._sync_view_demand()
    key = f"window-{two.number}"
    views = win._smart_watch._views
    assert views["main"] == (("s1",), "s1") and views[key] == (("s2",), "s2")
    # Each answer goes to the window that asked. Cameras of the main window
    # are only guests there: their stream is not changed for it.
    ids = tuple(c.id for c in win._cameras)
    _FakeClient.calls = []
    win._on_window_smart_scene(SmartScene("s2", ids[:3], (ids[0],), True), key)
    shown = {c.tile_id for c in two.wall._cells if not c.isHidden()}
    assert shown == set(ids[:3])
    away = {c.id for c in win._main_wall_cameras()}
    switched = [p["id"] for m, p in _FakeClient.calls if m == "camera.set_stream"]
    assert not away & set(switched)
    assert win._wall.smart_open == "s1"
    two.wall.smart_clicked.emit(YARD.tile_id)
    assert not two.wall.solo and win._wall.smart_open == "s1"


def test_it_is_never_named_to_the_recorder_as_a_camera(win, two, monkeypatch) -> None:  # noqa: F811
    leased: list[list[str]] = []
    monkeypatch.setattr(win._view_lease, "set_cameras", lambda ids: leased.append(list(ids)))
    _FakeClient.calls = []
    assert win._move_camera(TILE, two)
    two.wall.smart_expand_requested.emit(TILE)
    key = f"window-{two.number}"
    ids = tuple(c.id for c in win._cameras)
    win._on_window_smart_scene(SmartScene("s1", ids[:2], (), True), key)
    win._sync_view_demand()
    two.exit_single_view()
    two.set_grid(2, 2)
    win._on_grid_changed(2, 2)
    assert win._move_camera(TILE, None)
    for method, params in _FakeClient.calls:
        if method != "config.set":  # which window it is in is kept there
            assert not _named(params), (method, params)
    assert not any(_named(ids) for ids in leased)


def test_switched_off_it_goes_and_a_window_left_empty_closes(win, two, qtbot) -> None:  # noqa: F811
    assert win._move_camera(TILE, two)
    cameras = two.camera_ids
    _answer(win)
    assert _holders(win, TILE) == [] and two.camera_ids == cameras
    _answer(win, SHOP)
    assert win._move_camera(TILE, two)
    for camera in cameras:
        assert win._move_camera(camera, None)
    assert two in win._detached and two.tile_ids == [TILE]
    two.animate_close = False
    _answer(win)
    qtbot.waitUntil(lambda: two not in win._detached)
    _everywhere_once(win)


def test_a_drag_in_a_window_is_not_ended_by_an_answer(win, two) -> None:  # noqa: F811
    assert win._move_camera(TILE, two)
    camera = two.camera_ids[0]
    cell = two.wall._cells[_slot(two.wall, camera)]
    two.wall._begin_layout_drag("move", camera, cell, two.wall.mapToGlobal(QPoint(5, 5)))
    _answer(win)
    assert two.wall.layout_drag_active
    two.wall._end_layout_drag()
    _answer(win)
    assert _holders(win, TILE) == []


@pytest.mark.parametrize("alone", [True, False])
def test_opened_again_it_is_in_its_window(make_win, qtbot, alone) -> None:  # noqa: F811
    first = make_win()
    window = _start(first)
    assert first._move_camera(TILE, window)
    if alone:
        for camera in window.camera_ids:
            assert first._move_camera(camera, None)
    tiles = window.wall.tile_placements()
    desktop = first._windows_session()
    first.close()

    again = make_win()
    _load(again, 12)
    again._config["desktop"] = desktop
    assert saved_windows(again._config)
    again.show()
    again.restore_windows()
    # The recorder has not said yet which there are: it is there as its card.
    (opened,) = again._detached
    assert opened.wall.tile_placements() == tiles
    qtbot.wait(20)
    assert again._detached == [opened], "never closed while the recorder says nothing"
    _answer(again, SHOP)
    assert opened.wall.tile_placements() == tiles and _holders(again, TILE) == ["w2"]
    assert opened.wall.smart_tiles[0].name == "Shop"


def test_one_deleted_while_the_app_was_closed_leaves_no_window(make_win, qtbot) -> None:  # noqa: F811
    win = make_win()  # noqa: F811
    _load(win, 4)
    tile = {"camera_id": TILE, "page": 0, "row": 0, "col": 0, "row_span": 1, "col_span": 1}
    saved = {"number": 2, "rows": 1, "cols": 1, "tiles": [tile], "page": 0, "cycling": False}
    win._config["desktop"] = {"windows": [saved]}
    win.show()
    win.restore_windows()
    assert len(win._detached) == 1
    win._detached[0].animate_close = False
    _answer(win)
    qtbot.waitUntil(lambda: not win._detached)


def test_a_layout_applied_puts_it_in_the_main_window(win, two) -> None:  # noqa: F811
    assert win._move_camera(TILE, two)
    win._save_wall_layout("Day", False)
    assert SMART_PREFIX not in repr(win._capture_wall_layout("Day"))
    cameras = two.camera_ids
    _press(win, win, 0)
    assert _holders(win, TILE) == ["main"]
    window = next(w for w in win._detached if w.number == two.number)
    assert window.camera_ids == cameras and not any(is_smart(i) for i in window.tile_ids)
    _everywhere_once(win, TILE)


def test_each_window_is_asked_for_under_its_own_name(qtbot, monkeypatch) -> None:
    monkeypatch.setattr("neurowatch.ipc.smart_watch.RENEW_INTERVAL_S", 0.02)
    calls: list[dict] = []

    class Recorder:
        def call(self, _method: str, params: dict) -> object:
            calls.append(params)
            opened = {"id": params.get("open"), "cameras": ["cam-0"], "forward": []}
            return {"tiles": [], **({"opened": opened} if params.get("open") else {})}

    def asked(client: str) -> Callable[[], bool]:
        return lambda: any(c["client_id"] == client and c["ids"] for c in calls)

    worker = SmartWatchWorker(None, client_id="ui-1", client_factory=Recorder)
    scenes: list[tuple[str, str]] = []
    worker.window_scene.connect(lambda scene, key: scenes.append((scene.stream_id, key)))
    worker.set_shown(["s1"], None, {"window-2": (["s2"], "s2"), "window-3": ([], None)})
    worker.start()
    try:
        qtbot.waitUntil(asked("ui-1"))
        qtbot.waitUntil(asked("ui-1-window-2"))
        qtbot.waitUntil(lambda: ("s2", "window-2") in scenes)
        assert not any(c["client_id"].endswith("window-3") for c in calls)
        assert all(c["open"] is None for c in calls if c["client_id"] == "ui-1")
        worker.set_shown(["s1"])  # Window 2 closed: let go at once
        released = {"client_id": "ui-1-window-2", "ids": [], "ttl_ms": 0}
        qtbot.waitUntil(lambda: released in calls)
        after = len(calls)
        qtbot.waitUntil(lambda: len(calls) > after + 3)
        assert {c["client_id"] for c in calls[after:]} == {"ui-1"}
    finally:
        worker.stop()
    assert calls[-1] == {"client_id": "ui-1", "ids": [], "ttl_ms": 0}


@pytest.mark.parametrize("extra", [False, True], ids=["main window", "extra window"])
def test_opened_large_away_from_its_cameras_no_tile_is_empty(win, monkeypatch, extra) -> None:  # noqa: F811
    window = _beside_a_smartv(win, monkeypatch)
    here, there = win._wall, window.wall
    if extra:  # the other way round: the SMARTV and one camera there
        for camera in ("cam-0", "cam-1", "cam-2"):
            assert win._move_camera(camera, None)
        assert win._move_camera(TILE, window)
        here, there = there, here
    cameras = [cam.id for cam in there._cameras]
    for camera in cameras:
        there._on_frame_ready(camera, bytes(48), 4, 4, "rgb")
    here.smart_expand_requested.emit(TILE)
    scene = SmartScene("s1", tuple(cameras), (), True)
    if extra:
        win._on_window_smart_scene(scene, f"window-{window.number}")
    else:
        win._on_smart_scene(scene)
    shown = {c.camera.id: c._pixmap is not None for c in here._cells if c.camera is not None}
    assert shown == dict.fromkeys(cameras, True)
