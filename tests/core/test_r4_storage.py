"""R4: a small recording drive, and recording across local midnight.

Cleanup: on a small filesystem the oldest *indexed* segments are deleted to keep the
drive at its threshold; files the index does not know are never touched. The small
filesystem is a tmpfs (``nwcore/smallfs.py``: ``sudo mount``, else an unprivileged
user + mount namespace); with neither the test fails when ``NW_CORE_REQUIRE_SMALL_FS=1``
(CI) and is skipped otherwise.

Midnight: the recorder runs with a ``TZ`` whose local midnight falls half a minute
after it starts, so the second segment is written into the next day's folder, and the
index must see that folder while recording continues.
"""

from __future__ import annotations

import os
import time
from datetime import UTC, datetime, timedelta
from pathlib import Path

import pytest
from nwcore import recordings, smallfs
from nwcore.sandbox import camera_entry, wait_for

SIZE_MB = 30
THRESHOLD = 50
BALLAST_MB = 6


def _small(box) -> smallfs.SmallFs:
    fs = smallfs.make(box.root / "small", SIZE_MB)
    if fs is None:
        message = "cannot mount a small filesystem here (no passwordless sudo, no user namespaces)"
        if os.environ.get("NW_CORE_REQUIRE_SMALL_FS") == "1":
            pytest.fail(message)
        pytest.skip(message)
    return fs


def test_r4_cleanup_holds_the_threshold_and_deletes_only_indexed_oldest_first(
    make_sandbox, make_camera, record_property
):
    box = make_sandbox()
    fs = _small(box)
    box.wrapper = fs.wrapper
    try:
        _cleanup_scenario(box, fs, make_camera, record_property)
    finally:
        fs.release()


def _cleanup_scenario(box, fs, make_camera, record_property) -> None:
    cams = [make_camera(box, f"d{i}", kbps=400, pattern="snow") for i in range(2)]
    ids = ["cam0", "cam1"]
    box.write_config(
        [camera_entry(i, i, c.url) for i, c in zip(ids, cams, strict=True)],
        disk_threshold_percent=THRESHOLD,
        storage_path=fs.path,
    )
    backend = box.start()

    def host(path: Path) -> Path:
        return fs.host(path, backend.proc.pid)

    # Files the index must never be responsible for: outside any camera's folder, and
    # a non-video file inside one. Old, so only their name could protect them.
    keep = [host(fs.path / "unindexed" / "precious.mkv"), host(fs.path / "cam0" / "notes.txt")]
    keep[0].parent.mkdir(parents=True, exist_ok=True)
    keep[0].write_bytes(os.urandom(BALLAST_MB * 1024 * 1024))
    keep[1].parent.mkdir(parents=True, exist_ok=True)
    keep[1].write_text("operator's notes\n")
    old = time.time() - 3600
    for path in keep:
        os.utime(path, (old, old))

    def used_percent() -> float:
        stat = os.statvfs(host(fs.path))
        return 100 * (stat.f_blocks - stat.f_bfree) / stat.f_blocks

    seen: dict[str, int] = {}  # indexed path -> start_ts, every segment ever indexed
    peak = 0.0
    deleted_at = None
    deadline = time.monotonic() + 270
    while time.monotonic() < deadline:
        for camera_id in ids:
            for row in box.indexed(camera_id):
                seen[row["path"]] = row["start_ts"]
        peak = max(peak, used_percent())
        if deleted_at is None and any(not host(Path(p)).exists() for p in seen):
            deleted_at = time.monotonic()
        if deleted_at and time.monotonic() - deleted_at > 70:
            break  # a few cleanup passes since the first deletion
        time.sleep(5)
    assert deleted_at, f"cleanup never deleted anything (peak {peak:.0f}% of the drive)"
    assert set(box.recording_states().values()) == {"recording"}, box.recording_states()

    for camera_id in ids:
        box.rpc("recording.stop", {"id": camera_id})
    time.sleep(3)
    # Two more retention passes with nothing being written: the drive is at its threshold.
    wait_for(
        "the drive to be at or under its threshold", lambda: used_percent() <= THRESHOLD, 100, 5
    )
    record_property("peak_used_percent", round(peak, 1))
    record_property("final_used_percent", round(used_percent(), 1))

    for path in keep:
        assert path.exists(), f"cleanup deleted a file the index never knew: {path}"
    assert keep[0].stat().st_size == BALLAST_MB * 1024 * 1024
    # Oldest first: what is gone started before everything that is left, per camera.
    for camera_id in ids:
        rows = {p: t for p, t in seen.items() if f"/{camera_id}/" in p}
        gone = [t for p, t in rows.items() if not host(Path(p)).exists()]
        left = [t for p, t in rows.items() if host(Path(p)).exists()]
        assert gone and left, f"{camera_id}: gone={len(gone)} left={len(left)}"
        assert max(gone) < min(left), f"{camera_id}: deleted a newer segment before an older one"
        # And the index agrees with the disk: no row for a deleted file stays dangling.
        assert not [r for r in box.indexed(camera_id) if not host(Path(r["path"])).exists()]


def _tz_for_midnight_in(seconds: int) -> tuple[str, datetime, datetime]:
    """A POSIX ``TZ`` that puts local midnight `seconds` from now; returns (TZ, now, midnight)."""
    now = datetime.now(UTC)
    target_tod = 24 * 3600 - seconds
    tod = now.hour * 3600 + now.minute * 60 + now.second
    offset = (target_tod - tod) % 86400  # local = UTC + offset, in [0, 24h)
    if offset > 14 * 3600:
        offset -= 86400
    sign = "-" if offset >= 0 else "+"  # POSIX: positive offsets are west of Greenwich
    magnitude = abs(offset)
    zone = f"NWT{sign}{magnitude // 3600}:{magnitude % 3600 // 60:02d}:{magnitude % 60:02d}"
    local_now = now + timedelta(seconds=offset)
    return zone, local_now, local_now + timedelta(seconds=seconds)


def test_r4_recording_across_local_midnight_indexes_the_new_days_folder(
    make_sandbox, make_camera, record_property
):
    zone, local_now, midnight = _tz_for_midnight_in(35)
    box = make_sandbox(tz=zone)
    cam = make_camera(box, "m0")
    box.write_config([camera_entry("cam0", "Cam 0", cam.url)])
    box.start()
    day_before, day_after = local_now.date().isoformat(), midnight.date().isoformat()
    assert day_before != day_after

    def folders():
        return sorted({p.parent.name for p in recordings.camera_files(box, "cam0")})

    wait_for("a segment in the new day's folder", lambda: day_after in folders(), 150, 2)
    assert folders() == [day_before, day_after], folders()
    appeared = time.monotonic()

    def indexed_days():
        return {Path(r["path"]).parent.name for r in box.indexed("cam0")}

    # The index pass runs every 30 s: the new day's first segment is in it soon after it is
    # finished, but a segment still being written is indexed by its folder being rescanned.
    wait_for(
        "both days in the index while recording continues",
        lambda: {day_before, day_after} <= indexed_days(),
        150,
        3,
    )
    record_property("new_day_indexed_after_s", round(time.monotonic() - appeared, 1))
    assert box.rpc("recording.status_all")["cam0"] == "recording"
    box.rpc("recording.stop", {"id": "cam0"})
    time.sleep(3)
    files = recordings.camera_files(box, "cam0")
    assert not recordings.not_playable(files), recordings.not_playable(files)
    wait_for("every file indexed", lambda: not recordings.unindexed(box, "cam0", files), 45)
