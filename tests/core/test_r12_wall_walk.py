"""R12: the real desktop window is used at random while the recorder records.

Four cameras with a main and a small stream, each in a colour of its own, and a
SMARTV. For over two minutes the window gets seeded random use (grids, pages,
extra windows, full screen, layouts, the app closed and opened: the actions of
``tests/ui/wall_walk.py``). Pass when after every step the wall is whole and
each camera on screen shows new pictures of its own, as does the SMARTV while it
is played in its tile, and meanwhile no recording
has a gap over 2 s and every file plays.

    NW_WALK_SEEDS=7 uv run pytest tests/core/test_r12_wall_walk.py

walks another way; a failure prints the steps.
"""

from __future__ import annotations

import json
import os
import subprocess
import sys
import time
from pathlib import Path

from nwcore import recordings
from nwcore.sandbox import camera_entry, wait_for

GAP_LIMIT_MS = 2000
WALK_SECONDS = 130
FEWEST_STEPS = 25
SEED = int(os.environ.get("NW_WALK_SEEDS", "1").partition("-")[0])
# The rings of pictures are one namespace on the computer: names of our own.
COLOURS = {
    f"r12-{os.getpid()}-{number}": colour
    for number, colour in enumerate(
        [(200, 40, 40), (40, 170, 40), (50, 60, 210), (210, 190, 50)],
    )
}
SCRIPT = Path(__file__).parent / "nwcore" / "ui_walk.py"


def _pattern(colour: tuple[int, int, int]) -> str:
    red, green, blue = colour
    return f"solid-color foreground-color={0xFF000000 | red << 16 | green << 8 | blue}"


def test_r12_random_use_of_the_wall_costs_no_picture_and_no_recording(
    make_sandbox, make_camera, record_property
):
    # As a desktop starts it: headless, it keeps no pictures for an app.
    box = make_sandbox(extra_env={"NW_HEADLESS": "0"})
    entries = []
    for number, (name, colour) in enumerate(COLOURS.items()):
        pattern = _pattern(colour)
        main = make_camera(box, f"{number}-main", pattern=pattern)
        sub = make_camera(box, f"{number}-sub", pattern=pattern, width=320, height=180, kbps=150)
        entry = camera_entry(name, f"Camera {number}", main.url)
        entry["sub_url"] = sub.url
        entries.append(entry)
    smart = {"id": f"shop-{os.getpid()}", "name": "Shop", "kind": "smart", "path": "shop"}
    smart["wall"] = {"shown": True}
    box.write_config(entries, extra={"restream": {"streams": [smart]}})
    backend = box.start()
    ids = list(COLOURS)
    wait_for("every camera recording", lambda: recordings.recording(box, ids), 60)
    started = time.monotonic()

    out = box.root / "walk.json"
    cameras = [f"{name}={','.join(map(str, colour))}" for name, colour in COLOURS.items()]
    with (box.root / "ui.log").open("wb") as log:
        done = subprocess.run(
            [
                *(sys.executable, str(SCRIPT), "--seed", str(SEED)),
                *("--seconds", str(WALK_SECONDS), "--out", str(out), "--cameras", *cameras),
            ],
            env={**box.env(), "PYTHONFAULTHANDLER": "1"},
            stdout=log,
            stderr=subprocess.STDOUT,
            timeout=WALK_SECONDS + 90,
        )
    tail = (box.root / "ui.log").read_text(errors="replace")[-3000:]
    assert done.returncode == 0 and out.exists(), f"the app ended with {done.returncode}:\n{tail}"
    walk = json.loads(out.read_text())
    record_property("steps", len(walk["steps"]))
    record_property("pictures_checked", walk["pictures"])
    record_property("slowest_new_picture_s", walk["slowest_s"])
    record_property("slowest_after", walk["slowest_what"])
    record_property("smart_in_a_window", walk["smart_in_a_window"])
    record_property("smart_played", walk["smart_played"])
    record_property("smart_as_video", walk["smart_as_video"])
    record_property("menus_opened", sorted(set(walk["menus_opened"])))
    assert not walk["problems"], (
        "\n".join(walk["problems"]) + "\n\nafter these steps:\n" + ",".join(walk["steps"])
    )
    # Opened large both ways: its cameras' tiles (played or not), and one video.
    assert walk["smart_in_a_window"] >= 2 and walk["smart_played"] >= 1
    assert walk["smart_as_video"] >= 1
    assert len(walk["steps"]) >= FEWEST_STEPS and walk["pictures"] > FEWEST_STEPS

    # Recording never noticed.
    time.sleep(max(0, started + WALK_SECONDS + 5 - time.monotonic()))
    assert backend.alive(), box.log_text()[-3000:]
    assert recordings.recording(box, ids), box.recording_states()
    for name in ids:
        box.rpc("recording.stop", {"id": name})
    time.sleep(3)
    for name in ids:
        files = recordings.camera_files(box, name)
        assert not recordings.not_playable(files), recordings.not_playable(files)
        wait_for(
            f"{name}'s segments indexed",
            lambda c=name, f=files: not recordings.unindexed(box, c, f),
            45,
        )
        rows = box.indexed(name)
        gaps = recordings.gaps_ms(rows)
        record_property(f"cam{ids.index(name)}_max_gap_ms", max(gaps, default=0))
        assert len(files) >= 2 and gaps and max(gaps) < GAP_LIMIT_MS, f"{name}: gaps (ms) {gaps}"
        recorded = max(r["end_ts"] for r in rows if r.get("end_ts")) - min(
            r["start_ts"] for r in rows
        )
        assert recorded > WALK_SECONDS * 1000, f"{name}: only {recorded / 1000:.0f} s recorded"
