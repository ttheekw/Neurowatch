"""New Window: move a wall page to its own window, and back when it closes."""

from __future__ import annotations

from collections.abc import Iterator
from typing import ClassVar

import pytest
from PySide6.QtCore import QEvent, QPoint, Qt
from PySide6.QtGui import QKeyEvent, QPalette
from PySide6.QtWidgets import QApplication, QLabel, QMenu, QPushButton

from neurowatch.dialogs.new_window_dialog import NewWindowDialog, PageSummary, WindowSummary
from neurowatch.dialogs.settings_dialog import SettingsDialog
from neurowatch.main import MainWindow
from neurowatch.models.camera import CameraConfig
from neurowatch.widgets.detached_wall import DetachedWallWindow
from neurowatch.widgets.window_chrome import GRIP_WIDTH, ChromeTitleBar


class _FakeClient:
    _endpoint = "unix:/nonexistent/test-detached.sock"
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
        if method in ("camera.list",):
            return []
        if method == "camera.status_all":
            return {}
        return {"ok": True}


@pytest.fixture
def win(monkeypatch, qtbot) -> Iterator[MainWindow]:
    _FakeClient.calls = []
    monkeypatch.setattr("neurowatch.main.SyncIpcClient", _FakeClient)
    monkeypatch.setattr("neurowatch.ipc.frame_reader.SHM_PREFIX", "/nonexistent/nw-test-")
    window = MainWindow()
    qtbot.addWidget(window)
    yield window
    window.close()
    # Delete it now: every MainWindow restyles all live widgets on startup,
    # so windows left for a later event loop slow down each following test.
    window.deleteLater()
    QApplication.sendPostedEvents(None, QEvent.Type.DeferredDelete)


def _load(win: MainWindow, count: int) -> list[str]:
    win._cameras = [
        CameraConfig(id=f"cam-{i}", name=f"Cam {i}", url="rtsp://x") for i in range(count)
    ]
    win._refresh_all()
    return [c.id for c in win._cameras]


def _ids(start: int, stop: int) -> list[str]:
    return [f"cam-{i}" for i in range(start, stop)]


def _page_ids(win: MainWindow, page: int) -> list[str]:
    return [p.cam_id for p in win._wall.placements() if p.page == page]


def test_new_window_needs_a_page_to_spare(win) -> None:
    _load(win, 9)
    assert not win._toolbar._new_window_btn.isEnabled()
    assert "at least two pages" in win._toolbar._new_window_btn.toolTip()
    assert win._open_detached_window(0) is None

    _load(win, 18)
    assert win._toolbar._new_window_btn.isEnabled()


def test_dialog_offers_every_page_and_picks_the_last(qtbot) -> None:
    pages = [
        PageSummary(i, [((0, 0, 1, 1), f"Cam {i * 9 + j}") for j in range(9)]) for i in range(3)
    ]
    dlg = NewWindowDialog(pages, 3, 3)
    qtbot.addWidget(dlg)
    assert len(dlg._cards) == 3
    assert dlg.selected_page == 2
    qtbot.mouseClick(dlg._cards[0], Qt.MouseButton.LeftButton)
    assert dlg.selected_page == 0
    assert dlg._cards[1].accessibleName() == "Page 2, 9 cameras"


def test_moving_a_page_opens_a_window_with_its_cameras(win) -> None:
    _load(win, 18)
    before = {p.cam_id: p.slot for p in win._wall.placements()}

    window = win._open_detached_window(1)

    assert isinstance(window, DetachedWallWindow) and window.isVisible()
    assert window.camera_ids == _ids(9, 18)
    assert {p.cam_id: p.slot for p in window.wall.placements()} == {
        cam_id: before[cam_id] for cam_id in _ids(9, 18)
    }
    assert window.windowTitle() == "NeuroWatch — Window 2 · 9 cameras"
    # No desktop border: the window draws the app's own title strip.
    assert window.windowFlags() & Qt.WindowType.FramelessWindowHint
    assert window._chrome.isVisible()
    assert window._chrome._title.text() == "NeuroWatch — Window 2 · 9 cameras"
    assert [c.id for c in win._wall._page_cameras()] == _ids(0, 9)
    assert win._wall.page_count == 1
    assert not win._toolbar._new_window_btn.isEnabled()
    # Each camera is read by one window only, and all visible ones decode.
    assert set(win._wall._readers).isdisjoint(window.wall._readers)
    assert set(window.wall._readers) == set(_ids(9, 18))
    assert set(win._view_lease.cameras) == set(_ids(0, 18))


def test_closing_the_window_puts_cameras_back_where_they_were(win, qtbot) -> None:
    _load(win, 27)
    before = win._wall.placements()
    window = win._open_detached_window(1)
    assert window is not None
    assert _page_ids(win, 1) == _ids(18, 27)  # page 3 moved up meanwhile

    window.close()

    assert win._detached == []
    assert win._wall.placements() == before
    assert win._toolbar._new_window_btn.isEnabled()
    assert set(win._view_lease.cameras) == set(win._wall.desktop_demand())


def test_cameras_come_back_at_the_end_after_the_main_layout_changed(win, qtbot) -> None:
    _load(win, 27)
    window = win._open_detached_window(1)
    assert window is not None

    win._wall.set_tile_size("cam-0", 2, 2)  # main wall: 18 cameras, reflowed
    qtbot.waitUntil(lambda: win._positions_worker is None, timeout=2000)
    saved = [p for m, p in _FakeClient.calls if m == "camera.set_positions"][-1]
    parked = {e["id"]: e["wall_position"]["page"] for e in saved if e["id"] in _ids(9, 18)}
    assert set(parked.values()) == {3}  # after the main wall's three pages

    window.close()

    order = [p.cam_id for p in win._wall.placements()]
    assert order[-9:] == _ids(9, 18)
    # They first fill the free cells of the main wall's last page.
    assert len(win._wall._page_cameras()) == 6  # 2x2 tile + 5
    win._wall.set_page(2)
    assert len(win._wall._page_cameras()) == len(win._wall._slot_geometry) == 9


