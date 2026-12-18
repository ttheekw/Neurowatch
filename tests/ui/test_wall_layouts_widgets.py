"""The wall pieces a saved layout uses: an extra window taking a whole saved
arrangement, one camera alone in a window, the wall's layout in another grid,
and the pool of readers on their way between walls."""

from __future__ import annotations

from collections.abc import Callable, Iterator
from typing import ClassVar

import pytest
from PySide6.QtCore import QObject, Signal

from neurowatch.models.camera import CameraConfig
from neurowatch.models.wall_layout import Placement
from neurowatch.models.window_session import SavedTile, SavedWindow
from neurowatch.widgets.detached_wall import DetachedWallWindow
from neurowatch.widgets.handover_pool import HandoverPool
from neurowatch.widgets.video_wall import CameraHandover, VideoWallWidget


class _FakeReader(QObject):
    frame_ready = Signal(str, bytes, int, int, str)
    instances: ClassVar[list[_FakeReader]] = []

    def __init__(self, cam_id: str, max_emit_fps: float | None = None, parent=None) -> None:
        super().__init__(parent)
        self.cam_id = cam_id
        self.max_emit_fps = max_emit_fps
        self.stopped = False
        self.instances.append(self)

    def start(self) -> None:
        pass

    def stop(self) -> None:
        self.stopped = True

    def set_max_emit_fps(self, max_emit_fps: float | None) -> None:
        self.max_emit_fps = max_emit_fps


@pytest.fixture(autouse=True)
def _fake_readers(monkeypatch: pytest.MonkeyPatch) -> None:
    _FakeReader.instances = []
    monkeypatch.setattr("neurowatch.widgets.video_wall.FrameReaderThread", _FakeReader)


def _cams(count: int) -> list[CameraConfig]:
    return [CameraConfig(id=f"cam-{i}", name=f"Cam {i}", url="rtsp://x") for i in range(count)]


