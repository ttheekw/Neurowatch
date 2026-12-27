"""The real desktop window, used at random against a sandbox's recorder.

Run by ``test_r12_wall_walk.py`` in its own process, with the sandbox's
environment (``NW_IPC_ENDPOINT``)::

    python ui_walk.py --seed 1 --seconds 130 --cameras cam0=208,32,32 ... --out result.json

Every step waits until each camera on screen shows new pictures of its own, and
one shown alone its main stream.
"""

from __future__ import annotations

import argparse
import faulthandler
import json
import logging
import os
import sys
import time
from pathlib import Path

os.environ["QT_QPA_PLATFORM"] = "offscreen"
os.environ["NW_SERVICE"] = "external"
os.environ["NW_UI_INSTANCE"] = f"neurowatch-ui-walk-{os.getpid()}"
ROOT = Path(__file__).resolve().parents[3]
sys.path[:0] = [str(ROOT / "ui"), str(ROOT / "tests" / "ui")]

from PySide6.QtCore import QRect, QSize  # noqa: E402
from PySide6.QtWidgets import QApplication  # noqa: E402

#: Until every tile on screen has new pictures of the right stream.
PICTURE_LIMIT_S = 15
MAIN_WIDTH = 640
#: A step that takes longer has frozen the app: every thread's place is printed.
FROZEN_S = 45


class Host:
    may_remove = False  # its recording is what is judged

    def __init__(self, colours: dict[str, tuple[int, ...]]) -> None:
        self.colours = colours
        self.extra = {"smart_in_a_window": self.smart_in_a_window, "play_smart": self.play_smart}
        self.smart_seen = 0
        self.smart_played = 0
        self.smart_as_video = 0
        self.slowest = 0.0
        self.slowest_what: list[str] = []
        self.waiting: list[str] = []
        self.pictures = 0
        self.held: tuple[int, set[str]] = (0, set())

    def open_app(self):  # type: ignore[no-untyped-def]
        from neurowatch.main import MainWindow

        win = MainWindow()
        win._load_from_backend()
        win.resize(1500, 900)
        win.show()
        win.restore_windows()
        return win

    def smart_in_a_window(self, walk, _rng) -> None:  # type: ignore[no-untyped-def]
        """The SMARTV goes to an extra window and is opened large there: the
        recorder says which cameras, and they show there."""
        from PySide6.QtTest import QTest

        win = walk.win
        win._exit_solo()
        until = time.monotonic() + PICTURE_LIMIT_S
        while not win._smart_tiles and time.monotonic() < until:
            QTest.qWait(20)
        assert win._smart_tiles, "the recorder lists no SMARTV"
        tile_id = next(iter(win._smart_tiles))
        if win._holder_of(tile_id) is None:
            win._navigate_to_page(win._wall._placements[tile_id].page)
            if not win._detached:
                win._on_grid_changed(2, 2)  # four cameras and it: two pages
                win._open_detached_window(win._wall._placements[tile_id].page)
            else:
                if not win._main_wall_cameras():  # it is the last tile here, which stays
                    win._move_camera(next(iter(self.colours)), None)
                win._move_camera(tile_id, win._detached[0])
        window = win._holder_of(tile_id)
        assert window is not None, "the SMARTV did not move"
        window.exit_single_view()
        window.showNormal()
        window.go_to_page(window.wall._placements[tile_id].page)
        opened = time.monotonic()
        window.wall.smart_expand_requested.emit(tile_id)
        while not self._cameras_shown(window.wall) and time.monotonic() < opened + PICTURE_LIMIT_S:
            if window.wall._smart_live and self._smart_new(window.wall, tile_id, opened):
                self.smart_as_video += 1  # the recorder's own picture, large
                return
            QTest.qWait(20)
        shown = self._cameras_shown(window.wall)
        assert shown == set(self.colours), f"SMARTV large in a window shows {sorted(shown)}"
        self.smart_seen += 1

    def play_smart(self, walk, _rng) -> None:  # type: ignore[no-untyped-def]
        """Play or Stop in the SMARTV's tile; :meth:`settle` waits for its
        pictures, in this step and every later one while it is on screen."""
        for tile_id, tile in walk.win._smart_tiles.items():
            walk.win._play_smart(tile_id, not tile.play)

    @staticmethod
    def _smart_new(wall, tile_id: str, since: float) -> bool:  # type: ignore[no-untyped-def]
        return bool(wall._smart_frame_at.get(tile_id, 0) > since)

    @staticmethod
    def _cameras_shown(wall) -> set[str]:  # type: ignore[no-untyped-def]
        return {c.camera.id for c in wall._cells if not c.isHidden() and c.camera is not None}

    def settle(self, walk) -> None:  # type: ignore[no-untyped-def]
        from PySide6.QtTest import QTest

        started = time.monotonic()
        self.empty: set[str] = set()
        # None after the app opened: every tile waits for a first picture.
        held = self.held[1] if self.held[0] == id(walk.win) else set()
        while True:
            QTest.qWait(20)
            self.empty |= self._empty_tiles(walk) & held
            before, self.waiting = self.waiting, self._late(walk, started)
            took = time.monotonic() - started
            if not self.waiting and took > self.slowest:
                self.slowest_what = [*walk.done[-1:], *before]
            if not self.waiting or took > PICTURE_LIMIT_S:
                break
        self.slowest = max(self.slowest, took)
        self.held = (id(walk.win), self._pictures(walk))

    @staticmethod
    def _empty_tiles(walk) -> set[str]:  # type: ignore[no-untyped-def]
        """Cameras whose tile shows nothing: wrong if a window had a picture."""
        return {
            cell.camera.id
            for wall in walk.shown_walls()
            for cell in walk.cells(wall)
            if cell.camera is not None and cell._pixmap is None
        }

    @staticmethod
    def _pictures(walk) -> set[str]:  # type: ignore[no-untyped-def]
        """Cameras the window that holds them has a picture of."""
        return {c.id for w in walk.walls for c in w._cameras if c.id in w._last_frame_by_id}

    def _late(self, walk, since: float) -> list[str]:  # type: ignore[no-untyped-def]
        late = []
        for wall in walk.shown_walls():
            if wall.smart_open is not None and not wall._scene_shown:
                late.append("the SMARTV opened large shows no cameras")
            for cell in walk.cells(wall):
                video = wall.smart_made is not None
                if cell.smart is not None and (cell.smart.play or video) and not wall._scene_shown:
                    if not self._smart_new(wall, cell.smart.tile_id, since) or cell.shows_card:
                        late.append("the SMARTV played in its tile shows no new picture")
                    self.smart_played += 1
                if cell.camera is None:
                    continue
                name = cell.camera.id
                if wall._last_frame_at.get(name, 0) <= since:
                    late.append(f"{name} shows no new picture")
                elif wall.solo_camera_id == name and name not in wall._view_stream:
                    width = wall._last_frame_by_id[name][1]
                    if width != MAIN_WIDTH:
                        late.append(f"{name} is alone but shows its small stream ({width})")
        return late

    def problems(self, walk) -> list[str]:  # type: ignore[no-untyped-def]
        found = [f"after {PICTURE_LIMIT_S} s: {text}" for text in self.waiting]
        found += [f"{name} opened on an empty tile" for name in sorted(self.empty)]
        for wall in walk.shown_walls():
            wall._flush_pending_frames()
            for cell in walk.cells(wall):
                if cell.camera is None or self.waiting:
                    continue
                if cell.width() < 160 or cell.height() < 90:
                    continue  # its labels cover the middle
                at = QRect(cell.rect().center(), QSize(3, 3))
                got = cell.grab(at).toImage().pixelColor(1, 1).getRgb()[:3]
                want = self.colours[cell.camera.id]
                self.pictures += 1
                if max(abs(a - b) for a, b in zip(got, want, strict=True)) > 45:
                    found.append(
                        f"the tile of {cell.camera.id} shows {got}, its camera {want}"
                        f" ({self._about(wall, cell)})"
                    )
        return found

    @staticmethod
    def _about(wall, cell) -> str:  # type: ignore[no-untyped-def]
        """What explains a wrong picture that comes once in many walks."""
        age = time.monotonic() - wall._last_frame_at.get(cell.camera.id, 0)
        return (
            f"{wall._rows}x{wall._cols}, {len(wall._cells)} tiles, alone {wall.solo}, "
            f"SMARTV open {wall.smart_open}, live {wall._smart_live}, cameras {wall._scene_shown}, "
            f"tile {cell.width()}x{cell.height()} {cell._status}, "
            f"painted {cell._pixmap is not None}, newest {age:.2f} s old, "
            f"waiting {cell.camera.id in wall._pending_frames}"
        )


