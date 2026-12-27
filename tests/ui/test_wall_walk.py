"""The video wall under random use of the real window (``wall_walk.py``).

Tests of one action at a time missed what two together do: a grid picked while
SMARTV was open large put every camera on the desktop as its own window
(2026-12-27). Here seeded walks mix every action and check the wall after each.
The same seed does the same thing every time, so a failure is always repeated
by the steps it prints.

    NW_WALK_SEEDS=0-499 NW_WALK_STEPS=80 uv run pytest tests/ui/test_wall_walk.py -k walks

looks further than a normal run. Put the steps of a failure in ``FOUND``.
"""

from __future__ import annotations

import os
import random
import sys
from collections.abc import Callable, Iterator, Sequence
from copy import deepcopy
from typing import Any, ClassVar

import pytest
import wall_walk
from PySide6.QtCore import QObject, QRect, QSize, Signal
from PySide6.QtGui import QColor
from wall_walk import Walk, kind, make_steps, run, shorten

from neurowatch.ipc.sync_client import BackendOfflineError
from neurowatch.main import MainWindow
from neurowatch.models.smart_tile import SmartScene, SmartTile
from neurowatch.widgets.video_wall import VideoWallWidget

CAMERAS = 7
STEPS = int(os.environ.get("NW_WALK_STEPS", "40"))
_FROM, _, _TO = os.environ.get("NW_WALK_SEEDS", "0-11").partition("-")
SEEDS = range(int(_FROM), int(_TO or _FROM) + 1)

#: Walks that failed once, shortened. They run every time.
FOUND: dict[str, list[str]] = {
    "a grid picked while SMARTV is large (2026-12-27)": [
        "smart_large:1",
        "pick_grid:0",
        "pick_grid:3",
    ],
}


def _colour(key: str) -> QColor:
    """Each camera's picture is one colour of its own."""
    if key.startswith("smart"):
        return QColor(250, 40, 250)
    number = int(key.rsplit("-", 1)[-1])
    return QColor.fromHsv(number * 47 % 360, 255, 120 + number * 29 % 130)


class Reader(QObject):
    """Pictures of one camera, sent when the walk asks for them."""

    frame_ready = Signal(str, bytes, int, int, str)
    running: ClassVar[list[Reader]] = []

    def __init__(self, cam_id: str, max_emit_fps: float | None = None, parent=None) -> None:
        super().__init__(parent)
        self.cam_id = cam_id

    def start(self) -> None:
        self.running.append(self)

    def stop(self) -> None:
        if self in self.running:
            self.running.remove(self)

    def set_max_emit_fps(self, max_emit_fps: float | None) -> None:
        pass

    def send(self) -> None:
        colour = _colour(self.cam_id)
        pixel = bytes((colour.red(), colour.green(), colour.blue()))
        self.frame_ready.emit(self.cam_id, pixel * (32 * 18), 32, 18, "rgb")