def test_several_windows_can_be_open(win) -> None:
    _load(win, 27)
    before = win._wall.placements()
    first = win._open_detached_window(2)
    second = win._open_detached_window(1)
    assert first is not None and second is not None
    assert (first.number, second.number) == (2, 3)
    assert first.camera_ids == _ids(18, 27) and second.camera_ids == _ids(9, 18)
    assert win._wall.page_count == 1 and not win._can_open_window()

    first.close()
    assert win._wall.page_count == 2
    third = win._open_detached_window(1)
    assert third is not None and third.number == 2  # numbers are reused

    second.close()
    third.close()
    assert win._wall.placements() == before


def test_status_and_recording_reach_tiles_in_other_windows(win) -> None:
    _load(win, 18)
    window = win._open_detached_window(1)
    assert window is not None

    win._on_poll_done({"cam-12": "offline"}, {}, {"cam-12": "recording"}, True)

    cell = window.wall._cell_for_cam_id("cam-12")
    assert cell is not None
    assert cell._status == "offline" and cell._recording_state == "recording"


def test_window_tiles_can_be_viewed_alone(win) -> None:
    _load(win, 18)
    window = win._open_detached_window(1)
    assert window is not None
    assert all(c.layout_editable for c in window.wall._cells if c._camera is not None)

    window.wall.cell_expand_requested.emit("cam-12")
    assert window.wall._solo_camera_id == "cam-12" and window.wall.capacity == 1
    assert window.desktop_demand() == ["cam-12"]
    QApplication.sendEvent(
        window, QKeyEvent(QEvent.Type.KeyPress, Qt.Key.Key_Escape, Qt.KeyboardModifier.NoModifier)
    )
    assert window.wall._solo_camera_id is None and window.wall.capacity == 9

    window.showMinimized()
    assert window.desktop_demand() == []


# ── Each window's own grid and layout ───────────────────────────────────


def test_tiles_move_and_resize_in_a_window_without_touching_the_main_layout(win) -> None:
    _load(win, 18)
    window = win._open_detached_window(1)
    assert window is not None
    _FakeClient.calls = []

    window.wall.set_tile_size("cam-9", 2, 2)  # first tile, as from its corner
    assert window.pages()[0]["cam-9"].row_span == 2
    assert window.page_count == 2  # three cameras flowed to a second page
    assert window.cycling

    window.wall.drop_camera("cam-17", 0)  # swap with the big tile
    first = window.pages()[0]
    assert (first["cam-17"].row_span, first["cam-17"].col_span) == (2, 2)
    assert "cam-9" in window.camera_ids

    # The main wall's saved layout is not the window's.
    assert not [m for m, _p in _FakeClient.calls if m == "camera.set_positions"]
    cam9 = next(c for c in win._cameras if c.id == "cam-9")
    assert cam9.tile_span == (1, 1)

    window.close()
    assert win._wall.page_count == 2
    assert _page_ids(win, 1) == _ids(9, 18)  # back where they were, as they were


def test_a_new_window_can_have_its_own_grid(win) -> None:
    _load(win, 18)
    window = win._open_detached_window(1, grid=(2, 2))
    assert window is not None
    assert window.grid == (2, 2) and window.wall.capacity == 4
    assert window.page_count == 3  # nine cameras at 2×2
    assert window._controls.grid.text() == "⊞ 2×2"
    assert window.cycling
    assert win._wall.capacity == 9  # the main wall keeps its grid


def test_the_grid_menu_relays_the_window_out_keeping_what_is_on_screen(win, qtbot) -> None:
    _load(win, 18)
    window = win._open_detached_window(1, grid=(2, 2))
    assert window is not None
    window.go_to_page(2)
    qtbot.waitUntil(lambda: window.page == 2, timeout=2000)
    on_screen = window.page_camera_ids(2)

    three = next(a for a in window._controls.grid_menu.actions() if a.data() == (3, 3))
    three.trigger()

    assert window.grid == (3, 3) and window.page_count == 1
    assert set(on_screen) <= set(window.page_camera_ids(window.page))
    assert three.isChecked() and window._controls.grid.text() == "⊞ 3×3"
    assert not window.cycling  # one page: nothing to cycle
    assert not win._autoscroll_timer.isActive()


def test_a_window_offers_square_grids_only_and_squares_an_older_shape(win) -> None:
    """2×2 … 8×8 (and 1×1); no 8×4, 3×2 or Custom…. A window saved with
    another shape reopens at the square that holds as many cameras."""
    _load(win, 18)
    window = win._open_detached_window(1, grid=(4, 8))
    assert window is not None
    assert window.grid == (6, 6)
    labels = [a.text() for a in window._controls.grid_menu.actions() if not a.isSeparator()]
    assert labels == [f"{n}×{n}" for n in range(1, 9)]
    window.set_grid(2, 3)
    assert window.grid == (3, 3)


def test_the_main_window_takes_its_extra_windows_into_fullscreen_and_back(win) -> None:
    _load(win, 27)
    normal = win._open_detached_window(2)
    maximized = win._open_detached_window(1)
    assert normal is not None and maximized is not None
    maximized.showMaximized()

    win._toggle_fullscreen()

    assert win.isFullScreen()
    assert normal.isFullScreen() and maximized.isFullScreen()

    win._toggle_fullscreen()

    assert not win.isFullScreen()
    assert not normal.isFullScreen() and not normal.isMaximized()
    assert maximized.isMaximized() and not maximized.isFullScreen()


def test_a_window_already_fullscreen_or_left_by_hand_is_not_changed_back(win) -> None:
    _load(win, 27)
    own = win._open_detached_window(2)
    taken = win._open_detached_window(1)
    assert own is not None and taken is not None
    own.showFullScreen()  # fullscreen on its own before the main window

    win._toggle_fullscreen()
    assert taken.isFullScreen()
    taken.showMaximized()  # the user takes it out meanwhile
    win._toggle_fullscreen()  # F11 / the title bar's restore

    assert own.isFullScreen()  # it was fullscreen by itself: it stays
    assert taken.isMaximized() and not taken.isFullScreen()


def test_a_camera_shown_alone_fills_only_the_main_screen(win) -> None:
    _load(win, 18)
    window = win._open_detached_window(1)
    assert window is not None

    win._on_expand_cell("cam-0")  # double-click: one camera, fullscreen

    assert win.isFullScreen()
    assert not window.isFullScreen()


