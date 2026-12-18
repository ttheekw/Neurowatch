"""Saved wall layouts in the main window: saving, applying (Layouts menu and
Ctrl+1 to Ctrl+9), the extra windows, roles, and what an apply never does
(a second reader for a camera, more than one lease, more than one save)."""

from __future__ import annotations

import json
from collections.abc import Callable, Iterator
from pathlib import Path
from typing import ClassVar

import pytest
from PySide6.QtCore import QEvent, QObject, Qt, Signal
from PySide6.QtGui import QKeySequence
from PySide6.QtWidgets import (
    QApplication,
    QComboBox,
    QLineEdit,
    QPlainTextEdit,
    QPushButton,
    QSpinBox,
    QTextEdit,
    QWidget,
)
from shiboken6 import Shiboken

from neurowatch.dialogs.layout_name_dialog import LayoutNameDialog
from neurowatch.ipc import auth
from neurowatch.main import MainWindow
from neurowatch.models.camera import CameraConfig, WallPosition
from neurowatch.models.window_session import SavedTile, SavedWindow
from neurowatch.widgets import layouts_menu as layouts_menu_module
from neurowatch.widgets.detached_wall import DetachedWallWindow
from neurowatch.widgets.video_wall import CameraHandover, VideoWallWidget


class _FakeReader(QObject):
    frame_ready = Signal(str, bytes, int, int, str)
    instances: ClassVar[list[_FakeReader]] = []

    def __init__(self, cam_id: str, max_emit_fps: float | None = None, parent=None) -> None:
        super().__init__(parent)
        self.cam_id = cam_id
        self.stopped = False
        self.instances.append(self)

    def start(self) -> None:
        pass

    def stop(self) -> None:
        self.stopped = True

    def set_max_emit_fps(self, max_emit_fps: float | None) -> None:
        pass


class _FakeClient:
    _endpoint = "unix:/nonexistent/test-wall-layouts.sock"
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


@pytest.fixture
def layouts_file(tmp_path: Path, monkeypatch: pytest.MonkeyPatch) -> Path:
    path = tmp_path / "wall-layouts.json"
    monkeypatch.setattr("neurowatch.main.layouts_path", lambda: path)
    return path


@pytest.fixture
def messages(monkeypatch: pytest.MonkeyPatch) -> list[str]:
    shown: list[str] = []
    monkeypatch.setattr(
        layouts_menu_module,
        "show_message",
        lambda _parent, _title, text, **_kwargs: shown.append(text),
    )
    return shown


@pytest.fixture
def make_win(
    monkeypatch: pytest.MonkeyPatch, qtbot, layouts_file: Path, messages: list[str]
) -> Iterator[Callable[[], MainWindow]]:
    _FakeClient.calls = []
    _FakeReader.instances = []
    monkeypatch.setattr("neurowatch.main.SyncIpcClient", _FakeClient)
    monkeypatch.setattr("neurowatch.ipc.frame_reader.SHM_PREFIX", "/nonexistent/nw-test-")
    monkeypatch.setattr("neurowatch.widgets.video_wall.FrameReaderThread", _FakeReader)
    made: list[MainWindow] = []

    def make() -> MainWindow:
        window = MainWindow()
        qtbot.addWidget(window)
        made.append(window)
        return window

    yield make
    auth.set_session(None)
    for window in made:
        window.close()
        window.deleteLater()
    QApplication.sendPostedEvents(None, QEvent.Type.DeferredDelete)


@pytest.fixture
def win(make_win: Callable[[], MainWindow]) -> MainWindow:
    return make_win()


def _load(win: MainWindow, count: int, *, big_first: bool = False) -> list[str]:
    win._cameras = [
        CameraConfig(id=f"cam-{i}", name=f"Cam {i}", url="rtsp://x") for i in range(count)
    ]
    if big_first:
        win._cameras[0].wall_position = WallPosition(0, 0, 0, 2, 2)
    win._refresh_all()
    return [c.id for c in win._cameras]


def _shortcut(win: MainWindow, window: QWidget, index: int):
    key = QKeySequence(f"Ctrl+{index + 1}")
    return next(
        s
        for s in win._layouts_menu._shortcuts
        if Shiboken.isValid(s) and s.parent() is window and s.key() == key
    )


def _press(win: MainWindow, window: QWidget, index: int) -> None:
    """Ctrl+``index + 1`` in ``window``."""
    _shortcut(win, window, index).activated.emit()


def _close(window: DetachedWallWindow) -> None:
    window.animate_close = False
    window.close()