class Recorder:
    """What the window asks a recorder for, kept as one would keep it."""

    may_remove = True

    def __init__(self) -> None:
        self.cameras: list[dict[str, Any]] = []
        self.config: dict[str, Any] = {
            "version": 4,
            "site_name": "Walk",
            "wall": {"rows": 3, "cols": 3, "auto_fit": True, "page_interval_sec": 0},
            "ui": {"theme": "dark", "fullscreen": False},
        }
        self.down: set[str] = set()
        self.wrong: list[str] = []
        self.smart: SmartTile | None = SmartTile("s1", "Shop", "smart-1")
        self.forward: tuple[str, ...] = ()
        self.next_camera = 0
        for _ in range(CAMERAS):
            self.add()
        self.extra = {name: getattr(self, name) for name in EXTRA}

    def add(self) -> None:
        number, self.next_camera = self.next_camera, self.next_camera + 1
        url = f"rtsp://10.0.0.{number}/main"
        self.cameras.append(
            {
                "id": f"cam-{number}",
                "name": f"Camera {number}",
                "url": url,
                "sub_url": url.replace("main", "sub"),
            }
        )

    # -- its answers ----------------------------------------------------------

    def call(self, method: str, params: Any = None) -> Any:
        if "smart:" in repr(params):
            self.wrong.append(f"{method} names a SMARTV: {params}")
        if method == "config.get":
            return deepcopy(self.config)
        if method == "config.set":
            self.config.update(deepcopy(params))
            return {"ok": True}
        if method == "camera.list":
            return deepcopy(self.cameras)
        if method == "camera.set_positions":
            places = {entry["id"]: entry["wall_position"] for entry in params}
            for camera in self.cameras:
                if camera["id"] in places:
                    camera["wall_position"] = places[camera["id"]]
            return {"ok": True}
        if method == "camera.remove":
            self.cameras = [c for c in self.cameras if c["id"] != params["id"]]
            return {"ok": True}
        if method == "system.status":
            return {"version": "walk"}
        if method in ("camera.set_stream", "view.update", "view.release", "restream.watch"):
            return {}
        raise BackendOfflineError(method)

    def open_app(self) -> MainWindow:
        """As the app does when it starts."""
        win = MainWindow()
        win._load_from_backend()
        win.resize(1500, 900)
        win.show()
        win.restore_windows()
        return win

    # -- after each step ------------------------------------------------------

    def settle(self, walk: Walk) -> None:
        win = walk.win
        if self.smart is not None:
            place = win._smart_watch._places.get(self.smart.stream_id)
            if place is not None:
                self.smart = SmartTile(
                    "s1", "Shop", self.smart.key, tuple(place), self.smart.playing
                )
        self._tell_smart(win)
        for _ in range(2):  # the second one is not the first of its tile
            for reader in list(Reader.running):
                if reader.cam_id not in self.down:
                    reader.send()
            for wall in walk.walls:
                wall._flush_pending_frames()

    def _tell_smart(self, win: MainWindow) -> None:
        win._on_smart_tiles([self.smart] if self.smart else [], win._smart_watch.generation)
        if win._wall.smart_open is not None:
            cameras = tuple(c["id"] for c in self.cameras)
            forward = tuple(i for i in self.forward if i in cameras)
            win._on_smart_scene(SmartScene("s1", cameras, forward, True))

    def problems(self, walk: Walk) -> list[str]:
        found, self.wrong = self.wrong, []
        held = [r for wall in walk.walls for r in (*wall._readers.values(),)]
        held += [r for wall in walk.walls for r in wall._smart_readers.values()]
        lost = [r.cam_id for r in Reader.running if r not in held]
        if lost:
            found.append(f"video of {lost} is read for no window")
        stopped = [r.cam_id for r in held if r not in Reader.running]
        if stopped:
            found.append(f"a window waits for video of {stopped}, which was stopped")
        for wall in walk.shown_walls():
            for cell in walk.cells(wall):
                found += self._picture_problems(cell)
        saved = self.config["wall"]
        shown = (walk.win._wall._rows, walk.win._wall._cols)
        if (saved["rows"], saved["cols"]) != shown:
            found.append(f"the grid {shown} would open as {saved['rows']}x{saved['cols']}")
        return found

    def _picture_problems(self, cell) -> list[str]:
        if cell.camera is None or cell.camera.id in self.down or cell.width() < 160:
            return []
        want = _colour(cell.camera.id)
        middle = cell.rect().center()
        got = cell.grab(QRect(middle, QSize(3, 3))).toImage().pixelColor(1, 1)
        far = max(
            abs(want.red() - got.red()),
            abs(want.green() - got.green()),
            abs(want.blue() - got.blue()),
        )
        if far > 12:
            name = cell.camera.id
            return [f"the tile of {name} shows {got.name()}, its picture is {want.name()}"]
        return []

    # -- what happens at the recorder ------------------------------------------

    def smart_large(self, walk: Walk, rng: random.Random) -> None:
        """Open the SMARTV large, wherever its tile is."""
        wall_walk._live(walk)
        win = walk.win
        if self.smart is None or win._wall.solo:
            return
        place = next(p for p in win._wall._placement_list if p.cam_id == self.smart.tile_id)
        win._navigate_to_page(place.page)
        cell = next(c for c in win._wall._cells if c.tile_id == self.smart.tile_id)
        walk.mouse("mouseDClick", cell, cell.rect().center())

    def smart_changes(self, walk: Walk, rng: random.Random) -> None:
        """Switched on or off, played by somebody, or a camera comes forward."""
        kind = rng.randrange(4)
        if kind == 0:
            self.smart = None if self.smart else SmartTile("s1", "Shop", "smart-1")
        elif kind == 1 and self.smart is not None:
            self.smart = SmartTile(
                "s1", "Shop", "smart-1", self.smart.position, not self.smart.playing
            )
        else:
            ids = [c["id"] for c in self.cameras]
            self.forward = tuple(rng.sample(ids, min(len(ids), rng.randrange(4))))

    def camera_goes_or_returns(self, walk: Walk, rng: random.Random) -> None:
        camera = rng.choice(self.cameras)["id"]
        self.down ^= {camera}
        states = {c["id"]: "offline" if c["id"] in self.down else "streaming" for c in self.cameras}
        walk.win._on_poll_done(states, {}, {}, True)

    def changed_elsewhere(self, walk: Walk, rng: random.Random) -> None:
        """Another desktop, or the portal, adds or removes a camera."""
        if len(self.cameras) < 10 and rng.random() < 0.6:
            self.add()
        elif len(self.cameras) > 3:
            self.cameras.remove(rng.choice(self.cameras))
        walk.win._reload_in_background()


EXTRA = ("smart_large", "smart_changes", "camera_goes_or_returns", "changed_elsewhere")