def test_pages_added_later_flow_into_the_windows_grid(win) -> None:
    _load(win, 27)
    window = win._open_detached_window(2, grid=(4, 4))
    assert window is not None and window.page_count == 1  # 9 of 16 cells
    assert win._move_page_to_window(1, window)
    assert window.page_count == 2
    assert window.page_camera_ids(0)[-7:] == _ids(9, 16)  # free cells filled first
    assert window.page_camera_ids(1) == _ids(16, 18)


def test_the_page_clock_skips_a_window_while_a_tile_is_dragged(win) -> None:
    window = _two_page_window(win)
    window.wall._layout_drag = object()  # type: ignore[assignment]
    window.advance()
    assert window.page == 1
    window.wall._layout_drag = None


def test_dialog_picks_the_new_windows_grid(qtbot) -> None:
    tiles = [((r, c, 1, 1), "Cam") for r in range(3) for c in range(3)]
    pages = [PageSummary(0, tiles), PageSummary(1, tiles)]
    dlg = NewWindowDialog(pages, 3, 3, windows=[WindowSummary(2, 1, 9)])
    qtbot.addWidget(dlg)
    dlg.show()
    assert dlg.selected_grid == (3, 3)  # the main grid by default
    assert dlg._grid_hint.text() == "Page 2: 9 cameras on 1 page at 3×3."
    two = next(b for b in dlg._grids.buttons() if b.text() == "2×2")
    two.click()
    assert dlg.selected_grid == (2, 2)
    assert dlg._grid_hint.text() == (
        "Page 2: 9 cameras on 3 pages at 2×2 — the window cycles through them."
    )
    dlg._destination_cards[1].click()  # an open window keeps its own grid
    assert not dlg._grid_box.isVisible()
    dlg._destination_cards[0].click()
    assert dlg._grid_box.isVisible()

    # Square grids only: 1×1 to 8×8; an older main grid starts at its square.
    assert [b.text() for b in dlg._grids.buttons()] == [f"{n}×{n}" for n in range(1, 9)]
    older = NewWindowDialog(pages, 2, 5)
    qtbot.addWidget(older)
    assert older.selected_grid == (4, 4)


def test_new_window_opens_with_the_grid_chosen_in_the_dialog(win, monkeypatch) -> None:
    _load(win, 18)

    def accept(dlg: NewWindowDialog) -> int:
        next(b for b in dlg._grids.buttons() if b.text() == "2×2").click()
        return NewWindowDialog.DialogCode.Accepted

    monkeypatch.setattr(NewWindowDialog, "exec", accept)
    win._on_new_window()
    assert len(win._detached) == 1
    assert win._detached[0].grid == (2, 2)


def test_edits_reach_the_window_and_an_empty_window_closes(win, qtbot) -> None:
    _load(win, 10)
    window = win._open_detached_window(1)
    assert window is not None and window.camera_ids == ["cam-9"]

    win._cameras[9].name = "Gate"
    win._refresh_all()
    assert window.wall._cell_for_cam_id("cam-9")._camera.name == "Gate"  # type: ignore[union-attr]

    win._cameras = win._cameras[:9]  # cam-9 removed
    win._refresh_all()
    qtbot.waitUntil(lambda: not win._detached, timeout=2000)
    assert [c.id for c in win._wall._page_cameras()] == _ids(0, 9)


def test_closing_the_main_window_closes_the_others(win) -> None:
    _load(win, 18)
    window = win._open_detached_window(1)
    assert window is not None
    win.shutdown()
    assert not window.isVisible() and win._detached == []


def test_settings_and_new_window_dialogs_have_no_desktop_border(qtbot) -> None:
    pages = [PageSummary(i, [((0, 0, 1, 1), "Cam")]) for i in range(2)]
    headings = {SettingsDialog: "Settings", NewWindowDialog: "Move a page to a new window"}
    for dlg in (SettingsDialog({}), NewWindowDialog(pages, 1, 1)):
        qtbot.addWidget(dlg)
        assert dlg.windowFlags() & Qt.WindowType.FramelessWindowHint
        bar = dlg.findChild(ChromeTitleBar)
        # The header carries the heading; the body does not repeat it.
        assert bar is not None and bar._title.text() == headings[type(dlg)]
        assert not [w for w in dlg.findChildren(QLabel) if w.objectName() == "dialogTitle"]
        close = next(b for b in bar.findChildren(QPushButton) if b.property("role") == "close")
        dlg.show()
        qtbot.mouseClick(close, Qt.MouseButton.LeftButton)
        assert not dlg.isVisible()


def test_window_resizes_from_its_edges_and_drops_grips_when_maximized(win) -> None:
    _load(win, 18)
    window = win._open_detached_window(1)
    assert window is not None
    window.resize(800, 500)
    resizer = window._resizer
    assert resizer.edges_at(QPoint(1, 250)) == Qt.Edge.LeftEdge
    assert resizer.edges_at(QPoint(799, 499)) == Qt.Edge.RightEdge | Qt.Edge.BottomEdge
    assert resizer.edges_at(QPoint(400, 250)) == Qt.Edge(0)
    assert window._layout.contentsMargins().left() == GRIP_WIDTH

    window.showMaximized()
    assert window._layout.contentsMargins().left() == 0
    assert resizer.edges_at(QPoint(1, 250)) == Qt.Edge(0)
    window.showFullScreen()
    assert not window._chrome.isVisible()


def test_tiles_keep_their_picture_and_reader_when_moving_between_windows(win) -> None:
    _load(win, 18)
    frame = bytes(2 * 2 * 3)
    win._wall._on_frame_ready("cam-12", frame, 2, 2, "rgb")  # seen earlier
    reader = win._wall._readers["cam-12"]
    panel_rebuilds: list[int] = []
    win._camera_panel.set_cameras = lambda cams: panel_rebuilds.append(len(cams))  # type: ignore[method-assign]

    window = win._open_detached_window(1)
    assert window is not None
    assert window.wall._readers["cam-12"] is reader  # not stopped and restarted
    cell = window.wall._cell_for_cam_id("cam-12")
    assert cell is not None and cell._pixmap is not None  # a picture at once
    assert cell._refreshing  # until its next frame arrives
    window.wall._on_frame_ready("cam-12", frame, 2, 2, "rgb")
    assert "cam-12" in window.wall._last_frame_by_id

    window.close()
    assert win._wall._readers["cam-12"] is reader
    assert "cam-12" in win._wall._last_frame_by_id
    assert panel_rebuilds == []  # moving cameras leaves the sidebar alone