def _shown_by(win: MainWindow) -> list[str]:
    """Every camera listed by a wall, once per wall listing it."""
    ids = [cam.id for cam in win._wall._cameras]
    for window in win._detached:
        ids += window.camera_ids
    return ids


def _readers(win: MainWindow) -> dict[str, object]:
    """Camera -> reader, over every wall; no reader object in two walls."""
    found: dict[str, object] = {}
    objects: list[int] = []
    for wall in win._walls():
        for cam_id, reader in wall._readers.items():
            assert cam_id not in found, f"{cam_id} has a reader in two walls"
            found[cam_id] = reader
            objects.append(id(reader))
    assert len(objects) == len(set(objects))
    return found


def _settle(win: MainWindow, qtbot) -> None:
    """Let the saves already asked for finish."""
    if win._windows_save_timer.isActive():
        win._windows_save_timer.stop()
        win._save_windows()
    qtbot.waitUntil(
        lambda: (
            win._wall_config_worker is None
            and win._positions_worker is None
            and win._windows_worker is None
        ),
        timeout=5000,
    )


def _methods(name: str, key: str | None = None) -> list[object]:
    return [
        params
        for method, params in _FakeClient.calls
        if method == name and (key is None or (isinstance(params, dict) and key in params))
    ]


# ---------------------------------------------------------------------------
# The file
# ---------------------------------------------------------------------------


def test_no_file_means_no_calls_and_no_file(win, layouts_file) -> None:
    _load(win, 4)
    assert not layouts_file.exists()
    assert not any("layout" in method for method, _ in _FakeClient.calls)
    menu = win._layouts_menu
    menu.rebuild()
    texts = [a.text() for a in menu.menu().actions()]
    assert "No saved layouts yet" in texts
    assert not menu.save_changes_action.isEnabled()


def test_saving_lists_the_layout_and_ticks_it(win, layouts_file, monkeypatch) -> None:
    _load(win, 4)
    monkeypatch.setattr(layouts_menu_module, "ask_layout_name", lambda *a, **k: "Day")
    win._layouts_menu.save_action.trigger()

    menu = win._layouts_menu
    assert menu.file.names == ["Day"]
    assert menu.file.current == "Day"
    menu.rebuild()
    assert [a.text() for a in menu.layout_actions] == ["Day\tCtrl+1"]
    assert menu.layout_actions[0].isChecked()
    assert menu.save_changes_action.isEnabled()
    assert json.loads(layouts_file.read_text(encoding="utf-8"))["current"] == "Day"


def test_a_new_window_lists_saved_layouts(win, make_win) -> None:
    _load(win, 4)
    win._save_wall_layout("Day", False)
    again = make_win()
    assert again._layouts_menu.file.names == ["Day"]
    assert again._layouts_menu.file.current == "Day"


def test_a_corrupt_file_still_starts(layouts_file, make_win) -> None:
    layouts_file.write_text("{not json", encoding="utf-8")
    win = make_win()
    _load(win, 4)
    assert win._layouts_menu.file.unreadable
    assert win._layouts_menu.file.names == []
    assert layouts_file.read_text(encoding="utf-8") == "{not json"  # never written by reading


# ---------------------------------------------------------------------------
# Applying
# ---------------------------------------------------------------------------


def test_apply_brings_back_the_whole_wall(win, monkeypatch) -> None:
    placed: list[object] = []
    real_place = DetachedWallWindow.place_saved

    def place_saved(self, geometry, main_window):
        placed.append(geometry)
        return real_place(self, geometry, main_window)

    monkeypatch.setattr(DetachedWallWindow, "place_saved", place_saved)
    _load(win, 20, big_first=True)
    win._config["wall"]["page_interval_sec"] = 20
    window = win._open_detached_window(1)
    assert window is not None
    window.set_cycling(False)
    win._change_page(1)
    win._save_wall_layout("Day", False)
    main_before = win._wall.placements()
    saved = window.session()
    assert main_before[0].span == (2, 2)

    _close(window)
    win._on_grid_changed(2, 2)
    win._config["wall"]["page_interval_sec"] = 0
    assert win._detached == []

    _press(win, win, 0)

    assert (win._wall._rows, win._wall._cols) == (3, 3)
    assert win._config["wall"]["rows"] == 3 and win._config["wall"]["cols"] == 3
    assert win._config["wall"]["page_interval_sec"] == 20
    assert win._wall.placements() == main_before
    assert win._wall.page == 1
    assert [w.number for w in win._detached] == [2]
    again = win._detached[0]
    assert again.grid == (saved.rows, saved.cols)
    assert again.camera_ids == [t.camera_id for t in saved.tiles]
    assert {p.cam_id: (p.page, p.row, p.col) for p in again.wall.placements()} == {
        t.camera_id: (t.page, t.row, t.col) for t in saved.tiles
    }
    assert again.page == saved.page
    assert again._cycling is False
    assert again.isVisible()
    assert placed[-1] == saved.geometry
    assert win._layouts_menu.file.current == "Day"


