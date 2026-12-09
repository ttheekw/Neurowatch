"""R7: start on the previous release's config, index, recordings and cloud identity.

``fixtures/v0.2.1`` was written by a real NeuroWatch 0.2.1 recorder (see
``fixtures/make_v0_2_1_fixture.py``): its config as it saved it, its SQLite index (as
a SQL dump), the segments it recorded and its linked cloud identity. The new recorder
is started on a copy and must record the same camera, keep every old recording and
index row, export old footage, and be connected again with the same identity.
Two things are put back into the copy: the paths and addresses (``@REC@``,
``@CAMERA_URL@``, ``@CLOUD@``), and ``events.push_port = 0`` (the sandbox never opens
the recorder's LAN port).
"""

from __future__ import annotations

import json
import shutil
import sqlite3
import time
from pathlib import Path

from nwcore import media, recordings
from nwcore.sandbox import wait_for

FIXTURE = Path(__file__).parent / "fixtures" / "v0.2.1"
LINK_WITHIN_S = 60


def test_r7_the_previous_releases_data_keeps_recording_and_stays_linked(
    make_sandbox, make_camera, fake_cloud, record_property
):
    identity = json.loads((FIXTURE / "cloud.json").read_text())
    cloud = fake_cloud
    cloud.tenant_id, cloud.node_id, cloud.public_key = (
        identity["tenant_id"],
        identity["node_id"],
        identity["public_key"],
    )
    cloud.epoch = identity["epoch"]
    box = make_sandbox(
        extra_env={"NW_CLOUD_ENDPOINT": cloud.url, "NW_CLOUD_DEV_ALLOW_LOOPBACK_HTTP": "1"}
    )
    cam = make_camera(box, "old", kbps=30, gop=15, width=160, height=90)

    # The previous release's files, as it left them.
    shutil.copytree(FIXTURE / "rec", box.rec, dirs_exist_ok=True)
    config = (FIXTURE / "config.json").read_text()
    config = config.replace("@REC@", str(box.rec)).replace("@CAMERA_URL@", cam.url)
    document = json.loads(config)
    document["events"]["push_port"] = 0
    box.config_path.write_text(json.dumps(document, indent=2))
    node_dir = box.config_path.parent / "cloud-node"
    shutil.copytree(FIXTURE / "cloud-node", node_dir)
    # As a 0.2.1 install leaves them: git keeps no permissions, and the recorder
    # (rightly) refuses a key other users could read, so it would never link.
    node_dir.chmod(0o700)
    for item in node_dir.iterdir():
        item.chmod(0o600)
    for state in node_dir.glob("*.json"):
        state.write_text(state.read_text().replace("@CLOUD@", cloud.url))
    key_before = (node_dir / "node.key").read_bytes()
    database = box.root / "data" / "neurowatch" / "neurowatch.db"
    database.parent.mkdir(parents=True)
    with sqlite3.connect(database) as conn:
        conn.executescript((FIXTURE / "index.sql").read_text().replace("@REC@", str(box.rec)))
    old_rows = (
        sqlite3.connect(database)
        .execute("SELECT path, start_ts, end_ts FROM segments ORDER BY start_ts")
        .fetchall()
    )
    assert old_rows, "the fixture has no indexed segments"
    old_files = sorted(box.rec.rglob("*.mkv"))

    box.start()
    started = time.monotonic()

    # Same cameras, same settings.
    status = box.rpc("system.status")
    assert status["cameras"] == 1 and status["site_name"] == document["site_name"]
    listed = box.rpc("camera.list")
    assert [(c["id"], c["name"]) for c in listed] == [("cam0", "Front door")]

    # Recording again, into the same camera folder.
    wait_for("the camera recording", lambda: box.recording_states().get("cam0") == "recording", 60)
    wait_for(
        "a new segment written",
        lambda: [
            f
            for f in recordings.camera_files(box, "cam0")
            if f not in old_files and f.stat().st_size > 0
        ],
        30,
    )
    record_property("recording_after_start_s", round(time.monotonic() - started, 1))

    # Connected again, with the same identity.
    wait_for(
        "connected with the old identity and an inventory accepted",
        lambda: (
            cloud.last_ok("inventory_snapshot")
            and any(c.authenticated for c in list(cloud._connections))
        ),
        LINK_WITHIN_S,
        1,
    )
    record_property("linked_after_start_s", round(time.monotonic() - started, 1))
    report = box.rpc("cloud.status")
    assert report["phase"] == "linked" and report["node_id"] == identity["node_id"], report
    assert report["tenant_id"] == identity["tenant_id"]
    assert (node_dir / "node.key").read_bytes() == key_before, "the node's key changed"

    # Nothing lost: every old row still indexed, every old file there and playable.
    rows = {r["path"]: r for r in box.indexed("cam0")}
    for path, start, _end in old_rows:
        assert path in rows and rows[path]["start_ts"] == start, f"lost from the index: {path}"
    for path in old_files:
        assert path.exists() and path.stat().st_size > 0
    assert not recordings.not_playable(old_files), recordings.not_playable(old_files)

    # An old recording still exports.
    _first_path, first_start, first_end = old_rows[0]
    span = (first_end or first_start + 30_000) - first_start
    out = box.root / "old-clip.mp4"
    job = box.rpc(
        "export.start",
        {
            "camera_id": "cam0",
            "start_ms": first_start + 2_000,
            "end_ms": first_start + min(span, 20_000),
            "path": str(out),
        },
    )
    done = wait_for("the old footage to export", lambda: _finished(box, job["job_id"]), 90, 1)
    assert done["state"] == "done", done
    assert media.probe(out)["video"] and media.decodes(out) is None
    # Signed by this recorder, and the signature checks out.
    assert done["signature"]["state"] == "signed", done
    verified = box.rpc("export.verify", {"path": str(out)})
    assert verified["status"] == "valid", verified
    assert verified["fingerprint"] == done["signature"]["fingerprint"]
    assert box.backends[0].alive()


def _finished(box, job_id):
    status = box.rpc("export.status", {"job_id": job_id})
    return status if status["state"] != "running" else None
