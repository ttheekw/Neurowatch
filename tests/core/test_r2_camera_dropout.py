"""R2: a camera's source stops, then returns.

Pass when the camera is reported not streaming while it is away, recording is again
under way within 15 s of its return, and no empty or unplayable file is left behind.
A second camera that never drops keeps its footage gapless throughout.
"""

from __future__ import annotations

import time

from nwcore import recordings
from nwcore.sandbox import camera_entry, wait_for

RETURN_LIMIT_S = 15


def test_r2_a_camera_that_drops_out_is_recorded_again_within_15_seconds(
    make_sandbox, make_camera, record_property
):
    box = make_sandbox()
    flaky = make_camera(box, "flaky")
    steady = make_camera(box, "steady")
    box.write_config(
        [camera_entry("flaky", "Flaky", flaky.url), camera_entry("steady", "Steady", steady.url)]
    )
    box.start()
    wait_for("both cameras recording", lambda: recordings.recording(box, ["flaky", "steady"]), 60)
    time.sleep(20)

    flaky.stop()
    gone = time.monotonic()
    offline = wait_for(
        "the dropped camera to be reported not streaming",
        lambda: box.rpc("camera.status_all").get("flaky") == "offline",
        90,
        1,
    )
    record_property("reported_offline_after_s", round(time.monotonic() - gone, 1))
    # Away for a minute at least: the recorder's retry pause has grown to its longest by then.
    time.sleep(max(0, 70 - (time.monotonic() - gone)))

    flaky.start()
    back_wall, back = time.time(), time.monotonic()

    def writing_again():
        return [
            f
            for f in recordings.camera_files(box, "flaky")
            if f.stat().st_mtime >= back_wall and f.stat().st_size > 0
        ]

    wait_for("recording again after the camera returned", writing_again, 90, 0.5)
    recovered = time.monotonic() - back
    record_property("recording_again_after_s", round(recovered, 1))
    assert recovered <= RETURN_LIMIT_S, (
        f"recording again {recovered:.1f}s after the camera returned"
    )
    assert box.rpc("recording.status_all")["flaky"] == "recording"
    time.sleep(20)

    for camera_id in ("flaky", "steady"):
        box.rpc("recording.stop", {"id": camera_id})
    time.sleep(3)
    for camera_id in ("flaky", "steady"):
        files = recordings.camera_files(box, camera_id)
        empty = [str(f) for f in files if f.stat().st_size == 0]
        assert not empty, f"{camera_id}: empty files {empty}"
        assert not recordings.not_playable(files), recordings.not_playable(files)
    wait_for(
        "steady camera indexed",
        lambda: not recordings.unindexed(box, "steady", recordings.camera_files(box, "steady")),
        45,
    )
    gaps = recordings.gaps_ms(box.indexed("steady"))
    assert all(g < 2000 for g in gaps), f"the steady camera's gaps: {gaps}"
    assert offline
