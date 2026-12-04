"""R9: a camera goes on sending video, but no keyframe any more.

What happened to a recorder on 2026-12-04: one camera's stream could no longer be
parsed into keyframes. The camera read "recording" for six hours, nothing was written,
and the recorder's memory grew by the camera's bit rate until it held 6 GB.

Pass when, within 90 s of the keyframes stopping, the camera no longer reads
"recording" (its connection failed with the reason and is being opened again), the
recorder's memory stays bounded while the fault lasts, recording is under way again
within 60 s of the keyframes returning, and no empty or unplayable file is left. A
second camera that never faults keeps its footage gapless throughout.
"""

from __future__ import annotations

import time
from pathlib import Path

from nwcore import recordings
from nwcore.sandbox import camera_entry, wait_for

NOTICED_LIMIT_S = 90
RETURN_LIMIT_S = 60
# The faulty camera sends some 2 Mbit/s: unbounded, three minutes of it are 45 MB.
MEMORY_LIMIT_MB = 30


def held_mb(pid: int) -> float:
    """Anonymous memory and swap of a process: what it holds, not what it maps."""
    held = 0
    for line in Path(f"/proc/{pid}/status").read_text().splitlines():
        if line.startswith(("RssAnon:", "VmSwap:")):
            held += int(line.split()[1])
    return held / 1024


def test_r9_a_camera_without_keyframes_is_noticed_bounded_and_recorded_again(
    make_sandbox, make_camera, record_property
):
    box = make_sandbox()
    faulty = make_camera(box, "faulty", kbps=2000, pattern="snow")
    steady = make_camera(box, "steady")
    box.write_config(
        [camera_entry("faulty", "Faulty", faulty.url), camera_entry("steady", "Steady", steady.url)]
    )
    backend = box.start()
    wait_for("both cameras recording", lambda: recordings.recording(box, ["faulty", "steady"]), 60)
    time.sleep(20)
    before_mb = held_mb(backend.proc.pid)

    faulty.stop_keyframes()
    stopped = time.monotonic()
    wait_for(
        "the camera without keyframes to stop reading as recording",
        lambda: box.rpc("recording.status_all").get("faulty") != "recording",
        NOTICED_LIMIT_S,
        1,
    )
    noticed = time.monotonic() - stopped
    record_property("noticed_after_s", round(noticed, 1))
    assert box.rpc("camera.status_all").get("faulty") != "recording_ready"
    assert "No complete picture (keyframe) from camera" in box.log_text()

    # Three minutes of the fault: the connection is retried, nothing piles up.
    peak_mb = before_mb
    while time.monotonic() - stopped < 180:
        time.sleep(5)
        peak_mb = max(peak_mb, held_mb(backend.proc.pid))
        assert box.rpc("recording.status_all").get("faulty") != "recording"
    record_property("memory_before_mb", round(before_mb, 1))
    record_property("memory_peak_mb", round(peak_mb, 1))
    assert peak_mb - before_mb < MEMORY_LIMIT_MB, (
        f"memory grew from {before_mb:.0f} to {peak_mb:.0f} MB while the camera sent no keyframes"
    )
    assert backend.alive()

    faulty.send_keyframes()
    back_wall, back = time.time(), time.monotonic()

    def writing_again():
        return [
            f
            for f in recordings.camera_files(box, "faulty")
            if f.stat().st_mtime >= back_wall and f.stat().st_size > 0
        ]

    wait_for("recording again after the keyframes returned", writing_again, 120, 0.5)
    recovered = time.monotonic() - back
    record_property("recording_again_after_s", round(recovered, 1))
    assert recovered <= RETURN_LIMIT_S, (
        f"recording again {recovered:.1f}s after the keyframes returned"
    )
    wait_for(
        "the camera to read as recording again",
        lambda: box.rpc("recording.status_all").get("faulty") == "recording",
        90,
        1,
    )
    time.sleep(10)

    for camera_id in ("faulty", "steady"):
        box.rpc("recording.stop", {"id": camera_id})
    time.sleep(3)
    for camera_id in ("faulty", "steady"):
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