def test_readers_follow_cameras_and_none_is_started(win) -> None:
    _load(win, 20)
    window = win._open_detached_window(1)
    assert window is not None
    win._save_wall_layout("Split", False)
    _close(window)
    win._save_wall_layout("All here", False)
    window = win._open_detached_window(2)  # other cameras in window 2 now
    assert window is not None
    readers = _readers(win)
    assert set(readers) == {f"cam-{i}" for i in range(20)}
    started = len(_FakeReader.instances)

    for name in ("Split", "All here", "Split"):
        assert win._apply_wall_layout(win._layouts_menu.layout(name))
        # No reader is created for a moving camera (nor for any other).
        assert len(_FakeReader.instances) == started
        assert _readers(win) == readers
        assert not any(r.stopped for r in readers.values())
        shown = _shown_by(win)
        assert sorted(shown) == sorted(readers)  # each camera in exactly one wall

    assert [w.camera_ids for w in win._detached] == [[f"cam-{i}" for i in range(9, 18)]]


def test_removed_camera_skipped_and_new_camera_placed(win) -> None:
    ids = _load(win, 6)
    win._save_wall_layout("Day", False)
    win._cameras = [c for c in win._cameras if c.id != "cam-3"]
    win._cameras.append(CameraConfig(id="cam-new", name="New", url="rtsp://x"))
    win._refresh_all()

    assert win._apply_wall_layout(win._layouts_menu.layout("Day"))
    placed = {p.cam_id for p in win._wall.placements()}
    assert placed == (set(ids) - {"cam-3"}) | {"cam-new"}
    assert sorted(_shown_by(win)) == sorted(placed)


# ---------------------------------------------------------------------------
# One save of each kind, one lease
# ---------------------------------------------------------------------------


def test_one_save_of_each_kind_with_todays_keys(win, qtbot) -> None:
    _load(win, 20)
    window = win._open_detached_window(1)
    assert window is not None
    win._save_wall_layout("Split", False)
    _close(window)
    _settle(win, qtbot)
    _FakeClient.calls = []

    assert win._apply_wall_layout(win._layouts_menu.layout("Split"))
    qtbot.waitUntil(lambda: bool(_methods("config.set", "desktop")), timeout=5000)
    _settle(win, qtbot)
    qtbot.wait(100)

    positions = _methods("camera.set_positions")
    walls = _methods("config.set", "wall")
    desktops = _methods("config.set", "desktop")
    assert (len(positions), len(walls), len(desktops)) == (1, 1, 1)
    assert all(set(entry) == {"id", "wall_position"} for entry in positions[0])
    assert set(walls[0]) == {"wall"}
    assert set(walls[0]["wall"]) <= {"rows", "cols", "auto_fit", "page_interval_sec"}
    assert set(desktops[0]) == {"desktop"}
    saved = desktops[0]["desktop"]["windows"]
    assert [entry["number"] for entry in saved] == [2]
    assert set(saved[0]) == set(SavedWindow(2, 1, 1).to_dict())


def test_the_lease_is_set_once_with_the_final_cameras(win, monkeypatch) -> None:
    _load(win, 20)
    window = win._open_detached_window(1)
    assert window is not None
    win._save_wall_layout("Split", False)
    _close(window)
    win._sync_view_demand()
    leases: list[set[str]] = []
    real_set = win._view_lease.set_cameras

    def set_cameras(camera_ids):
        leases.append(set(camera_ids))
        real_set(camera_ids)

    monkeypatch.setattr(win._view_lease, "set_cameras", set_cameras)

    assert win._apply_wall_layout(win._layouts_menu.layout("Split"))

    assert len(leases) == 1
    expected = set(win._wall.desktop_demand()) | win._prewarm_main
    expected |= win._hover_warm | win._browse_warm | win._prewarm_windows
    for detached in win._detached:
        expected |= set(detached.desktop_demand())
    assert leases[0] == expected
    assert leases[0] <= {f"cam-{i}" for i in range(20)}
    hidden = {p.cam_id for p in win._wall.placements() if p.page != win._wall.page}
    assert not (leases[0] & hidden) - win._prewarm_main