# ── Several pages in one window ─────────────────────────────────────────


def _two_page_window(win: MainWindow) -> DetachedWallWindow:
    """Your example: 3 pages; page 2 to a new window, then the page left
    after page 1 (the former page 3) into that same window."""
    _load(win, 27)
    window = win._open_detached_window(1)
    assert window is not None
    assert win._toolbar._new_window_btn.isEnabled()  # main still has 2 pages
    assert win._move_page_to_window(1, window)
    return window


def test_a_remaining_page_can_join_an_open_window(win) -> None:
    window = _two_page_window(win)

    assert window.page_count == 2
    assert window.page_camera_ids(0) == _ids(9, 18)
    assert window.page_camera_ids(1) == _ids(18, 27)
    assert window.page == 1  # shows the page it just got
    assert [c.id for c in window.wall._page_cameras()] == _ids(18, 27)
    assert win._wall.page_count == 1 and [c.id for c in win._wall._page_cameras()] == _ids(0, 9)
    assert not win._toolbar._new_window_btn.isEnabled()
    assert not window._controls.add_page.isEnabled()  # main keeps its last page
    # Pages stay whole, and only the page on screen is decoded.
    assert window.wall.page_count == 2
    assert window.desktop_demand() == sorted(_ids(18, 27))
    assert set(win._view_lease.cameras) == set(_ids(0, 9)) | set(_ids(18, 27))
    assert window.windowTitle() == "NeuroWatch — Window 2 · 18 cameras"


def test_a_window_with_two_pages_cycles_on_the_shared_page_clock(win, qtbot) -> None:
    window = _two_page_window(win)
    window.resize(1000, 600)  # room for the labels in full
    controls = window._controls
    assert window.cycling and controls._paging.isVisible()
    assert controls.indicator.text() == "Page 2 / 2"
    assert controls.cycle.text() == "⏸ 10 s"
    assert not hasattr(window, "_progress")  # no loading bar under the strip
    # The main window's clock runs for it even with auto-scroll off there.
    assert not win._main_autoscroll_on()
    assert win._autoscroll_timer.isActive() and win._autoscroll_timer.interval() == 10_000

    main_page = win._wall.page
    win._on_page_clock()  # one tick
    qtbot.waitUntil(lambda: window.page == 0, timeout=2000)
    assert controls.indicator.text() == "Page 1 / 2"
    assert win._wall.page == main_page  # main auto-scroll is off


def test_every_window_changes_pages_together_at_one_interval(win, qtbot) -> None:
    _load(win, 45)  # 5 pages: two windows of two pages each, main keeps one
    first = win._open_detached_window(4)
    second = win._open_detached_window(3)
    assert first is not None and second is not None
    assert win._move_page_to_window(2, first) and win._move_page_to_window(1, second)
    assert first.page == 1 and second.page == 1
    for window in (first, second):
        window.resize(1000, 600)  # room for the labels in full

    win._on_page_clock()
    qtbot.waitUntil(lambda: first.page == 0 and second.page == 0, timeout=2000)

    # An interval picked in one window applies to every window.
    thirty = next(a for a in second._controls.interval_menu.actions() if a.data() == 30)
    thirty.trigger()
    assert first._controls.cycle.text() == second._controls.cycle.text() == "⏸ 30 s"
    assert win._autoscroll_timer.interval() == 30_000
    assert win._toolbar._autoscroll_spin.value() == 30  # shown, not switched on
    assert not win._main_autoscroll_on()

    # Pausing is per window: the clock moves only the other one.
    first._controls.cycle.click()
    assert not first.cycling and second.cycling
    win._on_page_clock()
    qtbot.waitUntil(lambda: second.page == 1, timeout=2000)
    assert first.page == 0


def test_windows_follow_the_main_auto_scroll_interval_and_back(win) -> None:
    window = _two_page_window(win)
    window.resize(1000, 600)  # room for the labels in full
    win._toolbar.set_auto_scroll(15)
    win._on_auto_scroll_changed(15)
    assert window._controls.cycle.text() == "⏸ 15 s"
    assert win._autoscroll_timer.interval() == 15_000

    sixty = next(a for a in window._controls.interval_menu.actions() if a.data() == 60)
    sixty.trigger()
    assert win._config["wall"]["page_interval_sec"] == 60
    assert win._toolbar._autoscroll_btn.isChecked()
    assert win._toolbar._autoscroll_spin.value() == 60
    assert win._autoscroll_timer.interval() == 60_000


def test_a_page_picked_by_hand_restarts_the_clock_for_everyone(win, qtbot) -> None:
    window = _two_page_window(win)
    win._autoscroll_timer.start(10_000)
    qtbot.wait(300)
    window._controls.next.click()
    qtbot.waitUntil(lambda: window.page == 0, timeout=2000)
    assert win._autoscroll_timer.remainingTime() > 9_500

    QApplication.sendEvent(
        window,
        QKeyEvent(QEvent.Type.KeyPress, Qt.Key.Key_PageDown, Qt.KeyboardModifier.NoModifier),
    )
    qtbot.waitUntil(lambda: window.page == 1, timeout=2000)


def test_the_clock_stops_when_nothing_changes_pages(win) -> None:
    window = _two_page_window(win)
    window.resize(1000, 600)  # room for the labels in full
    assert win._autoscroll_timer.isActive()
    window._controls.cycle.click()  # paused
    assert window._controls.cycle.text() == "⏵ 10 s"
    assert not win._autoscroll_timer.isActive()
    window._controls.cycle.click()
    assert win._autoscroll_timer.isActive()
    window._controls.return_page.click()  # one page left: nothing to cycle
    assert not win._autoscroll_timer.isActive()


def test_single_view_pauses_cycling_and_keeps_the_page(win, qtbot) -> None:
    window = _two_page_window(win)
    window.wall.cell_expand_requested.emit("cam-20")
    assert not window.cycling
    assert not window._controls.next.isEnabled()
    QApplication.sendEvent(
        window, QKeyEvent(QEvent.Type.KeyPress, Qt.Key.Key_Escape, Qt.KeyboardModifier.NoModifier)
    )
    assert window.cycling and window.page == 1


