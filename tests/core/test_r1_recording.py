"""R1: three cameras record for three minutes.

Pass when every segment plays, gaps between segments are under 2 s, every segment is
indexed (while recording and after), and an export across a segment boundary is a
valid MP4. Segments are one minute long (the shortest the recorder allows).
"""

from __future__ import annotations

import time

from nwcore import media, recordings
from nwcore.sandbox import camera_entry, wait_for

RECORD_SECONDS = 200
GAP_LIMIT_MS = 2000


def test_r1_three_cameras_record_playable_gapless_indexed(
    make_sandbox, make_camera, record_property
):
    box = make_sandbox()
    cams = [make_camera(box, f"c{i}") for i in range(3)]
    ids = [f"cam{i}" for i in range(3)]
    box.write_config(
        [
            camera_entry(i, f"Camera {n}", c.url)
            for n, (i, c) in enumerate(zip(ids, cams, strict=True))
        ]
    )
    box.start()
    wait_for("all three cameras recording", lambda: recordings.recording(box, ids), 60)
    started = time.monotonic()

    # While recording: segments that are finished (not touched for 45 s) are in the index.
    midway = started + 130
    time.sleep(max(0, midway - time.monotonic()))
    for camera_id in ids:
        finished = [
            f
            for f in recordings.camera_files(box, camera_id)
            if time.time() - f.stat().st_mtime > 45
        ]
        assert finished, f"{camera_id}: no finished segment after two minutes"
        assert not recordings.unindexed(box, camera_id, finished), (
            f"{camera_id}: finished segments missing from the index while recording"
        )

    time.sleep(max(0, started + RECORD_SECONDS - time.monotonic()))
    for camera_id in ids:
        box.rpc("recording.stop", {"id": camera_id})
    time.sleep(3)

    spans = []
    for camera_id in ids:
        files = recordings.camera_files(box, camera_id)
        assert len(files) >= 3, f"{camera_id}: only {len(files)} segments in {RECORD_SECONDS}s"
        assert not recordings.not_playable(files), recordings.not_playable(files)
        wait_for(
            f"{camera_id}'s segments indexed",
            lambda c=camera_id, f=files: not recordings.unindexed(box, c, f),
            45,
        )
        rows = box.indexed(camera_id)
        gaps = recordings.gaps_ms(rows)
        record_property(f"{camera_id}_segments", len(files))
        record_property(f"{camera_id}_max_gap_ms", max(gaps, default=0))
        assert gaps and max(gaps) < GAP_LIMIT_MS, f"{camera_id}: gaps (ms) {gaps}"
        spans.append(rows)

    # An export across the boundary between two segments.
    rows = [r for r in spans[0] if r.get("end_ts") is not None]
    rows.sort(key=lambda r: r["start_ts"])
    boundary = rows[0]["end_ts"]
    out = box.root / "clip.mp4"
    job = box.rpc(
        "export.start",
        {
            "camera_id": ids[0],
            "start_ms": boundary - 15_000,
            "end_ms": boundary + 15_000,
            "path": str(out),
        },
    )
    status = wait_for("the export to finish", lambda: _done(box, job["job_id"]), 120, 1)
    assert status["state"] == "done", status
    facts = media.probe(out)
    assert facts["video"] and 20 <= facts["duration"] <= 40, facts
    assert media.decodes(out) is None
    assert out.read_bytes()[4:8] == b"ftyp", "not an MP4"


def _done(box, job_id):
    status = box.rpc("export.status", {"job_id": job_id})
    return status if status["state"] != "running" else None