def test_an_error_mid_apply_still_ends_it(win, monkeypatch) -> None:
    _load(win, 20)
    window = win._open_detached_window(1)
    assert window is not None
    win._save_wall_layout("Split", False)
    leases: list[set[str]] = []
    real_set = win._view_lease.set_cameras

    def set_cameras(camera_ids):
        leases.append(set(camera_ids))
        real_set(camera_ids)

    def broken(self, *args, **kwargs):
        raise RuntimeError("broken window")

    monkeypatch.setattr(win._view_lease, "set_cameras", set_cameras)
    monkeypatch.setattr(DetachedWallWindow, "apply_saved", broken)

    with pytest.raises(RuntimeError, match="broken window"):
        win._apply_wall_layout(win._layouts_menu.layout("Split"))

    assert win._applying_layout is False
    assert len(leases) == 1
    assert sorted(_shown_by(win)) == sorted(c.id for c in win._cameras)
    # From the menu, the error is logged and the layout is not ticked.
    win._layouts_menu.mark_current(None)
    win._apply_wall_layout_named("Split")
    assert win._applying_layout is False
    assert win._layouts_menu.file.current is None


@pytest.mark.parametrize("target", ["Split", "All here"])
def test_an_error_after_the_windows_keeps_each_camera_in_one_wall(
    win, monkeypatch, target: str
) -> None:
    """The apply stops after the windows were opened or closed, before the
    main wall was laid out: every camera is still listed by exactly one wall,
    with the reader it had, and no reader is started or stopped."""
    ids = _load(win, 20)
    window = win._open_detached_window(1)
    assert window is not None
    win._save_wall_layout("Split", False)
    _close(window)
    win._save_wall_layout("All here", False)
    if target == "All here":
        assert win._apply_wall_layout(win._layouts_menu.layout("Split"))
        assert [w.number for w in win._detached] == [2]
    readers = _readers(win)
    started = len(_FakeReader.instances)

    def broken(*args, **kwargs):
        raise RuntimeError("broken main wall")

    monkeypatch.setattr(win, "_place_main_cameras", broken)
    with pytest.raises(RuntimeError, match="broken main wall"):
        win._apply_wall_layout(win._layouts_menu.layout(target))

    assert win._applying_layout is False
    assert [w.number for w in win._detached] == ([2] if target == "Split" else [])
    shown = _shown_by(win)
    assert sorted(shown) == sorted(ids)  # each camera in exactly one wall
    assert _readers(win) == readers
    assert len(_FakeReader.instances) == started
    assert not any(r.stopped for r in readers.values())


def test_a_window_that_fails_to_open_stops_the_readers_handed_to_it(win, monkeypatch) -> None:
    """Window 3 fails half-built, after its wall took the readers of its
    cameras: they stop, the window is gone, and no other reader stops."""
    ids = _load(win, 20)
    assert win._open_detached_window(1) is not None  # window 2: cam-9..cam-17
    third = win._open_detached_window(1)  # window 3: cam-18, cam-19
    assert third is not None and third.number == 3
    win._save_wall_layout("Three", False)
    _close(third)
    readers = _readers(win)
    handed = {cam_id: readers[cam_id] for cam_id in ("cam-18", "cam-19")}
    others = {cam_id: r for cam_id, r in readers.items() if cam_id not in handed}
    built: list[DetachedWallWindow] = []

    def broken(self, saved):
        built.append(self)
        raise RuntimeError("broken new window")

    monkeypatch.setattr(DetachedWallWindow, "restore_session", broken)
    with pytest.raises(RuntimeError, match="broken new window"):
        win._apply_wall_layout(win._layouts_menu.layout("Three"))

    assert len(built) == 1 and set(built[0].camera_ids) == set(handed)
    assert all(r.stopped for r in handed.values())
    assert not any(r.stopped for r in others.values())
    assert [w.number for w in win._detached] == [2]
    assert built[0] not in win._fullscreen_followers
    assert win._applying_layout is False
    # Each camera in exactly one wall; the main wall lists window 3's
    # cameras again, on fresh readers.
    assert sorted(_shown_by(win)) == sorted(ids)
    now = _readers(win)
    assert {cam_id: now[cam_id] for cam_id in others} == others
    for cam_id, reader in handed.items():
        assert now[cam_id] is not reader and not now[cam_id].stopped
    QApplication.sendPostedEvents(None, QEvent.Type.DeferredDelete)
    assert not Shiboken.isValid(built[0])