@pytest.fixture
def play(
    qtbot, monkeypatch: pytest.MonkeyPatch, tmp_path
) -> Iterator[Callable[[Sequence[str]], tuple[int, list[str], list[str]]]]:
    """Runs steps in a new window; (steps done, what is wrong, the states)."""
    recorder: list[Recorder] = []

    class Client:
        _endpoint = endpoint = "unix:/nonexistent/wall-walk.sock"

        def __init__(self, endpoint: str | None = None, **_options: object) -> None:
            pass

        def is_online(self) -> bool:
            return True

        def call(self, method: str, params: Any = None, **_options: object) -> Any:
            return recorder[-1].call(method, params)

    for name, module in list(sys.modules.items()):
        if name.startswith("neurowatch.") and hasattr(module, "SyncIpcClient"):
            monkeypatch.setattr(module, "SyncIpcClient", Client)
    monkeypatch.setattr("neurowatch.widgets.video_wall.FrameReaderThread", Reader)
    # Its answers are given by the walk, at the same moment every time.
    monkeypatch.setattr("neurowatch.main._PollWorker.start", lambda _self: None)
    monkeypatch.setattr("neurowatch.main.SmartWatchWorker.start", lambda _self: None)
    made = 0

    def start(steps: Sequence[str]) -> tuple[int, list[str], list[str]]:
        nonlocal made
        made += 1
        monkeypatch.setattr(
            "neurowatch.main.layouts_path", lambda path=tmp_path / f"{made}.json": path
        )
        recorder.append(Recorder())
        Reader.running.clear()
        walk = Walk(recorder[-1].open_app(), recorder[-1])
        try:
            with walk:
                walk.settle()
                assert not walk.problems()
                return run(walk, steps)
        finally:
            wall_walk.close(walk.win)

    yield start
    Reader.running.clear()


def _judge(play, steps: Sequence[str]) -> None:
    done, found, _states = play(steps)
    if not found:
        return
    wrong = kind(found[0])

    def same(shorter: Sequence[str]) -> bool:
        return any(kind(problem) == wrong for problem in play(shorter)[1])

    fewest = shorten(steps[:done], same)
    _, still, _ = play(fewest)
    pytest.fail(
        "The video wall broke:\n  "
        + "\n  ".join(still or found)
        + f"\n\nThe fewest steps that do it ({len(fewest)} of {done}); add them to FOUND:\n    "
        + ",\n    ".join(f'"{step}"' for step in fewest)
    )


@pytest.mark.parametrize("seed", SEEDS)
def test_random_walks_never_break_the_wall(play, seed: int) -> None:
    _judge(play, make_steps(seed, STEPS, EXTRA))


@pytest.mark.parametrize("steps", FOUND.values(), ids=FOUND)
def test_what_failed_once_stays_fixed(play, steps: list[str]) -> None:
    _judge(play, steps)


def test_a_seed_does_the_same_thing_every_time(play) -> None:
    steps = make_steps(7, 40, EXTRA)
    first, second = play(steps), play(steps)
    assert first == second
    assert len(set(first[2])) > 8, "a walk that hardly changes anything proves nothing"


# -- found by walks, open until the wall is changed (2026-12-27) ----------------


@pytest.mark.xfail(strict=True, raises=AssertionError, reason="tiles are never smaller than 120x68")
def test_a_large_grid_in_a_small_window(qtbot) -> None:
    """Tiles lie over each other. Fixed: set ``TILES_NEED_ROOM`` to False."""
    wall = VideoWallWidget(viewer_client=None)
    qtbot.addWidget(wall)
    wall.set_grid(8, 8)
    wall.resize(700, 420)
    wall.show()
    wall._grid.activate()
    first, second = wall._cells[0].geometry(), wall._cells[1].geometry()
    assert not first.intersects(second)


@pytest.mark.xfail(strict=True, raises=AssertionError, reason="its 2nd click hits what is under it")
def test_a_double_click_closes_a_large_tile_and_opens_no_other(play, monkeypatch) -> None:
    large: list[str | None] = []

    def twice(walk: Walk, _steps: Sequence[str]) -> tuple[int, list[str], list[str]]:
        wall = walk.win._wall
        for _ in range(2):
            cell = walk.cells(wall)[0]
            walk.mouse("mouseDClick", cell, cell.rect().center())
            large.append(wall.solo_camera_id)
        return 0, [], []

    monkeypatch.setattr(sys.modules[__name__], "run", twice)
    play([])
    assert large[0] is not None
    assert large[1] is None, f"{large[0]} was closed and {large[1]} opened"


@pytest.mark.xfail(strict=True, raises=AssertionError, reason="the main window opens without it")
def test_open_full_screen_of_a_camera_in_an_extra_window(play, monkeypatch) -> None:
    """Fixed: set ``FULL_SCREEN_ONLY_FROM_ITS_WINDOW`` to False."""
    monkeypatch.setattr(wall_walk, "FULL_SCREEN_ONLY_FROM_ITS_WINDOW", False)
    _done, wrong, _states = play(["new_window:4606", "camera_list:4816"])
    assert not wrong
