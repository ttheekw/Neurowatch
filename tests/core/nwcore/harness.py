"""The checks R5, R6 and R8 share: recording unbroken, the link back within a minute."""

from __future__ import annotations

import time

from . import recordings
from .sandbox import wait_for

BACK_WITHIN_S = 60
IDS = ["cam0", "cam1"]


class Harness:
    def __init__(self, box, cloud, pid: int) -> None:
        self.box, self.cloud, self.pid = box, cloud, pid
        self.problems: set[str | None] = set()

    def cloud_status(self) -> dict:
        report = self.box.rpc("cloud.status")
        self.problems.add(report.get("cloud_problem"))
        return report

    def connections(self) -> int:
        return len(self.cloud.seen("authenticated"))

    def recording_unbroken(self, label: str) -> None:
        assert self.box.backends[0].alive(), f"{label}: the backend exited"
        assert self.box.rpc("system.status")["pid"] == self.pid, f"{label}: the backend restarted"
        assert self.box.recording_states() == dict.fromkeys(IDS, "recording"), (
            f"{label}: {self.box.recording_states()}"
        )
        for camera_id in IDS:
            age = recordings.newest_age(recordings.camera_files(self.box, camera_id))
            assert age < 15, f"{label}: {camera_id}'s newest footage is {age:.0f}s old"

    def hold(self, seconds: float, label: str) -> None:
        end = time.monotonic() + seconds
        while time.monotonic() < end:
            self.cloud_status()
            time.sleep(2)
        self.recording_unbroken(label)

    def link_back(self, label: str, since: float) -> float:
        """Seconds until connected and the inventory accepted again; fails after 60 s."""

        def back() -> bool:
            report = self.cloud_status()
            inventory = self.cloud.last_ok("inventory_snapshot")
            return bool(
                report.get("phase") == "linked"
                and report.get("cloud_reachable")
                and not report.get("cloud_problem")
                and inventory
                and inventory > since
                and self._connected()
            )

        wait_for(f"{label}: the link back and the inventory accepted", back, BACK_WITHIN_S, 1)
        took = time.monotonic() - since
        self.recording_unbroken(label)
        return took

    def _connected(self) -> bool:
        return any(c.authenticated and not c.closed for c in list(self.cloud._connections))