def test_a_failed_apply_on_an_open_window_stops_every_reader_handed_to_it(win, monkeypatch) -> None:
    """Window 2 adopts part of the cameras it gets, then fails. It still
    lists its old cameras, not the arriving ones, so every reader handed to
    it stops, the adopted ones too (its wall drops them): the main wall lists
    the arriving cameras again on fresh readers, and no camera has a reader
    in two walls. The cameras window 2 held before stay listed there only;
    the pool stops the readers they handed over. Every reader of a camera no
    wall handed over keeps running, the same object. A later relayout of
    window 2 still lists none of the arriving cameras."""
    ids = _load(win, 20)
    window = win._open_detached_window(1)  # cam-9..cam-17
    assert window is not None
    win._save_wall_layout("Split", False)
    _close(window)
    window = win._open_detached_window(2)  # window 2 again, other cameras
    assert window is not None and window.number == 2
    before = set(window.camera_ids)
    readers = _readers(win)
    arriving = sorted({f"cam-{i}" for i in range(9, 18)} - before)
    assert len(arriving) >= 2
    adopted, left = arriving[:1], arriving[1:]
    real_adopt = VideoWallWidget.adopt

    def partial_adopt(self: VideoWallWidget, handover: CameraHandover) -> None:
        if self is not window.wall:
            real_adopt(self, handover)
            return
        assert sorted(handover.readers) == arriving
        real_adopt(self, CameraHandover(readers={c: handover.readers[c] for c in adopted}))
        raise RuntimeError("broken adopt")

    monkeypatch.setattr(VideoWallWidget, "adopt", partial_adopt)
    with pytest.raises(RuntimeError, match="broken adopt"):
        win._apply_wall_layout(win._layouts_menu.layout("Split"))

    assert win._applying_layout is False
    assert win._detached == [window]
    assert left and all(readers[c].stopped for c in arriving)  # adopted ones too
    handed = set(arriving) | before
    untouched = {c: r for c, r in readers.items() if c not in handed}
    assert untouched
    now = _readers(win)  # no camera and no reader in two walls
    assert not any(r.stopped for r in now.values())  # no stopped reader in use
    assert all(now.get(c) is r for c, r in untouched.items())  # same, running
    shown = _shown_by(win)
    assert all(shown.count(c) == 1 for c in handed)
    assert sorted(shown) == sorted(ids)  # each camera in exactly one wall
    # The arriving cameras: back on the main wall, each on a fresh reader.
    main_ids = {cam.id for cam in win._wall._cameras}
    for cam_id in arriving:
        assert cam_id in main_ids and cam_id not in window.wall._readers
        assert now[cam_id] is not readers[cam_id]
    # Window 2's own cameras stay there: kept on their reader, or their
    # handed-over reader stopped and never still in use.
    assert before <= set(window.camera_ids)
    for cam_id in before:
        old = readers[cam_id]
        if old.stopped:
            assert now.get(cam_id) is not old
        else:
            assert now.get(cam_id) is old

    # A later relayout of window 2 lists only its own cameras: no second
    # reader for a camera the main wall shows, and the handed-over readers
    # stay stopped and out of use.
    window.update_cameras(win._cameras)
    shown = _shown_by(win)
    assert sorted(shown) == sorted(ids)  # each camera in exactly one wall
    now = _readers(win)  # no reader in two walls
    assert set(now) == set(ids) and not any(r.stopped for r in now.values())
    assert all(readers[c].stopped and now[c] is not readers[c] for c in arriving)
    assert not set(arriving) & set(window.camera_ids)
    assert not set(arriving) & set(window.wall._readers)


def test_an_apply_failing_after_adopt_keeps_the_arriving_readers_in_the_window(
    win, monkeypatch
) -> None:
    """Window 2 adopts every camera it gets and lists them, then its grid
    change fails: the cameras stay with window 2 on the readers handed to it,
    still running; the main wall leaves them out, so each camera is in exactly
    one wall with exactly one live reader."""
    ids = _load(win, 20)
    window = win._open_detached_window(1)  # cam-9..cam-17
    assert window is not None
    win._save_wall_layout("Split", False)
    _close(window)
    window = win._open_detached_window(2)  # window 2 again, other cameras
    assert window is not None and window.number == 2
    before = set(window.camera_ids)
    readers = _readers(win)
    arriving = sorted({f"cam-{i}" for i in range(9, 18)} - before)
    assert arriving

    def broken_grid(rows: int, cols: int) -> None:
        raise RuntimeError("broken grid")

    monkeypatch.setattr(window.wall, "set_grid", broken_grid)
    with pytest.raises(RuntimeError, match="broken grid"):
        win._apply_wall_layout(win._layouts_menu.layout("Split"))

    assert win._applying_layout is False
    assert win._detached == [window]
    assert set(arriving) <= set(window.camera_ids)  # the window lists them
    main_ids = {cam.id for cam in win._wall._cameras}
    for cam_id in arriving:  # on the reader handed over, running, there only
        assert cam_id not in main_ids
        assert window.wall._readers.get(cam_id) is readers[cam_id]
        assert not readers[cam_id].stopped
    shown = _shown_by(win)
    assert sorted(shown) == sorted(ids)  # each camera in exactly one wall
    now = _readers(win)  # no camera or reader in two walls
    assert set(now) == set(ids) and not any(r.stopped for r in now.values())
    # A later relayout keeps it so.
    window.update_cameras(win._cameras)
    assert sorted(_shown_by(win)) == sorted(ids)
    now = _readers(win)
    assert set(now) == set(ids) and not any(r.stopped for r in now.values())
    assert all(now[c] is readers[c] for c in arriving)


