"""R6: a plugin crashes, hangs and floods results while recording runs.

Pass when recording is uninterrupted throughout: the same backend process, every camera
still ``recording``, fresh footage on disk, and no gap above 2 s in the index at the end.
The plugin is a small daemon built on the Python SDK and its bridge
(``nwcore/hostile_plugin.py``); it is bound to both cameras.
"""

from __future__ import annotations

import contextlib
import os
import signal
import subprocess
import sys
import time
from pathlib import Path

import pytest
from nwcore import recordings
from nwcore.sandbox import REPO, camera_entry, wait_for

IDS = ["cam0", "cam1"]


def _bridge() -> Path:
    path = Path(
        os.environ.get("NW_CORE_BRIDGE") or REPO / "target" / "debug" / "nw-analytics-bridge"
    )
    if not path.exists():
        pytest.fail(f"{path} is missing: cargo build -p nw-analytics-sdk --bin nw-analytics-bridge")
    return path


def test_r6_a_crashing_hanging_flooding_plugin_never_stops_recording(
    make_sandbox, make_camera, record_property
):
    box = make_sandbox()
    cams = [make_camera(box, f"p{i}") for i in range(2)]
    box.write_config([camera_entry(i, i, c.url) for i, c in zip(IDS, cams, strict=True)])
    backend = box.start()
    pid = box.rpc("system.status")["pid"]
    wait_for("both cameras recording", lambda: recordings.recording(box, IDS), 60)

    mode = box.root / "mode"
    mode.write_text("ok")
    sock = box.root / "p.sock"
    daemons: list[subprocess.Popen[bytes]] = []

    def start_daemon() -> None:
        env = dict(os.environ, PYTHONPATH=str(REPO / "sdk" / "python"))
        daemons.append(
            subprocess.Popen(
                [
                    sys.executable,
                    str(Path(__file__).parent / "nwcore" / "hostile_plugin.py"),
                    "--listen",
                    f"unix:{sock}",
                    "--identity",
                    str(box.root / "p.key"),
                    "--mode-file",
                    str(mode),
                    "--bridge",
                    str(_bridge()),
                ],
                env=env,
                stdout=subprocess.DEVNULL,
                stderr=(box.root / "plugin.log").open("ab"),
                start_new_session=True,
            )
        )
        wait_for("the plugin's socket", sock.exists, 30, 0.2)

    def server() -> dict | None:
        return next(
            (s for s in box.rpc("plugins.status")["plugins"] if s["id"] == "core.hostile"), None
        )

    try:
        start_daemon()
        added = box.rpc("plugins.add", {"address": f"unix:{sock}"})
        assert added["id"] == "core.hostile", added
        shown = wait_for(
            "the plugin's signed manifest", lambda: (server() or {}).get("manifest"), 30
        )
        box.rpc(
            "plugins.approve",
            {"server": "core.hostile", "public_key": shown["identity"]["public_key"]},
        )
        settings = box.rpc("plugins.get")
        settings["bindings"] = [
            {"server": "core.hostile", "camera_id": c, "enabled": True, "config": {}} for c in IDS
        ]
        box.rpc("plugins.set", settings)

        def receiving() -> bool:
            views = list(((server() or {}).get("bindings") or {}).values())
            return bool(views) and all(v.get("sent", 0) > 0 for v in views)

        wait_for("the plugin to be sent pictures", receiving, 60, 1)

        def unbroken(label: str) -> None:
            assert backend.alive() and box.rpc("system.status")["pid"] == pid, f"{label}: restarted"
            assert box.recording_states() == dict.fromkeys(IDS, "recording"), label
            for camera_id in IDS:
                age = recordings.newest_age(recordings.camera_files(box, camera_id))
                assert age < 15, f"{label}: {camera_id}'s newest footage is {age:.0f}s old"

        def phase(label: str, word: str, seconds: float) -> None:
            mode.write_text(word)
            end = time.monotonic() + seconds
            while time.monotonic() < end:
                time.sleep(2)
                assert box.rpc.answers(), f"{label}: the recorder stopped answering"
            unbroken(label)

        phase("flood", "flood", 30)
        events = box.rpc("events.list", {"limit": 50})
        record_property("events_listed_during_flood", len(events.get("events", [])))
        phase("hang", "hang", 30)
        phase("crash", "crash", 30)
        crashes = (
            (box.root / "crashes").read_text().count("crash")
            if (box.root / "crashes").exists()
            else 0
        )
        record_property("plugin_crashes", crashes)
        # The recorder starts a crashed plugin again after a growing pause: one crash in the
        # phase is enough to have tested a plugin that dies; more is a loop.
        assert crashes >= 1, "the plugin never crashed: nothing tested"
        phase("recovered", "ok", 10)
    finally:
        for daemon in daemons:
            # The daemon is the bridge's parent and a group of its own: the bridge and the
            # plugin sessions it started go with it.
            with contextlib.suppress(ProcessLookupError):
                os.killpg(daemon.pid, signal.SIGKILL)

    for camera_id in IDS:
        box.rpc("recording.stop", {"id": camera_id})
    time.sleep(3)
    for camera_id in IDS:
        files = recordings.camera_files(box, camera_id)
        wait_for(
            f"{camera_id} indexed",
            lambda c=camera_id, f=files: not recordings.unindexed(box, c, f),
            60,
        )
        gaps = recordings.gaps_ms(box.indexed(camera_id))
        record_property(f"{camera_id}_max_gap_ms", max(gaps, default=0))
        assert all(g < 2000 for g in gaps), f"{camera_id}: gaps {gaps}"
