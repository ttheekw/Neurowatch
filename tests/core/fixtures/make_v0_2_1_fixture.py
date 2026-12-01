"""Regenerate ``fixtures/v0.2.1``: a config, an index and recordings written by NeuroWatch 0.2.1.

Needs a 0.2.1 ``nw-backend`` (``git worktree add ../v0.2.1 v0.2.1 && cargo build -p nw-backend``
there) and the same mock-camera tooling as the tests::

    uv run python tests/core/fixtures/make_v0_2_1_fixture.py /path/to/nw-backend-v0.2.1

The old recorder records one mock camera for 80 s (one finished one-minute segment and
the start of the next), saves its own config (``config.save``) and is stopped. Paths and
the camera address are replaced by ``@REC@`` and ``@CAMERA_URL@`` so the test can put
them back. The index is stored as a SQL dump of the database that recorder wrote.
Never run by the tests; the files it writes are committed and frozen on purpose: they are
what a recorder of the previous release leaves on disk.
"""

from __future__ import annotations

import json
import shutil
import sqlite3
import sys
import time
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

from nwcore.cameras import MockCamera
from nwcore.fakecloud import FakeCloud
from nwcore.sandbox import Sandbox, camera_entry, wait_for

OUT = Path(__file__).parent / "v0.2.1"


def main(binary: Path) -> None:
    cloud = FakeCloud().start()
    box = Sandbox(
        "fixture",
        extra_env={"NW_CLOUD_ENDPOINT": cloud.url, "NW_CLOUD_DEV_ALLOW_LOOPBACK_HTTP": "1"},
    )
    camera = MockCamera("old", box.root, kbps=30, gop=15, width=160, height=90).start()
    try:
        box.write_config([camera_entry("cam0", "Front door", camera.url)])
        backend = box.start(binary=binary)
        version = box.rpc("system.status")["version"]
        assert version == "0.2.1", f"this recorder is {version}, not 0.2.1"
        wait_for("recording", lambda: box.recording_states().get("cam0") == "recording", 60)
        # Linked to a fake cloud, so the fixture carries a cloud identity (key and link).
        linked = box.rpc(
            "cloud.begin",
            {"enrollment_code": cloud.enrollment_code, "display_label": "fixture"},
            timeout=60,
        )
        assert linked["phase"] == "linked", linked
        wait_for("the link to be used", lambda: cloud.last_ok("inventory_snapshot"), 90)
        time.sleep(60)
        box.rpc("recording.stop", {"id": "cam0"})
        time.sleep(8)  # the finished segment is closed and found
        wait_for(
            "every segment indexed",
            lambda: len(box.indexed("cam0")) == len(box.segments_on_disk()),
            40,
            1,
        )
        box.rpc("config.save")
        rows = box.indexed("cam0")
        assert rows, "the old recorder indexed nothing"
        backend.stop()
        shutil.rmtree(OUT, ignore_errors=True)
        OUT.mkdir(parents=True)
        text = (
            box.config_path.read_text()
            .replace(str(box.rec), "@REC@")
            .replace(camera.url, "@CAMERA_URL@")
        )
        (OUT / "config.json").write_text(text)
        # Everything the recorder left in its recording folder, the location marker included.
        shutil.copytree(box.rec, OUT / "rec", dirs_exist_ok=True)
        identity = box.config_path.parent / "cloud-node"
        shutil.copytree(identity, OUT / "cloud-node")
        for state in (OUT / "cloud-node").rglob("*"):
            if state.is_file() and state.suffix in (".json", ""):
                try:
                    state.write_text(state.read_text().replace(cloud.url, "@CLOUD@"))
                except UnicodeDecodeError:
                    pass  # the key file is binary: left as it is
        (OUT / "cloud.json").write_text(
            json.dumps(
                {
                    "tenant_id": cloud.tenant_id,
                    "node_id": cloud.node_id,
                    "public_key": cloud.public_key,
                    "epoch": cloud.epoch,
                },
                indent=2,
            )
            + "\n"
        )
        database = next((box.root / "data").rglob("neurowatch.db"))
        dump = "\n".join(sqlite3.connect(database).iterdump()).replace(str(box.rec), "@REC@")
        (OUT / "index.sql").write_text(dump + "\n")
        files = len(list((OUT / "rec").rglob("*.mkv")))
        print(f"wrote {OUT}: {len(rows)} indexed segments, {files} files")
    finally:
        box.close()
        camera.stop()
        cloud.stop()


if __name__ == "__main__":
    main(Path(sys.argv[1]))