# ---------------------------------------------------------------------------
# Full screen
# ---------------------------------------------------------------------------


def test_applied_in_full_screen_windows_follow(win) -> None:
    _load(win, 20)
    window = win._open_detached_window(1)
    assert window is not None
    win._save_wall_layout("Split", False)
    _close(window)
    win._enter_fullscreen_mode()
    assert win.isFullScreen()

    assert win._apply_wall_layout(win._layouts_menu.layout("Split"))

    assert win.isFullScreen()
    again = win._detached[0]
    assert again.isFullScreen()
    assert again in win._fullscreen_followers

    win._toggle_fullscreen()
    assert not win.isFullScreen()
    assert not again.isFullScreen()
    assert win._fullscreen_followers == {}


@pytest.mark.parametrize("maximized", [False, True])
def test_saved_in_full_screen_following_windows_keep_their_own_state(win, maximized: bool) -> None:
    """A window that is full screen only because it follows this one is saved
    in the state it returns to, so applied later outside full screen it is
    not full screen on its own."""
    _load(win, 20)
    window = win._open_detached_window(1)
    assert window is not None
    if maximized:
        window.showMaximized()
    else:
        window.showNormal()
    win._enter_fullscreen_mode()
    assert window.isFullScreen()
    assert window in win._fullscreen_followers

    win._save_wall_layout("Wall", False)
    layout = win._layouts_menu.layout("Wall")
    assert layout is not None
    geometry = layout.windows[0].geometry
    assert geometry is not None
    assert geometry.state == ("maximized" if maximized else "normal")

    win._toggle_fullscreen()
    assert not win.isFullScreen()
    assert win._apply_wall_layout(layout)
    again = win._detached[0]
    assert not again.isFullScreen()
    assert again.isMaximized() is maximized
    assert again not in win._fullscreen_followers


# ---------------------------------------------------------------------------
# A minimized window
# ---------------------------------------------------------------------------


def test_a_kept_minimized_window_is_shown_again(win) -> None:
    _load(win, 20)
    window = win._open_detached_window(1)
    assert window is not None
    window.showNormal()
    win._save_wall_layout("Split", False)
    layout = win._layouts_menu.layout("Split")
    assert layout is not None
    geometry = layout.windows[0].geometry
    assert geometry is not None and geometry.state == "normal"
    window.showMinimized()
    if not window.isMinimized():
        pytest.skip("this platform plugin does not minimize windows")

    assert win._apply_wall_layout(layout)

    assert win._detached == [window]  # kept, not opened again
    assert not window.isMinimized()
    assert window.isVisible()


# ---------------------------------------------------------------------------
# Playback keeps its ticked cameras
# ---------------------------------------------------------------------------


def test_apply_from_a_window_keeps_playback_ticks(win) -> None:
    _load(win, 20)
    window = win._open_detached_window(1)
    assert window is not None
    win._save_wall_layout("Split", False)
    win._on_grid_changed(2, 2)
    win._on_tab_changed("playback")
    view = win._playback_view
    ticked = {"cam-0", "cam-12"}
    for i in range(view._cam_list.count()):
        item = view._cam_list.item(i)
        if item.data(Qt.ItemDataRole.UserRole) in ticked:
            item.setCheckState(Qt.CheckState.Checked)
    assert set(view._checked_camera_ids()) == ticked

    _press(win, window, 0)  # Ctrl+1 in window 2 while Playback shows here

    assert (win._wall._rows, win._wall._cols) == (3, 3)  # it was applied
    assert set(view._checked_camera_ids()) == ticked


# ---------------------------------------------------------------------------
# Shortcuts and roles
# ---------------------------------------------------------------------------


