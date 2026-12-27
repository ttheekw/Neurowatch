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
    extra: dict = {}  # noqa: RUF012

    def __init__(self, colours: dict[str, tuple[int, ...]]) -> None:
        self.colours = colours
        self.slowest = 0.0
        self.waiting: list[str] = []
        self.pictures = 0

    def open_app(self):  # type: ignore[no-untyped-def]
        from neurowatch.main import MainWindow

        win = MainWindow()
        win._load_from_backend()
        win.resize(1500, 900)
        win.show()
        win.restore_windows()
        return win

    def settle(self, walk) -> None:  # type: ignore[no-untyped-def]
        from PySide6.QtTest import QTest

        started = time.monotonic()
        while True:
            QTest.qWait(20)
            self.waiting = self._late(walk, started)
            took = time.monotonic() - started
            if not self.waiting or took > PICTURE_LIMIT_S:
                break
        self.slowest = max(self.slowest, took)

    def _late(self, walk, since: float) -> list[str]:  # type: ignore[no-untyped-def]
        late = []
        for wall in walk.shown_walls():
            for cell in walk.cells(wall):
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
        for wall in walk.shown_walls():
            wall._flush_pending_frames()
            for cell in walk.cells(wall):
                if cell.camera is None or cell.width() < 160 or self.waiting:
                    continue
                at = QRect(cell.rect().center(), QSize(3, 3))
                got = cell.grab(at).toImage().pixelColor(1, 1).getRgb()[:3]
                want = self.colours[cell.camera.id]
                self.pictures += 1
                if max(abs(a - b) for a, b in zip(got, want, strict=True)) > 45:
                    found.append(f"the tile of {cell.camera.id} shows {got}, its camera {want}")
        return found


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
    steps = options.steps.split(",") if options.steps else wall_walk.make_steps(options.seed, 5000)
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
                "pictures": host.pictures,
                "menus_opened": walk.menus_opened,
            }
        )
    )
    return 0


if __name__ == "__main__":
    sys.exit(main())