def test_return_page_gives_back_just_the_page_on_screen(win) -> None:
    window = _two_page_window(win)
    assert window.page == 1

    window._controls.return_page.click()

    assert window.page_count == 1 and window.camera_ids == _ids(9, 18)
    assert not window.cycling and not window._controls._paging.isVisible()
    assert win._wall.page_count == 2
    assert set(_page_ids(win, 1)) == set(_ids(18, 27))
    assert win._toolbar._new_window_btn.isEnabled()


def test_closing_a_two_page_window_restores_the_main_wall(win) -> None:
    _load(win, 27)
    before = win._wall.placements()
    window = win._open_detached_window(1)
    assert window is not None and win._move_page_to_window(1, window)
    window.close()
    assert win._wall.placements() == before


def test_plus_page_offers_the_main_pages_for_that_window(win, monkeypatch) -> None:
    _load(win, 27)
    window = win._open_detached_window(2)
    assert window is not None
    seen: dict[str, object] = {}

    def accept(dlg: NewWindowDialog) -> int:
        seen["window"] = dlg.selected_window
        seen["ok"] = dlg._buttons.button(dlg._buttons.StandardButton.Ok).text()
        return NewWindowDialog.DialogCode.Accepted

    monkeypatch.setattr(NewWindowDialog, "exec", accept)
    window._controls.add_page.click()

    assert seen == {"window": 2, "ok": "Add to Window 2"}
    assert window.page_count == 2  # the main wall's last page joined it
    assert window.page_camera_ids(1) == _ids(9, 18)


def test_dialog_offers_open_windows_only_when_there_are_some(qtbot) -> None:
    pages = [PageSummary(i, [((0, 0, 1, 1), "Cam")]) for i in range(2)]
    plain = NewWindowDialog(pages, 1, 1)
    qtbot.addWidget(plain)
    assert plain._destination_cards == [] and plain.selected_window is None
    assert plain._buttons.button(plain._buttons.StandardButton.Ok).text() == "Open Window"

    windows = [WindowSummary(2, 1, 9), WindowSummary(3, 2, 18)]
    dlg = NewWindowDialog(pages, 1, 1, windows=windows)
    qtbot.addWidget(dlg)
    assert [c.text() for c in dlg._destination_cards] == ["New window", "Window 2", "Window 3"]
    assert dlg.selected_window is None  # a new window unless one is chosen
    dlg._destination_cards[2].click()
    assert dlg.selected_window == 3
    assert dlg._buttons.button(dlg._buttons.StandardButton.Ok).text() == "Add to Window 3"
    assert "2 pages · 18 cameras" in dlg._destination_cards[2].accessibleName()

    preset = NewWindowDialog(pages, 1, 1, windows=windows, destination=2)
    qtbot.addWidget(preset)
    assert preset.selected_window == 2


def test_main_layout_edit_parks_every_window_page_after_the_main_pages(win, qtbot) -> None:
    window = _two_page_window(win)
    _FakeClient.calls = []
    win._wall.set_tile_size("cam-0", 2, 2)  # main: 9 cameras on 2 pages now
    qtbot.waitUntil(lambda: win._positions_worker is None, timeout=2000)
    saved = {
        e["id"]: e["wall_position"]["page"]
        for e in [p for m, p in _FakeClient.calls if m == "camera.set_positions"][-1]
    }
    assert {saved[c] for c in _ids(9, 18)} == {2}
    assert {saved[c] for c in _ids(18, 27)} == {3}
    assert window.page_count == 2


def test_empty_slots_in_a_window_invite_a_tile_not_a_new_camera(win, monkeypatch) -> None:
    _load(win, 12)
    window = win._open_detached_window(1)  # 3 cameras on a 3×3 window
    assert window is not None
    empty = next(c for c in window.wall._cells if c._camera is None and c.isVisible())
    assert empty._empty_hint == "Drag a tile here"
    opened: list[bool] = []
    monkeypatch.setattr(win, "_on_add_camera", lambda: opened.append(True))
    empty.add_camera_requested.emit()
    assert opened == []  # cameras are added in the main window
    assert win._wall._cells[0]._empty_hint == "Click to Add Camera"


def _no_worker_saves(window, monkeypatch) -> list[dict]:
    class _NoWorker:
        finished = type("Signal", (), {"connect": staticmethod(lambda _slot: None)})

        def start(self) -> None:
            pass

        def deleteLater(self) -> None:  # noqa: N802
            pass

    saved: list[dict] = []
    monkeypatch.setattr(
        "neurowatch.main._IpcCallWorker",
        lambda _method, params, _endpoint: saved.append(params) or _NoWorker(),
    )
    return saved


def _counting(count: str = "5"):
    from neurowatch.models.analytics import CameraPlugin, Figure

    return CameraPlugin(
        "counter",
        "Counting",
        "running",
        wall_layers=frozenset({"lines"}),
        figures=(Figure("Cars", count, "car", "series1"), Figure("Total", count, "total")),
    )


def _named_area(camera: str):
    import time

    from neurowatch.models.analytics import Drawing

    area = {"type": "polygon", "points": [[0, 0], [1, 0], [1, 1]], "label": "Lane 1"}
    return Drawing(camera, "counter", "lines", (area,), time.monotonic() + 60)


def _click(cell, name: str, qtbot) -> None:
    from PySide6.QtCore import Qt

    qtbot.mouseClick(cell, Qt.MouseButton.LeftButton, pos=cell._top_control_rects()[name].center())


def test_the_toolbar_has_no_plugin_buttons(win) -> None:
    assert not hasattr(win._toolbar, "_drawings_btn")
    assert not hasattr(win._toolbar, "_counts_btn")


