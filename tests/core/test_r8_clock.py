"""R8: the clock moves.

Unprivileged tests cannot set the system clock, so two stand-ins are used, both on the
real recorder:

* ``LD_PRELOAD`` shim (``nwcore/faketime.c``, Linux only) that steps the recorder's own
  wall clock +3 minutes, then -3 minutes, then back, while it records and is linked to
  the fake cloud. Kernel file times and monotonic clocks do not move, as when someone sets
  the clock. Recording must go on (same process, fresh footage, playable, indexed) and the
  link must be back within 60 s each time without reconnecting over and over.
* a ``TZ`` rule that moves local time forward an hour across midnight while recording
  (a daylight saving change at 23:59 local): segments after it go into the next day's
  folder and are indexed.

Not covered here: the clock stepping while a segment file is opened or the machine's time
zone changing under a long run; ``CloudClock`` (``cloud/link/clock.rs``) has unit tests for
the clock logic itself.
"""

from __future__ import annotations

import shutil
import subprocess
import time
from datetime import UTC, datetime, timedelta
from pathlib import Path

import pytest
from nwcore import recordings
from nwcore.harness import IDS, Harness
from nwcore.sandbox import camera_entry, wait_for

SHIM = Path(__file__).parent / "nwcore" / "faketime.c"


def test_r8_the_recorders_clock_stepped_three_minutes_each_way(
    make_sandbox, make_camera, fake_cloud, record_property
):
    if shutil.which("cc") is None or not __import__("sys").platform.startswith("linux"):
        pytest.skip("needs a C compiler and Linux for the clock shim")
    cloud = fake_cloud
    box = make_sandbox(
        extra_env={"NW_CLOUD_ENDPOINT": cloud.url, "NW_CLOUD_DEV_ALLOW_LOOPBACK_HTTP": "1"}
    )
    library, offset = box.root / "libnwtime.so", box.root / "offset"
    subprocess.run(["cc", "-shared", "-fPIC", "-O2", "-o", str(library), str(SHIM)], check=True)
    offset.write_text("0")
    box.extra_env.update(LD_PRELOAD=str(library), NW_FAKETIME_FILE=str(offset))
    cams = [make_camera(box, f"t{i}") for i in range(2)]
    box.write_config([camera_entry(i, i, c.url) for i, c in zip(IDS, cams, strict=True)])
    backend = box.start()
    pid = box.rpc("system.status")["pid"]
    wait_for("both cameras recording", lambda: recordings.recording(box, IDS), 60)
    assert (
        box.rpc(
            "cloud.begin",
            {"enrollment_code": cloud.enrollment_code, "display_label": "clock test"},
            timeout=60,
        )["phase"]
        == "linked"
    )
    h = Harness(box, cloud, pid)
    wait_for(
        "connected with an inventory accepted",
        lambda: cloud.last_ok("inventory_snapshot") and h._connected(),
        90,
        1,
    )
    # The shim really moves the recorder's clock: its uptime-independent "now" is visible in
    # the clock offset the cloud link learns once it is stepped.
    for label, seconds in (("+3min", 180), ("-3min", -180), ("back", 0)):
        before = h.connections()
        offset.write_text(str(seconds))
        stepped = time.monotonic()
        h.hold(25, f"clock {label}")
        if seconds:
            learnt = box.rpc("cloud.status").get("clock_offset_sec")
            assert learnt is not None and abs(learnt + seconds) <= 5, (
                f"{label}: the recorder learnt {learnt}s, expected {-seconds}s"
            )
        record_property(
            f"link_back_after_{label}_s", round(h.link_back(f"clock {label}", stepped), 1)
        )
        assert h.connections() <= before + 1, (
            f"{label}: the link was dropped and rebuilt repeatedly"
        )
    assert backend.alive() and "Started again" not in box.log_text()
    for camera_id in IDS:
        box.rpc("recording.stop", {"id": camera_id})
    time.sleep(3)
    for camera_id in IDS:
        files = recordings.camera_files(box, camera_id)
        assert not recordings.not_playable(files), recordings.not_playable(files)
        wait_for(
            f"{camera_id} indexed",
            lambda c=camera_id, f=files: not recordings.unindexed(box, c, f),
            60,
        )


def _tz_with_a_jump_across_midnight(seconds: int) -> tuple[str, str, str]:
    """A POSIX ``TZ`` (UTC standard time) whose daylight time starts `seconds` from now at 23:59:55
    local, an hour forward: returns (TZ, the day before the jump, the day after)."""
    now = datetime.now(UTC)
    # Local standard time is UTC + `shift`, chosen so that it reads 23:59:55 in `seconds`.
    target = 24 * 3600 - 5
    tod = now.hour * 3600 + now.minute * 60 + now.second
    shift = (target - seconds - tod) % 86400
    if shift > 14 * 3600:
        shift -= 86400
    local = now + timedelta(seconds=shift)
    start = local + timedelta(seconds=seconds)
    julian = (start - datetime(start.year, 1, 1, tzinfo=UTC)).days + 1
    sign = "-" if shift >= 0 else "+"
    magnitude = abs(shift)
    std = f"{sign}{magnitude // 3600}:{magnitude % 3600 // 60:02d}:{magnitude % 60:02d}"
    # DST (one hour ahead) from the jump to the end of the year, and from New Year to nothing.
    zone = f"NWS{std}NWD,J{julian}/23:59:55,J1/0"
    return zone, start.date().isoformat(), (start + timedelta(hours=1)).date().isoformat()


def test_r8_local_time_jumping_an_hour_across_midnight_while_recording(
    make_sandbox, make_camera, record_property
):
    zone, day_before, day_after = _tz_with_a_jump_across_midnight(40)
    assert day_before != day_after
    box = make_sandbox(tz=zone)
    cam = make_camera(box, "dst")
    box.write_config([camera_entry("cam0", "Cam 0", cam.url)])
    box.start()
    wait_for(
        "a segment in the next day's folder",
        lambda: day_after in {p.parent.name for p in recordings.camera_files(box, "cam0")},
        150,
        2,
    )
    folders = sorted({p.parent.name for p in recordings.camera_files(box, "cam0")})
    assert folders == [day_before, day_after], folders
    wait_for(
        "both days in the index",
        lambda: (
            {Path(r["path"]).parent.name for r in box.indexed("cam0")} >= {day_before, day_after}
        ),
        150,
        3,
    )
    assert box.rpc("recording.status_all")["cam0"] == "recording"
    box.rpc("recording.stop", {"id": "cam0"})
    time.sleep(3)
    files = recordings.camera_files(box, "cam0")
    assert not recordings.not_playable(files), recordings.not_playable(files)
    wait_for("every file indexed", lambda: not recordings.unindexed(box, "cam0", files), 45)