def test_shortcuts_apply_by_position_and_not_on_playback(win) -> None:
    _load(win, 12)
    win._save_wall_layout("Three", False)
    win._on_grid_changed(2, 2)
    win._save_wall_layout("Two", False)

    _press(win, win, 0)
    assert (win._wall._rows, win._wall._cols) == (3, 3)
    assert win._layouts_menu.file.current == "Three"
    _press(win, win, 1)
    assert (win._wall._rows, win._wall._cols) == (2, 2)
    _press(win, win, 8)  # Ctrl+9: no ninth layout
    assert (win._wall._rows, win._wall._cols) == (2, 2)
    assert win._layouts_menu.file.current == "Two"

    win._on_tab_changed("playback")
    _press(win, win, 0)
    assert (win._wall._rows, win._wall._cols) == (2, 2)
    win._on_tab_changed("live")
    _press(win, win, 0)
    assert (win._wall._rows, win._wall._cols) == (3, 3)


def test_viewers_cannot_use_layouts(win) -> None:
    _load(win, 12)
    win._save_wall_layout("Three", False)
    win._on_grid_changed(2, 2)
    layout = win._layouts_menu.layout("Three")

    auth.set_session("tok", {"username": "vi", "role": "viewer", "cameras": []})
    win._toolbar.apply_role()
    win._layouts_menu.apply_role()
    win._compact_bar.set_layouts_visible(auth.may("operator"))
    assert win._toolbar._layouts_btn.isHidden()
    assert win._compact_bar.layouts_button.isHidden()
    assert not any(s.isEnabled() for s in win._layouts_menu._shortcuts)
    win._on_layout_shortcut(0, win)
    assert not win._apply_wall_layout(layout)
    win._save_wall_layout("Mine", False)
    assert (win._wall._rows, win._wall._cols) == (2, 2)
    assert win._layouts_menu.file.names == ["Three"]

    auth.set_session("tok", {"username": "op", "role": "operator", "cameras": []})
    win._toolbar.apply_role()
    win._layouts_menu.apply_role()
    win._compact_bar.set_layouts_visible(auth.may("operator"))
    assert not win._toolbar._layouts_btn.isHidden()
    assert not win._compact_bar.layouts_button.isHidden()
    assert all(s.isEnabled() for s in win._layouts_menu._shortcuts)
    _press(win, win, 0)
    assert (win._wall._rows, win._wall._cols) == (3, 3)


def test_without_sign_in_everyone_may(win) -> None:
    _load(win, 4)
    assert not win._toolbar._layouts_btn.isHidden()
    assert all(s.isEnabled() for s in win._layouts_menu._shortcuts)


# ---------------------------------------------------------------------------
# Ctrl+1..9 never applies while a text field has the keyboard focus
# ---------------------------------------------------------------------------


def _editable_combo(parent: QWidget) -> QComboBox:
    combo = QComboBox(parent)
    combo.setEditable(True)
    combo.addItems(["a", "b"])
    return combo


TEXT_FIELDS: dict[str, Callable[[QWidget], QWidget]] = {
    "line_edit": QLineEdit,
    "text_edit": QTextEdit,
    "plain_text_edit": QPlainTextEdit,
    "spin_box": QSpinBox,
    "editable_combo": _editable_combo,
}


def _focus(qtbot, window: QWidget, widget: QWidget) -> None:
    window.activateWindow()
    widget.setFocus(Qt.FocusReason.OtherFocusReason)
    targets = [widget]
    if isinstance(widget, QComboBox) and widget.lineEdit() is not None:
        targets.append(widget.lineEdit())
    qtbot.waitUntil(lambda: QApplication.focusWidget() in targets, timeout=3000)


@pytest.mark.parametrize("where", ["main", "window"])
@pytest.mark.parametrize("kind", list(TEXT_FIELDS))
def test_shortcut_ignored_while_typing(win, qtbot, monkeypatch, where: str, kind: str) -> None:
    _load(win, 20)
    win.show()
    qtbot.waitExposed(win)
    win._save_wall_layout("Day", False)
    if where == "main":
        holder: QWidget = win
        page = win._content_stack.widget(0)
    else:
        window = win._open_detached_window(1)
        assert window is not None
        qtbot.waitExposed(window)
        holder = page = window
    applied: list[str] = []
    monkeypatch.setattr(win, "_apply_wall_layout_named", applied.append)

    field = TEXT_FIELDS[kind](page)
    field.show()
    _focus(qtbot, holder, field)
    _press(win, holder, 0)
    assert applied == []

    other = QPushButton("Elsewhere", page)
    other.show()
    _focus(qtbot, holder, other)
    _press(win, holder, 0)
    assert applied == ["Day"]


