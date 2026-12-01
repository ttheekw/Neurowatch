"""R3: the backend is killed (SIGKILL) under its supervisor.

Pass when recording is under way again within 20 s, no empty or unplayable file is
left behind (the segment being written when the process died is truncated, which the
muxer's output must still decode), and the index catches up with every file.
"""

from __future__ import annotations

import os
import signal
import time

from nwcore import media, recordings
from nwcore.sandbox import camera_entry, wait_for

RESTART_LIMIT_S = 20


def test_r3_a_killed_backend_is_back_recording_within_20_seconds(
    make_sandbox, make_camera, record_property
):
    box = make_sandbox()
    cams = [make_camera(box, f"k{i}") for i in range(2)]
    ids = ["cam0", "cam1"]
    box.write_config([camera_entry(i, i, c.url) for i, c in zip(ids, cams, strict=True)])
    supervisor = box.start(supervised=True)
    status = box.rpc("system.status")
    assert status["supervisor_pid"] == supervisor.proc.pid, status
    wait_for("both cameras recording", lambda: recordings.recording(box, ids), 60)
    time.sleep(25)
    before = {i: recordings.camera_files(box, i) for i in ids}
    assert all(before.values())

    victim = status["pid"]
    killed_wall, killed = time.time(), time.monotonic()
    os.kill(victim, signal.SIGKILL)

    def back() -> bool:
        if not box.rpc.answers():
            return False
        new = box.rpc("system.status")
        if new["pid"] == victim:
            return False
        return all(
            any(
                f.stat().st_mtime >= killed_wall and f.stat().st_size > 0
                for f in recordings.camera_files(box, i)
                if f not in before[i]
            )
            for i in ids
        )

    wait_for("recording again after the kill", back, RESTART_LIMIT_S + 20, 0.25)
    took = time.monotonic() - killed
    record_property("recording_again_after_s", round(took, 1))
    assert took <= RESTART_LIMIT_S, f"recording again {took:.1f}s after the kill"
    assert box.rpc("recording.status_all") == {"cam0": "recording", "cam1": "recording"}
    new_status = box.rpc("system.status")
    assert new_status["supervisor_pid"] == supervisor.proc.pid and supervisor.alive()
    time.sleep(20)

    for camera_id in ids:
        box.rpc("recording.stop", {"id": camera_id})
    time.sleep(3)
    for camera_id in ids:
        files = recordings.camera_files(box, camera_id)
        assert all(f.stat().st_size > 0 for f in files), f"{camera_id}: an empty file"
        truncated = before[camera_id][-1]  # the segment open when the process died
        whole = [f for f in files if f != truncated]
        assert not recordings.not_playable(whole), recordings.not_playable(whole)
        # The cut-off segment has no end header; what was written must still decode.
        assert media.decodes(truncated) is None or _only_truncation(media.decodes(truncated))
        wait_for(
            f"{camera_id}: the index to see every file",
            lambda c=camera_id: (
                not recordings.unindexed(
                    box, c, [f for f in recordings.camera_files(box, c) if f.stat().st_size > 0]
                )
            ),
            120,
            2,
        )


def _only_truncation(complaint: str) -> bool:
    """A file cut off by SIGKILL may end in a partial block; nothing else is acceptable."""
    text = complaint.lower()
    return "truncat" in text or "end of file" in text or "premature" in text
