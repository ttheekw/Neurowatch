"""A small filesystem for the recorder to fill, without being root where possible.

Cleanup keeps the recording drive under ``recording.disk_threshold_percent`` of the
drive's size, so proving it needs a drive that a few minutes of mock footage can
fill. Ways to get one, in order:

1. ``mount -t tmpfs`` through passwordless ``sudo`` (GitHub's ubuntu runners have it) or as root;
2. an unprivileged user and mount namespace (``unshare -Urm``): the recorder runs inside it
   and the test reads its files through ``/proc/<pid>/root`` (not available when the kernel
   or an AppArmor profile forbids unprivileged user namespaces, as on some Ubuntu 24.04 hosts).

``NW_CORE_SMALL_FS`` forces ``sudo`` or ``userns``. Returns ``None`` when neither works; CI sets
``NW_CORE_REQUIRE_SMALL_FS=1`` so that is a failure there, not a skip.
"""

from __future__ import annotations

import os
import shutil
import subprocess
from dataclasses import dataclass
from pathlib import Path


@dataclass
class SmallFs:
    mode: str  # "sudo" | "userns"
    path: Path  # where the recorder sees it
    size_mb: int
    wrapper: list[str]  # prefix of the recorder's command line
    pid_root: Path | None = None  # userns: /proc/<pid>/root of the recorder

    def host(self, path: Path, recorder_pid: int | None = None) -> Path:
        """A recorder-side path as the test can open it."""
        if self.mode == "sudo":
            return path
        assert recorder_pid is not None
        return Path(f"/proc/{recorder_pid}/root{path}")

    def release(self) -> None:
        if self.mode == "sudo":
            subprocess.run(["sudo", "-n", "umount", str(self.path)], check=False)


def _sudo_ok() -> bool:
    if os.geteuid() == 0:
        return True
    return (
        shutil.which("sudo") is not None
        and subprocess.run(["sudo", "-n", "true"], capture_output=True).returncode == 0
    )


def _userns_ok() -> bool:
    if shutil.which("unshare") is None:
        return False
    probe = subprocess.run(
        [
            "unshare",
            "-Urm",
            "sh",
            "-c",
            "mkdir -p /tmp/.nwc-probe && mount -t tmpfs -o size=1m tmpfs /tmp/.nwc-probe",
        ],
        capture_output=True,
    )
    return probe.returncode == 0


def available() -> str | None:
    """How a filesystem can be mounted here: ``sudo``, ``userns`` or not at all."""
    forced = os.environ.get("NW_CORE_SMALL_FS")
    if forced in (None, "", "sudo") and _sudo_ok():
        return "sudo"
    if forced in (None, "", "userns") and _userns_ok():
        return "userns"
    return None


def make(path: Path, size_mb: int) -> SmallFs | None:
    mode = available()
    path.mkdir(parents=True, exist_ok=True)
    if mode == "sudo":
        prefix = [] if os.geteuid() == 0 else ["sudo", "-n"]
        subprocess.run(
            [
                *prefix,
                "mount",
                "-t",
                "tmpfs",
                "-o",
                f"size={size_mb}m,uid={os.getuid()},gid={os.getgid()},mode=755",
                "tmpfs",
                str(path),
            ],
            check=True,
        )
        return SmallFs("sudo", path, size_mb, [])
    if mode == "userns":
        script = (
            f'mkdir -p "$0" && mount -t tmpfs -o size={size_mb}m,mode=755 tmpfs "$0" && exec "$@"'
        )
        # `$0` is the mount point, the rest is the recorder's command line.
        return SmallFs("userns", path, size_mb, ["unshare", "-Urm", "sh", "-c", script, str(path)])
    return None
