"""R11: several recording drives, one of which vanishes and comes back.

The recorder's drives are two small filesystems, mounted as R4's is (``nwcore/smallfs.py``:
passwordless ``sudo``, else a mount namespace of its own; with neither the test is skipped,
or fails when ``NW_CORE_REQUIRE_SMALL_FS=1``). The second drive is unmounted under the
recorder as a pulled disk is (its folder is still there, empty), then mounted again.

Pass when: equal cameras are split evenly over the two empty drives; within 60 s of one
vanishing every camera records to the other, the recorder says so in one "Recording storage
missing" event, and nothing is written into the empty folder; the drive gets cameras again
after it is back; and over all of that no camera has a gap over 2 s and every file plays.
"""

from __future__ import annotations

import json
import os
import subprocess
import time
from pathlib import Path

import pytest
from nwcore import recordings, smallfs
from nwcore.sandbox import camera_entry, wait_for

CAMERAS = 4
SIZE_MB = 1500  # virtual: only what is written takes memory; under 512 MB free counts as full
MAX_GAP_MS = 2000


class Drives:
    """Two filesystems for the recorder; the second one can be pulled.

    Mounted with ``sudo`` where it asks for no password (GitHub's runners), else in a mount
    namespace of the recorder's own (``nwcore/smallfs.py``).
    """

    def __init__(self, root: Path, mode: str) -> None:
        self.one, self.two, self._disk = root / "one", root / "two", root / "disk"
        for folder in (self.one, self.two, self._disk):
            folder.mkdir()
        self.pid = 0
        self.mode = mode
        self.wrapper: list[str] = []
        # The second drive is a bind mount of `disk`: unmounting it leaves its files on
        # `disk`, so mounting it again brings the same drive back.
        if mode == "sudo":
            owner = f"uid={os.getuid()},gid={os.getgid()}"
            for folder in (self.one, self._disk):
                options = f"size={SIZE_MB}m,{owner},mode=755"
                self._run("mount", "-t", "tmpfs", "-o", options, "tmpfs", str(folder))
            self.plug_in()
            return
        script = (
            f'mount -t tmpfs -o size={SIZE_MB}m,mode=755 tmpfs "{self.one}" && '
            f'mount -t tmpfs -o size={SIZE_MB}m,mode=755 tmpfs "{self._disk}" && '
            f'mount --bind "{self._disk}" "{self.two}" && exec "$0" "$@"'
        )
        self.wrapper = ["unshare", "-Urm", "sh", "-c", script]

    def host(self, path: Path | str) -> Path:
        return Path(path) if self.mode == "sudo" else Path(f"/proc/{self.pid}/root{path}")

    def files(self, root: Path, camera_id: str) -> list[Path]:
        return sorted(self.host(root / camera_id).rglob("*.mkv"))

    def writers(self, root: Path, ids: list[str]) -> set[str]:
        """The cameras whose newest file on `root` is being written now."""
        now = time.time()
        return {
            camera_id
            for camera_id in ids
            if any(now - p.stat().st_mtime < 4 for p in self.files(root, camera_id))
        }

    def _run(self, *command: str, check: bool = True) -> None:
        if self.mode == "userns":
            prefix = ["nsenter", "--preserve-credentials", "-U", "-m", "-t", str(self.pid)]
        else:
            prefix = [] if os.geteuid() == 0 else ["sudo", "-n"]
        subprocess.run([*prefix, *command], check=check, capture_output=True)

    def pull(self) -> None:
        self._run("umount", "-l", str(self.two))

    def plug_in(self) -> None:
        self._run("mount", "--bind", str(self._disk), str(self.two))

    def release(self) -> None:
        """Take the drives of ``sudo`` away; a namespace's go with the recorder."""
        if self.mode == "sudo":
            for folder in (self.two, self._disk, self.one):
                self._run("umount", "-l", str(folder), check=False)

    @property
    def disk(self) -> Path:
        return self._disk


@pytest.fixture
def make_drives(make_sandbox):
    """``make_drives(root, mode)``, unmounted before the sandbox's folder is removed."""
    made: list[Drives] = []

    def make(root: Path, mode: str) -> Drives:
        made.append(Drives(root, mode))
        return made[-1]

    yield make
    for drives in made:
        drives.release()


