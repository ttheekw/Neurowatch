"""Mock RTSP cameras: one process per camera, so a test can stop and restart one."""

from __future__ import annotations

import os
import shutil
import signal
import socket
import subprocess
import sys
from pathlib import Path

from .sandbox import wait_for

SCRIPT = Path(__file__).with_name("rtsp_camera.py")


def free_port() -> int:
    with socket.socket() as probe:
        probe.bind(("127.0.0.1", 0))
        return int(probe.getsockname()[1])


def system_python() -> str:
    """The interpreter with PyGObject: the system's, not the virtual environment's."""
    for candidate in ("/usr/bin/python3", shutil.which("python3"), sys.executable):
        if candidate and Path(candidate).exists():
            return candidate
    return sys.executable


class MockCamera:
    def __init__(
        self,
        name: str,
        log_dir: Path,
        *,
        kbps: int = 400,
        gop: int = 30,
        width: int = 640,
        height: int = 360,
        pattern: str = "ball",
    ) -> None:
        self.name = name
        self.port = free_port()
        self.kbps, self.gop = kbps, gop
        self.width, self.height, self.pattern = width, height, pattern
        self.log_dir = log_dir
        self.proc: subprocess.Popen[bytes] | None = None

    @property
    def url(self) -> str:
        return f"rtsp://127.0.0.1:{self.port}/cam"

    def start(self) -> MockCamera:
        log = (self.log_dir / f"camera-{self.name}.log").open("ab")
        self.proc = subprocess.Popen(
            [
                system_python(),
                str(SCRIPT),
                "--port",
                str(self.port),
                "--kbps",
                str(self.kbps),
                "--gop",
                str(self.gop),
                "--width",
                str(self.width),
                "--height",
                str(self.height),
                "--pattern",
                self.pattern,
            ],
            stdout=subprocess.PIPE,
            stderr=log,
            env=dict(os.environ),
            start_new_session=True,
        )
        assert self.proc.stdout is not None
        line = self.proc.stdout.readline().decode().strip()
        if not line.startswith("ready"):
            raise RuntimeError(f"mock camera {self.name} did not start: {line!r} (see its log)")
        wait_for(f"camera {self.name} to listen", self.listens, 15, 0.2)
        return self

    def listens(self) -> bool:
        with socket.socket() as probe:
            probe.settimeout(1)
            return probe.connect_ex(("127.0.0.1", self.port)) == 0

    def stop(self) -> None:
        """The source goes away (connection refused), as a camera losing power does."""
        if self.proc and self.proc.poll() is None:
            os.killpg(self.proc.pid, signal.SIGKILL)
            self.proc.wait(10)

    def freeze(self) -> None:
        """The camera stays connected but stops sending (a hung camera)."""
        if self.proc and self.proc.poll() is None:
            os.killpg(self.proc.pid, signal.SIGSTOP)

    def thaw(self) -> None:
        if self.proc and self.proc.poll() is None:
            os.killpg(self.proc.pid, signal.SIGCONT)

    def stop_keyframes(self) -> None:
        """Every picture keeps coming except keyframes (a stream nothing can start from)."""
        if self.proc and self.proc.poll() is None:
            os.kill(self.proc.pid, signal.SIGUSR1)

    def send_keyframes(self) -> None:
        if self.proc and self.proc.poll() is None:
            os.kill(self.proc.pid, signal.SIGUSR2)