def test_only_a_tile_with_a_plugin_has_the_buttons_and_they_work_on_that_camera(
    win, monkeypatch, qtbot
) -> None:
    window = win
    window._cameras = [
        CameraConfig(id=i, name=i.title(), url="rtsp://x") for i in ("door", "gate", "yard")
    ]
    window._refresh_all()
    saved = _no_worker_saves(window, monkeypatch)
    window._on_analytics_cameras({"door": [_counting("5")], "gate": [_counting("7")]})
    window._on_analytics_drawings({"door": [_named_area("door")], "gate": [_named_area("gate")]})
    door = window._wall._cell_for_cam_id("door")
    gate = window._wall._cell_for_cam_id("gate")
    yard = window._wall._cell_for_cam_id("yard")

    assert {"drawings", "counts"} <= set(door._top_control_rects())
    assert not {"drawings", "counts"} & set(yard._top_control_rects()), "no plugin, no buttons"
    assert yard._plugin_info is None
    assert (door._plugin_drawings, door._plugin_counts) == (True, False), "the defaults"
    assert door._plugin_info.summary() == [], "counts off until asked for"
    assert door._plugin_info.key() == ["Cars", "Lane 1"], "what the colours mean"
    assert door.drawings

    # Counts on one tile: that camera only.
    _click(door, "counts", qtbot)
    assert saved[-1] == {"ui": {"tile_plugins": {"door": {"drawings": True, "counts": True}}}}, (
        "kept per camera"
    )
    assert door._plugin_counts is True
    assert door._plugin_info.summary() == [("Cars", "5"), ("Total", "5")]
    assert door._plugin_info.key() == ["Lane 1"], "the cars' cell shows their colour"
    assert gate._plugin_counts is False and gate._plugin_info.summary() == []

    # Drawings off on one tile: that camera only, its key and held pictures too.
    _click(door, "drawings", qtbot)
    assert saved[-1]["ui"]["tile_plugins"]["door"] == {"drawings": False, "counts": True}
    assert door._plugin_drawings is False
    assert door.drawings == [], "nothing over this video"
    assert gate.drawings, "the other camera keeps its drawings"
    assert "door" in window._wall._plain_ids, "plain live video, no pictures held"
    assert "gate" not in window._wall._plain_ids
    assert door._plugin_info.key() == []
    assert door._plugin_info.summary() == [("Cars", "5"), ("Total", "5")], "counts are separate"
    assert "drawings" in door._top_control_rects(), "still there, to turn them back on"

    # New results do not bring them back.
    window._on_analytics_drawings({"door": [_named_area("door")], "gate": [_named_area("gate")]})
    assert door.drawings == []

    # A click on a button is only that: it does not select or open the tile.
    from PySide6.QtCore import Qt

    opened: list[str] = []
    door.expand_requested.connect(opened.append)
    door.single_click_requested.connect(opened.append)
    _click(door, "drawings", qtbot)
    qtbot.mouseDClick(
        door, Qt.MouseButton.LeftButton, pos=door._top_control_rects()["counts"].center()
    )
    assert opened == []
    assert door._plugin_drawings is True and door.drawings

    # Back on, and the same after a restart: it comes from the config.
    window._config["ui"]["tile_plugins"]["door"] = {"drawings": True, "counts": False}
    window._apply_settings()
    assert (door._plugin_drawings, door._plugin_counts) == (True, False)


def test_only_a_plugin_that_will_draw_and_is_starting_is_waited_for(win, monkeypatch) -> None:
    import dataclasses

    from neurowatch.models.analytics import Layer

    window = win
    window._cameras = [CameraConfig(id="door", name="Door", url="rtsp://x")]
    window._refresh_all()
    _no_worker_saves(window, monkeypatch)
    starting = dataclasses.replace(_counting(), state="starting")
    window._on_analytics_cameras({"door": [starting]})
    assert window._wall._awaited_ids == {"door"}
    window._on_analytics_cameras({"door": [dataclasses.replace(starting, state="running")]})
    assert window._wall._awaited_ids == set(), "running: what it draws, it has drawn"
    layer = Layer("lines", "Lines")
    chose_none = dataclasses.replace(starting, wall_layers=frozenset(), layers=(layer,))
    window._on_analytics_cameras({"door": [chose_none]})
    assert window._wall._awaited_ids == set(), "nothing chosen for the wall: nothing to wait for"
    offline = dataclasses.replace(starting, state="offline", wall_layers=frozenset())
    window._on_analytics_cameras({"door": [offline]})
    assert window._wall._awaited_ids == set(), (
        "not connected, even just after the app opens: video never waits for it"
    )
    window._on_analytics_cameras({"door": [starting]})
    window._toggle_tile_drawings("door")
    assert window._wall._awaited_ids == set(), "its drawings are off on this tile"


def test_a_tile_does_not_wait_for_a_plugin_outside_its_times(win, monkeypatch) -> None:
    """A plugin paused by its camera's schedule draws nothing for hours: its
    tile plays at once instead of holding its video back."""
    import dataclasses

    window = win
    window._cameras = [CameraConfig(id="door", name="Door", url="rtsp://x")]
    window._refresh_all()
    _no_worker_saves(window, monkeypatch)
    paused = dataclasses.replace(_counting(), state="settling")
    window._on_analytics_cameras({"door": [paused]})
    assert window._wall._awaited_ids == set()
    window._on_analytics_cameras({"door": [dataclasses.replace(paused, state="waiting")]})
    assert window._wall._awaited_ids == {"door"}


def test_a_tile_has_its_buttons_in_its_menu_too(win, monkeypatch) -> None:
    window = win
    window._cameras = [CameraConfig(id="door", name="Door", url="rtsp://x")]
    window._refresh_all()
    _no_worker_saves(window, monkeypatch)
    window._on_analytics_cameras({"door": [_counting()]})
    door = window._wall._cell_for_cam_id("door")
    menu = door._build_context_menu()
    items = {a.text(): a for a in menu.actions()}
    assert items["Show Plugin Drawings"].isChecked()
    assert not items["Show Plugin Counts"].isChecked()
    items["Show Plugin Counts"].trigger()
    assert door._plugin_counts is True
    menu.deleteLater()


def test_a_plugin_that_reports_no_numbers_has_no_counts_button(win, monkeypatch) -> None:
    from neurowatch.models.analytics import CameraPlugin

    window = win
    window._cameras = [CameraConfig(id="door", name="Door", url="rtsp://x")]
    window._refresh_all()
    _no_worker_saves(window, monkeypatch)
    window._on_analytics_cameras({"door": [CameraPlugin("motion", "Motion", "running")]})
    door = window._wall._cell_for_cam_id("door")
    assert "drawings" in door._top_control_rects()
    assert "counts" not in door._top_control_rects()