def main() -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("--seed", type=int, required=True)
    parser.add_argument("--seconds", type=float, required=True)
    parser.add_argument("--steps", default="", help="exactly these, comma-separated")
    parser.add_argument("--cameras", nargs="+", required=True)
    parser.add_argument("--out", type=Path, required=True)
    options = parser.parse_args()
    logging.basicConfig(level=logging.INFO, stream=sys.stdout, format="%(asctime)s %(message)s")
    app = QApplication([])
    import wall_walk

    from neurowatch.theme import apply_app_theme

    apply_app_theme(app)
    colours = {}
    for entry in options.cameras:
        name, _, colour = entry.partition("=")
        colours[name] = tuple(int(part) for part in colour.split(","))
    host = Host(colours)
    first = ["smart_in_a_window:0", "tiles_or_one_video:0", "smart_in_a_window:0"]
    first += ["tiles_or_one_video:0", "play_smart:0", "smart_in_a_window:0"]
    steps = options.steps.split(",") if options.steps else first
    if not options.steps:
        steps += wall_walk.make_steps(options.seed, 5000, tuple(host.extra))
    until = time.monotonic() + options.seconds
    found: list[str] = []
    walk = wall_walk.Walk(host.open_app(), host)
    with walk:
        walk.settle()
        found = [*walk.problems(), *host.problems(walk)]
        for step in steps:
            if found or time.monotonic() > until:
                break
            print("step", step, flush=True)
            faulthandler.dump_traceback_later(FROZEN_S, exit=True)
            found = walk.step(step)
        faulthandler.dump_traceback_later(FROZEN_S, exit=True)
        wall_walk.close(walk.win)
        faulthandler.cancel_dump_traceback_later()
    options.out.write_text(
        json.dumps(
            {
                "problems": found,
                "steps": walk.done,
                "slowest_s": round(host.slowest, 2),
                "slowest_what": host.slowest_what,
                "pictures": host.pictures,
                "smart_in_a_window": host.smart_seen,
                "smart_played": host.smart_played,
                "smart_as_video": host.smart_as_video,
                "menus_opened": walk.menus_opened,
            }
        )
    )
    return 0


if __name__ == "__main__":
    sys.exit(main())
