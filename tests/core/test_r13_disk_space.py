"""R13: old events and their pictures are deleted while cameras record.

Pass when a large removal (Settings → Disk Space) leaves recording alone: no gap over
2 s, every segment kept, playable and indexed, the recorder answering quickly all the
time, and only what is older than the last day gone.
"""

from __future__ import annotations

import sqlite3
import time
from pathlib import Path

from nwcore import recordings
from nwcore.sandbox import Sandbox, camera_entry, wait_for

DAY_MS = 86_400_000
OLD_EVENTS = 40_000
PICTURES = 20_000
RECENT_EVENTS = 50
GAP_LIMIT_MS = 2000
SLOWEST_ANSWER_S = 1.0


def seed(box: Sandbox) -> tuple[Path, Path]:
    """Weeks of events, half of them with a picture, in a stopped recorder's data."""
    database = next((box.root / "data").rglob("neurowatch.db"))
    pictures = database.parent / "events" / "2026-01-01"
    pictures.mkdir(parents=True, exist_ok=True)
    now = int(time.time() * 1000)
    rows = []
    for number in range(1, OLD_EVENTS + 1):
        ts = now - 2 * DAY_MS - number * 50_000
        picture = f"2026-01-01/{number}.jpg" if number <= PICTURES else None
        if picture:
            (pictures / f"{number}.jpg").write_bytes(b"\xff\xd8" + bytes(2000))
        rows.append((number, ts, ts + 1000, "cam0", "motion", picture))
    for number in range(OLD_EVENTS + 1, OLD_EVENTS + RECENT_EVENTS + 1):
        rows.append((number, now - 3_600_000, now - 3_599_000, "cam0", "motion", None))
    connection = sqlite3.connect(database)
    connection.execute("DELETE FROM events")  # the first start's own
    connection.executemany(
        "INSERT INTO events (id, ts, end_ts, camera_id, event_type, thumbnail) "
        "VALUES (?, ?, ?, ?, ?, ?)",
        rows,
    )
    connection.commit()
    connection.close()
    return database, pictures


def test_r13_deleting_old_events_leaves_recording_alone(make_sandbox, make_camera, record_property):
    box = make_sandbox()
    ids = ["cam0", "cam1"]
    cams = [make_camera(box, i) for i in ids]
    box.write_config([])
    box.start().stop()  # makes the database
    database, pictures = seed(box)

    box.write_config([camera_entry(i, i, c.url) for i, c in zip(ids, cams, strict=True)])
    box.start()
    wait_for("both cameras recording", lambda: recordings.recording(box, ids), 60)
    time.sleep(65)  # a finished segment each
    before = {f for i in ids for f in recordings.camera_files(box, i)}
    assert len(before) >= 4

    def measured() -> dict:
        answer = box.rpc("disk_use.get")
        return {} if answer["measuring"] or not answer["items"] else answer

    items = {i["key"]: i for i in wait_for("the first measurement", measured, 60)["items"]}
    assert items["events"]["older"][0][1] == OLD_EVENTS
    assert items["pictures"]["older"][0][1] == PICTURES

    started = time.monotonic()
    box.rpc("disk_use.clear", {"items": ["events", "pictures"], "older_than_months": 0})
    slowest, polls = 0.0, 0
    while True:
        asked = time.monotonic()
        assert recordings.recording(box, ids), "a camera stopped recording during the removal"
        slowest = max(slowest, time.monotonic() - asked)
        polls += 1
        job = box.rpc("disk_use.get")["job"]
        if not job["running"]:
            break
        assert time.monotonic() - started < 180, job
        time.sleep(0.05)
    record_property("removal_s", round(time.monotonic() - started, 1))
    record_property("slowest_answer_ms", round(slowest * 1000))
    assert (job["error"], job["failed"], job["done"]) == (None, 0, OLD_EVENTS + PICTURES), job
    assert polls > 10, "the removal was over too soon to say anything"
    assert slowest < SLOWEST_ANSWER_S, f"an answer took {slowest:.2f} s during the removal"

    assert not list(pictures.glob("*.jpg"))
    connection = sqlite3.connect(f"file:{database}?mode=ro", uri=True)
    seeded = "SELECT COUNT(*) FROM events WHERE event_type = 'motion'"
    assert connection.execute(seeded).fetchone()[0] == RECENT_EVENTS
    connection.close()

    time.sleep(65)  # over the next segment boundary
    for camera_id in ids:
        box.rpc("recording.stop", {"id": camera_id})
    time.sleep(3)
    for camera_id in ids:
        files = recordings.camera_files(box, camera_id)
        kept = {f for f in before if camera_id in f.relative_to(box.rec).parts}
        assert kept and kept <= set(files), "a recording is gone"
        assert not recordings.not_playable(files), recordings.not_playable(files)
        wait_for(
            f"{camera_id}'s segments indexed",
            lambda c=camera_id, f=files: not recordings.unindexed(box, c, f),
            45,
        )
        gaps = recordings.gaps_ms(box.indexed(camera_id))
        record_property(f"{camera_id}_max_gap_ms", max(gaps, default=0))
        assert gaps and max(gaps) < GAP_LIMIT_MS, f"{camera_id}: gaps (ms) {gaps}"