def test_settings_turning_drawings_off_for_the_wall_removes_the_tiles_button(
    win, monkeypatch
) -> None:
    window = win
    window._cameras = [CameraConfig(id="door", name="Door", url="rtsp://x")]
    window._refresh_all()
    _no_worker_saves(window, monkeypatch)
    window._on_analytics_cameras({"door": [_counting()]})
    door = window._wall._cell_for_cam_id("door")
    window._config.setdefault("ui", {})["wall_drawings"] = "off"
    window._apply_tile_choices()
    assert "drawings" not in door._top_control_rects(), "a button that could do nothing"
    assert "counts" in door._top_control_rects(), "counts do not depend on it"
    window._config["ui"]["wall_drawings"] = "chosen"
    window._apply_tile_choices()
    assert "drawings" in door._top_control_rects()


def test_the_tile_label_setting_reaches_this_window_and_every_other(win) -> None:
    window = win
    window._config.setdefault("ui", {})["show_tile_info"] = False
    _load(window, 10)
    assert window._open_detached_window(1) is not None  # opened while it is off
    assert len(window._walls()) == 2
    window._apply_settings()
    assert all(not cell._info_shown for wall in window._walls() for cell in wall._cells)
    window._config["ui"]["show_tile_info"] = True
    window._apply_settings()
    assert all(cell._info_shown for wall in window._walls() for cell in wall._cells)


def test_settings_restyle_the_window_only_when_the_theme_changes(win, qtbot, monkeypatch) -> None:
    """Setting the window's style sheet again, though the same, restyled every
    widget in it: the video stopped for 1.1 s with 64 cameras."""
    from PySide6.QtWidgets import QWidget

    from neurowatch.theme import apply_app_theme

    window = win
    _load(window, 10)
    assert window._open_detached_window(1) is not None
    window.show()
    window._content_stack.setCurrentWidget(window._playback_view)
    root = window.centralWidget()
    applied: list[str] = []
    real = root.setStyleSheet
    monkeypatch.setattr(root, "setStyleSheet", lambda sheet: (applied.append(sheet), real(sheet)))

    def colours() -> dict[QWidget, tuple[str, ...]]:
        """Of every widget in this window and the extra one, Playback too."""
        roles = (QPalette.ColorRole.Window, QPalette.ColorRole.WindowText, QPalette.ColorRole.Text)
        return {
            widget: tuple(widget.palette().color(role).name() for role in roles)
            for top in (window, *window._detached)
            for widget in (top, *top.findChildren(QWidget))
        }

    def use(theme: str) -> None:
        window._config.setdefault("ui", {})["theme"] = theme
        window._apply_settings()

    try:
        use("dark")
        applied.clear()
        window._config["site_name"] = "Other name"
        use("dark")
        assert applied == [], "nothing to restyle"
        shown = {}
        for count, theme in enumerate(("light", "dark"), start=1):
            use(theme)
            use(theme)  # saving Settings applies them twice
            assert len(applied) == count
            shown[theme] = colours()
            # The same as styled from scratch: nothing kept an old colour.
            sheet = root.styleSheet()
            real("")
            real(sheet)
            assert colours() == shown[theme]
        assert shown["light"][root] != shown["dark"][root]
    finally:
        apply_app_theme(QApplication.instance(), "dark")


def test_counts_stay_on_their_own_tile_and_the_plugins_page_shares_the_choice(
    win, monkeypatch
) -> None:
    window = win
    window._cameras = [CameraConfig(id=i, name=i.title(), url="rtsp://x") for i in ("door", "gate")]
    window._refresh_all()
    saved = _no_worker_saves(window, monkeypatch)
    window._on_analytics_cameras({"door": [_counting("5")], "gate": [_counting("7")]})
    door = window._wall._cell_for_cam_id("door")
    gate = window._wall._cell_for_cam_id("gate")

    window._toggle_tile_counts("door")
    window._toggle_tile_counts("gate")
    assert door._plugin_info.summary() == [("Cars", "5"), ("Total", "5")], "its own"
    assert gate._plugin_info.summary() == [("Cars", "7"), ("Total", "7")], "not added up"

    window._on_camera_selected("gate")
    assert door._plugin_info.summary() == [("Cars", "5"), ("Total", "5")], (
        "selecting a tile moves nothing"
    )
    window._set_compact(True)
    assert door._plugin_info.summary() == [("Cars", "5"), ("Total", "5")], (
        "over the video in the compact view too"
    )
    window._set_compact(False)

    # The Plugins page's Show counts is that camera's same choice, both ways.
    view = window._plugins_view
    view._selection = ("counter", "door")
    view.refresh_counts_choice()
    assert view.figures_shown.isChecked()
    window._toggle_tile_counts("door")
    assert not view.figures_shown.isChecked()
    window._set_selected_camera_counts(True)
    assert door._plugin_counts is True
    assert saved[-1]["ui"]["tile_plugins"]["door"]["counts"] is True


def test_an_older_show_counts_choice_is_the_default_for_cameras_without_their_own() -> None:
    from neurowatch.models.analytics import tile_choice

    assert tile_choice({}, "door") == (True, False)
    assert tile_choice({"show_counts": True}, "door") == (True, True)
    ui = {"show_counts": True, "tile_plugins": {"door": {"drawings": False, "counts": False}}}
    assert tile_choice(ui, "door") == (False, False)
    assert tile_choice(ui, "gate") == (True, True)
    assert tile_choice({"tile_plugins": "nonsense"}, "door") == (True, False)


def test_the_wall_gets_every_layer_as_its_clock_and_paints_only_the_chosen_ones(win) -> None:
    """Regression (2026-11-22): the wall was given only the chosen layers, so a
    quiet scene with only Motion's boxes chosen had no picture clock."""
    import time

    from neurowatch.models.analytics import CameraPlugin, Drawing

    _load(win, 1)
    plugin = CameraPlugin("motion", "Motion", "running", wall_layers=frozenset({"detections"}))
    win._on_analytics_cameras({"cam-0": [plugin]})
    until = time.monotonic() + 60
    named = {"frame": 7, "time_us": 700_000, "observed_us": 701_000}
    boxes = Drawing("cam-0", "motion", "detections", (), until, **named)
    debug = Drawing("cam-0", "motion", "debug", ({"type": "text", "lines": ["x"]},), until, **named)
    win._on_analytics_drawings({"cam-0": [boxes, debug]})
    wall = win._wall
    assert [d.layer for d in wall._drawings_by_id["cam-0"]] == ["detections"], "only chosen painted"
    assert {d.layer for d in wall._clock_by_id["cam-0"]} == {"detections", "debug"}, (
        "every layer, hidden and empty ones included, is the picture clock"
    )


