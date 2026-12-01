"""A recorder in a sandbox: private config, data, state, home, recordings and socket.

Nothing here touches the developer's own NeuroWatch service or configuration:
every path the backend reads or writes (``NW_CONFIG``, ``XDG_*``, ``HOME``, the
control socket, the recordings) lives under one short temporary directory, the
camera-event port is switched off (``events.push_port = 0``), and ``NW_CLOUD_*`` /
``NW_SERVICE`` inherited from the shell are removed.
"""

from __future__ import annotations

import json
import os
import shutil
import signal
import subprocess
import tempfile
import time
from collections.abc import Callable
from pathlib import Path
from typing import Any

from .rpc import Rpc

REPO = Path(__file__).resolve().parents[3]


def backend_binary() -> Path:
    """The debug build (``cargo build -p nw-backend``), or ``NW_BACKEND_BIN``.

    A debug build is required for the cloud tests: release builds link only to the
    real NeuroWatch Cloud and ignore ``NW_CLOUD_ENDPOINT``.
    """
    override = os.environ.get("NW_CORE_BACKEND") or os.environ.get("NW_BACKEND_BIN")
    path = Path(override) if override else REPO / "target" / "debug" / "nw-backend"
    if not path.exists():
        raise FileNotFoundError(f"{path} does not exist; run `cargo build -p nw-backend` first")
    return path


def wait_for(what: str, check: Callable[[], Any], timeout: float, interval: float = 0.5) -> Any:
    """Poll `check` until it returns something truthy; fail with `what` on timeout."""
    deadline = time.monotonic() + timeout
    last: Exception | None = None
    while True:
        try:
            value = check()
            if value:
                return value
        except Exception as error:
            last = error
        if time.monotonic() >= deadline:
            raise AssertionError(
                f"timed out after {timeout:.0f}s waiting for {what}"
                + (f" (last error: {last})" if last else "")
            )
        time.sleep(interval)


def camera_entry(camera_id: str, name: str, url: str, *, record: bool = True) -> dict[str, Any]:
    return {
        "id": camera_id,
        "name": name,
        "url": url,
        "sub_url": None,
        "username": None,
        "password_b64": None,
        "transport": "tcp",
        "notes": "",
        "wall_position": None,
        "recording": {
            "local": {"enabled": record, "storage_path": None, "quota_gb": None},
            "mode": "continuous",
        },
    }


class Backend:
    """One running ``nw-backend`` (or ``nw-backend --supervise``) process."""

    def __init__(
        self, sandbox: Sandbox, args: list[str], env: dict[str, str], binary: Path | None = None
    ) -> None:
        self.sandbox = sandbox
        self.log_path = (
            sandbox.root / f"backend-{len(list(sandbox.root.glob('backend-*.log')))}.log"
        )
        self._log = self.log_path.open("wb")
        self.proc = subprocess.Popen(
            [*sandbox.wrapper, str(binary or backend_binary()), *args],
            env=env,
            stdout=self._log,
            stderr=subprocess.STDOUT,
            cwd=sandbox.root,
            start_new_session=True,
        )

    def alive(self) -> bool:
        return self.proc.poll() is None

    def log(self) -> str:
        return self.log_path.read_text(errors="replace")

    def children(self) -> list[int]:
        """Process ids whose parent is this process (the supervised backend)."""
        found = []
        for entry in Path("/proc").iterdir():
            if not entry.name.isdigit():
                continue
            try:
                stat = (entry / "stat").read_text()
                parent = int(stat.rsplit(")", 1)[1].split()[1])
            except (OSError, ValueError, IndexError):
                continue
            if parent == self.proc.pid:
                found.append(int(entry.name))
        return found

    def stop(self, timeout: float = 40.0) -> None:
        """Ask for a graceful stop (SIGTERM) and wait; kill the group if it hangs."""
        if self.alive():
            try:
                os.kill(self.proc.pid, signal.SIGTERM)
                self.proc.wait(timeout)
            except subprocess.TimeoutExpired:
                self.kill_group()
        self._log.close()

    def kill_group(self) -> None:
        try:
            os.killpg(self.proc.pid, signal.SIGKILL)
        except ProcessLookupError:
            pass
        self.proc.wait(10)


