"""R10: the recording folder stops being writable while the camera is fine.

Before 2026-12-04 a drive that could not be written (read-only after an error, a
permission changed, full) made the camera flicker between "recording" and
"reconnecting" and at last read *offline*: the camera was blamed, and "Recording failed"
could never be raised.

Pass when, within three minutes of the folder becoming unwritable, the camera still
reads as streaming while its recording reads "failed", a "Recording failed" event says
the drive cannot be written, and recording is under way again within 60 s of the folder
being writable again. A second camera with its own folder is recorded gapless throughout.
"""

from __future__ import annotations

import os
import stat
import time

import pytest
from nwcore import recordings
from nwcore.sandbox import camera_entry, wait_for

FAILED_LIMIT_S = 180
RETURN_LIMIT_S = 60


def _folders(root):
    return [root, *(p for p in root.rglob("*") if p.is_dir())]


def test_r10_a_drive_that_cannot_be_written_is_told_as_that_and_recorded_again(
    make_sandbox, make_camera, record_property
):
    if os.geteuid() == 0:
        pytest.skip("root writes to a read-only folder")
    box = make_sandbox()
    blocked = make_camera(box, "blocked")
    steady = make_camera(box, "steady")
    box.write_config(
        [
            camera_entry("blocked", "Blocked", blocked.url),
            camera_entry("steady", "Steady", steady.url),
        ]
    )
    box.start()
    wait_for("both cameras recording", lambda: recordings.recording(box, ["blocked", "steady"]), 60)
    time.sleep(10)

    camera_root = box.rec / "blocked"
    for folder in _folders(camera_root):
        folder.chmod(stat.S_IRUSR | stat.S_IXUSR)
    try:
        locked = time.monotonic()
        wait_for(
            "the recording to read as failed",
            lambda: box.rpc("recording.status_all").get("blocked") == "failed",
            FAILED_LIMIT_S,
            1,
        )
        record_property("failed_after_s", round(time.monotonic() - locked, 1))
        assert box.rpc("camera.status_all").get("blocked") in ("streaming", "connecting"), (
            "the camera itself is fine and must not be blamed"
        )

        def told():
            events = box.rpc("events.list", {"limit": 50}).get("events", [])
            return [
                e
                for e in events
                if e.get("kind") == "recording_failed"
                and "cannot be written" in (e.get("detail") or "")
            ]

        event = wait_for("a Recording failed event that says why", told, 30, 1)[0]
        record_property("event_detail", event["detail"][:120])
        assert not [
            e
            for e in box.rpc("events.list", {"limit": 50}).get("events", [])
            if e.get("kind") == "camera_offline"
        ], "no camera went offline"
    finally:
        for folder in _folders(camera_root):
            folder.chmod(stat.S_IRWXU)

    back_wall, back = time.time(), time.monotonic()

    def writing_again():
        return [
            f
            for f in recordings.camera_files(box, "blocked")
            if f.stat().st_mtime >= back_wall and f.stat().st_size > 0
        ]

    wait_for("recording again once the folder can be written", writing_again, 120, 0.5)
    recovered = time.monotonic() - back
    record_property("recording_again_after_s", round(recovered, 1))
    assert recovered <= RETURN_LIMIT_S, f"recording again {recovered:.1f}s after it was writable"
    wait_for(
        "the recording to read as recording again",
        lambda: box.rpc("recording.status_all").get("blocked") == "recording",
        120,
        1,
    )

    for camera_id in ("blocked", "steady"):
        box.rpc("recording.stop", {"id": camera_id})
    time.sleep(3)
    wait_for(
        "steady camera indexed",
        lambda: not recordings.unindexed(box, "steady", recordings.camera_files(box, "steady")),
        45,
    )
    gaps = recordings.gaps_ms(box.indexed("steady"))
    assert all(g < 2000 for g in gaps), f"the steady camera's gaps: {gaps}"