# ── One camera moving between windows ───────────────────────────────────


def _positions_saves() -> list[list[dict]]:
    return [p for m, p in _FakeClient.calls if m == "camera.set_positions"]


def test_a_window_camera_dropped_on_a_main_tile_swaps_the_two(win, qtbot) -> None:
    _load(win, 18)
    window = win._open_detached_window(1)
    assert window is not None
    reader12, reader0 = window.wall._readers["cam-12"], win._wall._readers["cam-0"]
    at12 = window.pages()[0]["cam-12"]
    _FakeClient.calls = []

    win._wall.drop_camera("cam-12", 0)  # dropped from Window 2 onto Cam 0's tile

    assert win._holder_of("cam-12") is None and win._holder_of("cam-0") is window
    assert _page_ids(win, 0)[0] == "cam-12"
    assert window.pages()[0]["cam-0"] == at12  # into Cam 12's place there
    assert "cam-12" not in window.camera_ids and "cam-0" not in _page_ids(win, 0)
    # Each picture and reader goes along; each camera is read once.
    assert win._wall._readers["cam-12"] is reader12
    assert window.wall._readers["cam-0"] is reader0
    assert set(win._wall._readers).isdisjoint(window.wall._readers)
    # The main wall's layout changed: saved, Cam 12 where Cam 0 was.
    qtbot.waitUntil(lambda: win._positions_worker is None, timeout=2000)
    saved = {e["id"]: e["wall_position"] for e in _positions_saves()[-1]}
    assert (saved["cam-12"]["page"], saved["cam-12"]["row"], saved["cam-12"]["col"]) == (0, 0, 0)


def test_a_main_camera_dropped_on_an_empty_window_slot_comes_back_on_close(win) -> None:
    _load(win, 12)
    before = win._wall.placements()
    window = win._open_detached_window(1)  # cam-9..11 on a 3×3 window
    assert window is not None
    _FakeClient.calls = []

    window.wall.drop_camera("cam-4", 5)  # a free cell: tiles pack without gaps

    assert win._holder_of("cam-4") is window
    assert window.camera_ids == ["cam-9", "cam-10", "cam-11", "cam-4"]
    assert "cam-4" not in [p.cam_id for p in win._wall.placements()]
    assert _positions_saves() == []  # it only left: its saved place stays

    window.close()
    assert win._wall.placements() == before


def test_move_to_offers_the_other_windows_and_moves_a_tile_to_the_first_free_cell(
    win, qtbot
) -> None:
    _load(win, 27)
    second = win._open_detached_window(2)
    third = win._open_detached_window(1)
    assert second is not None and third is not None
    assert win._wall._cells[0]._move_targets == [("window-2", "Window 2"), ("window-3", "Window 3")]
    assert second.wall._cells[0]._move_targets == [
        ("main", "Main Window"),
        ("window-3", "Window 3"),
    ]
    cell = second.wall._cell_for_cam_id("cam-20")
    assert cell is not None
    menu = cell._build_context_menu()
    move = next(m for m in menu.findChildren(QMenu) if m.title() == "Move to")
    assert [a.text() for a in move.actions()] == ["Main Window", "Window 3"]
    _FakeClient.calls = []

    move.actions()[1].trigger()

    assert win._holder_of("cam-20") is third
    assert third.camera_ids[-1] == "cam-20" and third.page_count == 2  # its page was full
    assert third.wall.page == 1  # shown where it landed
    assert "cam-20" not in second.camera_ids
    assert _positions_saves() == []  # windows' layouts are their own

    third.close()
    second.close()
    assert win._wall.placements()[0].cam_id == "cam-0"
    assert win._wall._cells[0]._move_targets == []


def test_a_window_whose_last_camera_leaves_closes(win, qtbot) -> None:
    _load(win, 10)
    window = win._open_detached_window(1)
    assert window is not None and window.camera_ids == ["cam-9"]

    win._on_cell_move_requested("cam-9", "main")

    qtbot.waitUntil(lambda: win._detached == [], timeout=2000)
    assert "cam-9" in [p.cam_id for p in win._wall.placements()]


def test_the_main_window_keeps_one_camera(win, monkeypatch) -> None:
    _load(win, 10)
    window = win._open_detached_window(1)
    assert window is not None
    messages: list[str] = []
    monkeypatch.setattr(
        "neurowatch.main.show_message", lambda _p, _t, text, **_k: messages.append(text)
    )
    for i in range(8):
        assert win._move_camera(f"cam-{i}", window)

    assert not win._move_camera("cam-8", window)
    assert messages == ["The main window keeps at least one camera."]
    assert win._wall.arrival_result("cam-8", None) is None  # nor dropped there
    assert not window.wall.arrival_result("cam-8", 0)


def test_a_camera_shown_alone_leaves_single_view_first(win) -> None:
    _load(win, 18)
    window = win._open_detached_window(1)
    assert window is not None
    window.wall.cell_expand_requested.emit("cam-12")  # one camera alone

    assert win._move_camera("cam-12", None)

    assert window.wall._solo_camera_id is None and window.wall.capacity == 9
    assert win._holder_of("cam-12") is None


def test_dragging_a_window_camera_over_a_main_tile_previews_the_swap(win) -> None:
    _load(win, 18)
    window = win._open_detached_window(1)
    assert window is not None
    target = win._wall._cells[0]

    win._wall._on_external_drag_moved("cam-12", target.mapToGlobal(target.rect().center()))

    preview = win._wall._overlay._preview
    assert preview is not None
    assert preview.message.startswith("Move Cam 12 here from Window 2")
    assert "Cam 0 goes to Window 2" in preview.message
    win._wall._end_external_preview()