class Sandbox:
    def __init__(
        self,
        name: str,
        *,
        tz: str | None = None,
        extra_env: dict[str, str] | None = None,
        wrapper: list[str] | None = None,
        keep: bool = False,
    ) -> None:
        # Unix socket paths are limited to ~108 bytes: keep the directory short.
        base = os.environ.get("XDG_RUNTIME_DIR") or tempfile.gettempdir()
        self.root = Path(tempfile.mkdtemp(prefix=f"nwc-{name[:8]}-", dir=base))
        self.keep = keep or os.environ.get("NW_CORE_KEEP") == "1"
        for sub in ("config", "data", "state", "cache", "home", "rec"):
            (self.root / sub).mkdir()
        self.config_path = self.root / "config" / "config.json"
        self.sock = self.root / "c.sock"
        self.rec = self.root / "rec"
        self.rpc = Rpc(self.sock)
        self.tz = tz
        self.extra_env = dict(extra_env or {})
        self.wrapper = wrapper or []
        self.backends: list[Backend] = []

    # ---- configuration ---------------------------------------------------

    def write_config(
        self,
        cameras: list[dict[str, Any]],
        *,
        segment_minutes: int = 1,
        disk_threshold_percent: int = 0,
        storage_path: Path | None = None,
        extra: dict[str, Any] | None = None,
    ) -> None:
        config: dict[str, Any] = {
            "version": 4,
            "site_name": "core-test",
            "wall": {"rows": 2, "cols": 2, "auto_fit": True, "page_interval_sec": 0},
            "cameras": cameras,
            "ui": {"theme": "dark", "fullscreen": False},
            "recording": {
                "storage_path": str(storage_path or self.rec),
                "segment_minutes": segment_minutes,
                "pre_buffer_sec": 10,
                "local_all_cameras": True,
                "disk_threshold_percent": disk_threshold_percent,
            },
            # The camera-event listener is the recorder's one LAN port: never in tests.
            "events": {"retention_days": 30, "push_port": 0},
        }
        config.update(extra or {})
        self.config_path.write_text(json.dumps(config, indent=2))

    def read_config(self) -> dict[str, Any]:
        return json.loads(self.config_path.read_text())

    # ---- processes -------------------------------------------------------

    def env(self) -> dict[str, str]:
        env = {
            k: v
            for k, v in os.environ.items()
            if not k.startswith(
                (
                    "NW_CLOUD",
                    "NW_SERVICE",
                    "NW_SUPERVISED",
                    "NW_RESTARTS",
                    "NW_PREVIOUS_EXIT",
                    "NW_SUPERVISOR_PID",
                    "NW_DEV_",
                )
            )
        }
        env.update(
            XDG_CONFIG_HOME=str(self.root / "config"),
            XDG_DATA_HOME=str(self.root / "data"),
            XDG_STATE_HOME=str(self.root / "state"),
            XDG_CACHE_HOME=str(self.root / "cache"),
            HOME=str(self.root / "home"),
            NW_CONFIG=str(self.config_path),
            NW_IPC_ENDPOINT=f"unix:{self.sock}",
            NW_HEADLESS="1",
            NW_GPU_VIDEO="0",
            RUST_LOG=env.get("RUST_LOG", "info"),
        )
        env.pop("XDG_RUNTIME_DIR", None)  # the socket path is explicit
        if self.tz:
            env["TZ"] = self.tz
        env.update(self.extra_env)
        return env

    def start(
        self, *, supervised: bool = False, wait: float = 90.0, binary: Path | None = None
    ) -> Backend:
        args = ["--supervise"] if supervised else []
        backend = Backend(self, args, self.env(), binary)
        self.backends.append(backend)
        try:
            wait_for(
                "the recorder to answer on its socket",
                lambda: self._answers(backend),
                wait,
                interval=0.5,
            )
        except AssertionError:
            tail = backend.log()[-3000:]
            raise AssertionError(f"the recorder did not answer; its log:\n{tail}") from None
        return backend

    def _answers(self, backend: Backend) -> bool:
        if not backend.alive():
            raise AssertionError(
                f"the recorder exited with {backend.proc.returncode}:\n{backend.log()[-3000:]}"
            )
        return self.rpc.answers()

    def close(self) -> None:
        for backend in reversed(self.backends):
            if backend.alive():
                backend.stop()
        # Anything a killed supervisor left behind (the backend child) goes too.
        for backend in self.backends:
            try:
                os.killpg(backend.proc.pid, signal.SIGKILL)
            except (ProcessLookupError, PermissionError):
                pass
        if self.keep:
            print(f"sandbox kept: {self.root}")
        else:
            shutil.rmtree(self.root, ignore_errors=True)

    def log_text(self) -> str:
        return "\n".join(b.log() for b in self.backends)

    # ---- recordings ------------------------------------------------------

    def segments_on_disk(self, root: Path | None = None) -> list[Path]:
        base = root or self.rec
        return sorted(p for p in base.rglob("*.mkv") if p.is_file())

    def indexed(self, camera_id: str) -> list[dict[str, Any]]:
        return list(self.rpc("recording.list_segments", {"id": camera_id}))

    def recording_states(self) -> dict[str, str]:
        return dict(self.rpc("recording.status_all"))