@pytest.fixture
def make_window(qtbot) -> Iterator[Callable[..., DetachedWallWindow]]:
    made: list[DetachedWallWindow] = []

    def make(number: int, cams: list[CameraConfig], ids: list[str], size: int = 2):
        placements = [
            Placement(cam_id, 0, i // size % size, i % size) for i, cam_id in enumerate(ids)
        ]
        window = DetachedWallWindow(number, cams, placements, size, size)
        window.wall._native_available = False
        window.animate_close = False
        made.append(window)
        return window

    yield make
    for window in made:
        window.wall.shutdown()
        window.deleteLater()


def test_apply_saved_takes_grid_tiles_page_and_cycling(make_window) -> None:
    cams = _cams(6)
    window = make_window(2, cams, ["cam-0", "cam-1", "cam-2", "cam-3"])
    other = make_window(3, cams, ["cam-4"], size=1)
    kept = dict(window.wall._readers)
    arriving = other.wall._readers["cam-4"]
    leaving = window.wall.hand_over(["cam-2", "cam-3"])
    handover = other.wall.hand_over(["cam-4"])
    before = len(_FakeReader.instances)
    saved = SavedWindow(
        number=2,
        rows=3,
        cols=3,
        tiles=[
            SavedTile("cam-1", 0, 0, 0),
            SavedTile("cam-0", 0, 0, 1),
            SavedTile("cam-4", 0, 0, 2),
            SavedTile("gone", 0, 1, 0),
        ],
        page=0,
        cycling=False,
    )
    changed: list[bool] = []
    window.layout_changed.connect(lambda: changed.append(True))

    window.apply_saved(saved, handover, cams)

    assert window.grid == (3, 3)
    assert window.camera_ids == ["cam-1", "cam-0", "cam-4"]
    slots = {p.cam_id: (p.page, p.row, p.col) for p in window.wall.placements()}
    assert slots == {"cam-1": (0, 0, 0), "cam-0": (0, 0, 1), "cam-4": (0, 0, 2)}
    # The readers came along; none was started or stopped.
    assert len(_FakeReader.instances) == before
    assert window.wall._readers["cam-4"] is arriving
    assert window.wall._readers["cam-0"] is kept["cam-0"]
    assert window.wall._readers["cam-1"] is kept["cam-1"]
    assert set(window.wall._readers) == {"cam-0", "cam-1", "cam-4"}
    assert not any(r.stopped for r in (arriving, kept["cam-0"], kept["cam-1"]))
    assert set(leaving.readers) == {"cam-2", "cam-3"}
    assert not window._cycling
    assert changed
    assert window.windowTitle() == "NeuroWatch — Window 2 · 3 cameras"


def test_apply_saved_shows_the_saved_page_and_leaves_single_view(make_window) -> None:
    cams = _cams(8)
    window = make_window(2, cams, ["cam-0", "cam-1"])
    assert window.show_single("cam-1")
    saved = SavedWindow(
        number=2,
        rows=1,
        cols=1,
        tiles=[SavedTile("cam-0", 0, 0, 0), SavedTile("cam-1", 1, 0, 0)],
        page=5,
        cycling=True,
    )
    window.apply_saved(saved, None, cams)
    assert window.single_camera is None
    assert window.grid == (1, 1)
    assert window.page_count == 2
    assert window.page == 1  # page 5 does not exist: the last one
    assert window.cycling


def test_show_single_and_back(make_window) -> None:
    cams = _cams(8)
    window = make_window(2, cams, [c.id for c in cams])
    assert window.page_count == 2
    window.go_to_page(1)
    assert window.page == 1

    assert not window.show_single("cam-99")
    assert window.single_camera is None

    assert window.show_single("cam-5")
    assert window.single_camera == "cam-5"
    assert window.wall.solo_camera_id == "cam-5"
    assert window.grid == (2, 2)  # the grid to return to
    assert not window.cycling
    assert window.page == 1

    assert window.show_single("cam-0")  # another camera alone: switch
    assert window.single_camera == "cam-0"

    window.exit_single_view()
    assert window.single_camera is None
    assert window.wall.solo_camera_id is None
    assert (window.wall._rows, window.wall._cols) == (2, 2)
    assert window.page == 1


def test_placements_for_grid_matches_placements(qtbot) -> None:
    wall = VideoWallWidget()
    qtbot.addWidget(wall)
    wall._native_available = False
    wall.set_grid(3, 3)
    wall.set_cameras(_cams(11))
    on_grid = wall.placements()
    assert wall.placements_for_grid(3, 3) == on_grid
    assert len({p.page for p in wall.placements_for_grid(2, 2)}) == 3

    assert wall.solo_camera_id is None
    wall.set_solo_camera("cam-4")
    wall.set_grid(1, 1)
    assert wall.solo_camera_id == "cam-4"
    # The grid's layout, while one camera is shown alone.
    assert wall.placements_for_grid(3, 3) == on_grid
    wall.shutdown()


class _Reader:
    def __init__(self) -> None:
        self.stopped = False

    def stop(self) -> None:
        self.stopped = True


def test_handover_pool_moves_each_camera_once() -> None:
    a, b, dup = _Reader(), _Reader(), _Reader()
    pool = HandoverPool()
    pool.add(
        CameraHandover(
            readers={"a": a, "b": b},  # type: ignore[dict-item]
            frames={"a": (b"x", 1, 1, "rgb")},
            statuses={"a": "streaming"},
            identities={"a": (1, 2, 3)},
        )
    )
    pool.add(CameraHandover(readers={"b": dup}))  # type: ignore[dict-item]
    assert b.stopped and not dup.stopped  # never two readers for one camera
    assert pool.camera_ids == {"a", "b"}

    taken = pool.take(["a", "missing"])
    assert taken.readers == {"a": a}
    assert taken.frames == {"a": (b"x", 1, 1, "rgb")}
    assert taken.statuses == {"a": "streaming"}
    assert taken.identities == {"a": (1, 2, 3)}
    assert pool.camera_ids == {"b"}
    assert pool.take(["a"]).readers == {}

    assert pool.stop_rest() == ["b"]
    assert dup.stopped
    assert pool.camera_ids == set()
    assert pool.stop_rest() == []