def test_text_entry_check_by_widget_kind(qtbot, monkeypatch) -> None:
    parent = QWidget()
    qtbot.addWidget(parent)
    focused: list[QWidget | None] = [None]

    class _App:
        @staticmethod
        def focusWidget() -> QWidget | None:  # noqa: N802
            return focused[0]

    monkeypatch.setattr(layouts_menu_module, "QApplication", _App)
    plain_combo = QComboBox(parent)
    cases = [
        (None, False),
        (QPushButton(parent), False),
        (plain_combo, False),
        (_editable_combo(parent), True),
        (QLineEdit(parent), True),
        (QTextEdit(parent), True),
        (QPlainTextEdit(parent), True),
        (QSpinBox(parent), True),
    ]
    for widget, typing in cases:
        focused[0] = widget
        assert layouts_menu_module.text_entry_has_focus() is typing, widget


# ---------------------------------------------------------------------------
# Rename and delete; names that are refused
# ---------------------------------------------------------------------------


def test_rename_and_delete(win, monkeypatch, messages) -> None:
    _load(win, 4)
    win._save_wall_layout("Day", False)
    win._save_wall_layout("Night", False)
    menu = win._layouts_menu
    menu.rebuild()

    monkeypatch.setattr(layouts_menu_module, "ask_layout_name", lambda *a, **k: "Evening")
    next(a for a in menu.rename_menu.actions() if a.text() == "Night…").trigger()
    assert menu.file.names == ["Day", "Evening"]
    assert menu.file.current == "Evening"

    # A name already used (any case) is refused, with the reason.
    menu.rebuild()
    monkeypatch.setattr(layouts_menu_module, "ask_layout_name", lambda *a, **k: "day")
    next(a for a in menu.rename_menu.actions() if a.text() == "Evening…").trigger()
    assert menu.file.names == ["Day", "Evening"]
    assert any("already exists" in text for text in messages)

    menu.rebuild()
    monkeypatch.setattr(layouts_menu_module, "confirm_action", lambda *a, **k: False)
    next(a for a in menu.delete_menu.actions() if a.text() == "Day…").trigger()
    assert menu.file.names == ["Day", "Evening"]
    monkeypatch.setattr(layouts_menu_module, "confirm_action", lambda *a, **k: True)
    next(a for a in menu.delete_menu.actions() if a.text() == "Day…").trigger()
    assert menu.file.names == ["Evening"]


def test_empty_and_duplicate_names_are_refused(win, messages, qtbot) -> None:
    _load(win, 4)
    win._save_wall_layout("Day", False)
    win._save_wall_layout("   ", False)
    win._save_wall_layout("DAY", False)
    assert win._layouts_menu.file.names == ["Day"]
    assert any("Give the layout a name" in text for text in messages)
    assert any("already exists" in text for text in messages)

    dialog = LayoutNameDialog(None, existing=["Day"])
    qtbot.addWidget(dialog)
    assert not dialog.save_button.isEnabled()
    assert dialog.error.isHidden()  # nothing typed yet: nothing to say
    dialog.name_edit.setText("day")
    assert not dialog.save_button.isEnabled()
    assert not dialog.error.isHidden()
    dialog.name_edit.setText("  Night   shift ")
    assert dialog.save_button.isEnabled()
    dialog.accept()
    assert dialog.name() == "Night shift"


def test_save_changes_replaces_the_current_layout(win) -> None:
    _load(win, 12)
    win._save_wall_layout("Day", False)
    win._on_grid_changed(2, 2)
    win._layouts_menu.rebuild()
    win._layouts_menu.save_changes_action.trigger()
    layout = win._layouts_menu.layout("Day")
    assert layout is not None
    assert (layout.main.rows, layout.main.cols) == (2, 2)
    assert win._layouts_menu.file.names == ["Day"]


def test_capture_in_single_view_keeps_the_grid(win) -> None:
    _load(win, 12)
    win._change_page(1)
    win._on_expand_cell("cam-10")
    assert win._wall.solo_camera_id == "cam-10"
    win._save_wall_layout("Day", False)
    layout = win._layouts_menu.layout("Day")
    assert layout is not None
    assert (layout.main.rows, layout.main.cols, layout.main.page) == (3, 3, 1)
    assert [t.camera_id for t in layout.main.tiles] == [f"cam-{i}" for i in range(12)]
    assert layout.main.tiles[9] == SavedTile("cam-9", 1, 0, 0)