def test_r11_cameras_are_spread_over_drives_and_leave_one_that_vanishes(
    make_sandbox, make_drives, make_camera, record_property
):
    mode = smallfs.available()
    if mode is None:
        message = "cannot mount filesystems here (no passwordless sudo, no user namespaces)"
        if os.environ.get("NW_CORE_REQUIRE_SMALL_FS") == "1":
            pytest.fail(message)
        pytest.skip(message)
    box = make_sandbox()
    drives = make_drives(box.root, mode)
    box.wrapper = drives.wrapper
    ids = [f"cam{i}" for i in range(CAMERAS)]
    cams = [make_camera(box, f"p{i}", kbps=300) for i in range(CAMERAS)]
    box.write_config(
        [camera_entry(i, i, c.url) for i, c in zip(ids, cams, strict=True)],
        disk_threshold_percent=90,
        storage_path=drives.one,
    )
    config = box.read_config()
    config["recording"]["extra_storage_paths"] = [str(drives.two)]
    box.config_path.write_text(json.dumps(config))
    backend = box.start()
    drives.pid = backend.proc.pid
    everyone = set(ids)

    # Two empty drives and equal cameras: half on each, at the latest from their second file.
    started = time.monotonic()
    wait_for(
        "the cameras split evenly over the two drives",
        lambda: (
            len(drives.writers(drives.two, ids)) == CAMERAS // 2
            and len(drives.writers(drives.one, ids)) == CAMERAS // 2
        ),
        130,
        1,
    )
    record_property("spread_after_s", round(time.monotonic() - started, 1))
    pool = box.rpc("storage.list")["pool"]
    assert [d["state"] for d in pool] == ["recording", "recording"], pool
    assert all(len(d["cameras"]) == CAMERAS // 2 for d in pool), pool

    # Pulled: its folder stays, empty, on the computer's own disk.
    drives.pull()
    pulled = time.monotonic()
    wait_for(
        "every camera recording to the drive that is left",
        lambda: drives.writers(drives.one, ids) == everyone,
        60,
        0.5,
    )
    record_property("moved_after_s", round(time.monotonic() - pulled, 1))

    def missing_events():
        events = box.rpc("events.list", {"limit": 50}).get("events", [])
        return [e for e in events if e.get("kind") == "storage_missing"]

    event = wait_for("a storage missing event", missing_events, 45, 1)[0]
    record_property("event_detail", event["detail"][:200])
    assert "recording continues on the other recording drives" in event["detail"], event
    pool = box.rpc("storage.list")["pool"]
    assert [d["state"] for d in pool] == ["recording", "missing"], pool
    time.sleep(35)  # over another check: no restart loop, nothing into the empty folder
    assert set(box.recording_states().values()) == {"recording"}, box.recording_states()
    assert not list(drives.host(drives.two).iterdir()), "wrote into an unmounted drive's folder"
    assert len(missing_events()) == 1, missing_events()

    # Back: used again once it has worked for two minutes.
    drives.plug_in()
    back = time.monotonic()
    wait_for("cameras on the returned drive", lambda: drives.writers(drives.two, ids), 270, 1)
    returned = time.monotonic() - back
    record_property("used_again_after_s", round(returned, 1))
    assert returned > 110, "a drive that has just come back is not trusted at once"

    for camera_id in ids:
        box.rpc("recording.stop", {"id": camera_id})
    time.sleep(3)
    on_disk = {c: drives.files(drives.one, c) + drives.files(drives.two, c) for c in ids}
    for camera_id, files in on_disk.items():
        assert not recordings.not_playable(files), recordings.not_playable(files)
        wait_for(
            f"every file of {camera_id} in the index",
            lambda c=camera_id, fs=files: len(box.indexed(c)) >= len(fs),
            60,
            2,
        )
        rows = box.indexed(camera_id)
        gaps = recordings.gaps_ms(sorted(rows, key=lambda r: r["start_ts"]))
        record_property(f"largest_gap_ms_{camera_id}", max(gaps, default=0))
        assert max(gaps, default=0) <= MAX_GAP_MS, f"{camera_id}: {gaps}"
    # One timeline over both drives: a recording on the second one opens like any other.
    assert any(str(drives.two) in r["path"] for c in ids for r in box.indexed(c))
