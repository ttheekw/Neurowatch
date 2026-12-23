"""Install, start, stop and check the NeuroWatch background service.

The backend runs as a per-user background service that outlives the desktop
UI, so cameras keep recording with the window closed:

* **Linux**: a systemd user service (``neurowatch-backend.service``), enabled
  so it starts at login and restarted if it crashes. Without a systemd user
  manager the backend is started as a detached process instead.
* **Windows**: a detached per-user process, started by the tray at login (a
  ``Run`` entry). With "Record from boot" a Task Scheduler task starts it when
  Windows starts instead, as the same user without a sign-in
  (``boot_task``); every start then goes through that task.

A detached backend runs as ``nw-backend --supervise`` (``SUPERVISE_FLAG``):
a small supervisor process that runs the backend and starts it again when it
stops unexpectedly, as systemd does for its unit (``crates/nw-backend/src/
supervise.rs``). Stopping the backend on request ends the supervisor too.

The tray (``neurowatch.tray``) is registered to start at login on both
platforms. ``autostart=False`` (``--no-autostart``) starts the service for
this session only and registers nothing.

The service runs in one of two **modes**: ``desktop`` (the desktop UI shows
its cameras) or ``headless`` (``NW_HEADLESS=1``: no frame memory for a UI,
settings managed from the web portal). Opening the desktop app asks for
desktop, ``neurowatch --headless`` for headless; a running service in the
other mode is restarted in the one asked for, and the mode last asked for is
the one that starts at login. Headless autostart also enables systemd
lingering, so the service starts at boot on a machine nobody logs in to, and
registers no tray.

In a source checkout the service is the dev supervisor
(``neurowatch.service.dev``), which rebuilds and restarts the backend when its
code changes.
"""

from __future__ import annotations

import getpass
import json
import logging
import os
import shlex
import shutil
import subprocess
import sys
import time
from collections.abc import Callable, Mapping, Sequence
from dataclasses import dataclass, field, replace
from pathlib import Path
from typing import Any, NoReturn

from neurowatch.cloud.key_lock import CloudKeyLock
from neurowatch.service import probe
from neurowatch.service.background_portal import BackgroundPortalError, request_background
from neurowatch.service.boot_task import TASK_NAME, BootTask, BootTaskError
from neurowatch.service.lock import InstanceLock
from neurowatch.service.paths import (
    DEFAULT_WINDOWS_ENDPOINT,
    IS_WINDOWS,
    SERVICE_NAME,
    host_environment,
    in_flatpak,
    inherited_library_path,
    lock_path,
    log_path,
    login_runtime_dir,
    packaged_backend,
    python_command,
    read_unit_endpoint,
    service_endpoint,
    source_root,
    state_dir,
    systemd_unit_path,
    ui_command,
)
from neurowatch.service.startup import StartupPrefs, load_prefs, save_prefs
from neurowatch.utils.private_files import open_private

logger = logging.getLogger(__name__)

#: How long a packaged backend may take to answer after starting.
START_TIMEOUT_S = 30.0
#: The dev supervisor builds the backend first; a cold build takes minutes.
DEV_START_TIMEOUT_S = 900.0
#: Windows, "Record from boot": how long the startup task may take to begin
#: running before a start falls back to a recorder for this session.
BOOT_TASK_LAUNCH_S = 10.0
#: The startup task's recorder failing at once is started again this many
#: times, this long apart; a run this long starts the count over.
BOOT_START_ATTEMPTS = 5
BOOT_RETRY_PAUSE_S = 30.0
BOOT_STABLE_AFTER_S = 600.0
STOP_TIMEOUT_S = 35.0  # the backend bounds its own shutdown at 15 s
#: Variables a systemd unit cannot inherit from the session that installs it:
#: the dev build's toolchain, and the backend's own settings (``NW_*``).
_DEV_ENV = (
    "PATH",
    "CXX",
    "CC",
    "CARGO_HOME",
    "CARGO_TARGET_DIR",
    "RUSTUP_HOME",
    "PKG_CONFIG_PATH",
)
_BACKEND_ENV_PREFIXES = ("NW_",)
#: SNAP_INSTANCE_NAME: in a snap the frame rings' names include it, so the
#: backend must see the value the app sees (``frame_reader.shm_name_prefix``).
_BACKEND_ENV = ("RUST_LOG", "GST_DEBUG", "SNAP_INSTANCE_NAME")
#: Launcher and UI settings that are not the backend's.
_NOT_BACKEND_ENV = {
    "NW_IPC_ENDPOINT",
    "NW_HEADLESS",
    "NW_SOURCE_ROOT",
    "NW_SERVICE",
    "NW_UPDATE_CHECK",
}
_DISPLAY_ENV = ("DISPLAY", "WAYLAND_DISPLAY", "XAUTHORITY")
_TRAY_DESKTOP = "neurowatch-tray.desktop"
#: Under Flatpak: the command the desktop agreed to start at sign-in.
_PORTAL_RECORD = "start-at-sign-in.json"
#: Next to it: a command the desktop is being asked to start (or may have
#: registered while its record could not be saved).
_PORTAL_PENDING_SUFFIX = ".pending"
_RUN_KEY = r"Software\Microsoft\Windows\CurrentVersion\Run"
_RUN_VALUE = "NeuroWatch"

DESKTOP, HEADLESS = "desktop", "headless"
#: Makes a packaged backend supervise itself (restarted after a crash).
SUPERVISE_FLAG = "--supervise"
_MODE_FILE = "service-mode"

Sleep = Callable[[float], None]
Runner = Callable[..., "subprocess.CompletedProcess[str]"]


class ServiceError(RuntimeError):
    """The service could not be installed, started or stopped."""


class StartAtSignInError(ServiceError):
    """Under Flatpak, the desktop did not change what starts at sign-in."""


@dataclass
class ServiceCommand:
    """What the service runs: the backend, or the dev supervisor."""

    argv: list[str]
    cwd: Path | None = None
    env: dict[str, str] = field(default_factory=dict)
    dev: bool = False
    headless: bool = False


def saved_mode() -> str:
    """The mode last asked for (desktop until one was)."""
    try:
        mode = (state_dir() / _MODE_FILE).read_text().strip()
    except OSError:
        return DESKTOP
    return mode if mode in (DESKTOP, HEADLESS) else DESKTOP


def save_mode(mode: str) -> None:
    try:
        (state_dir() / _MODE_FILE).write_text(mode)
    except OSError as error:
        logger.warning("Could not remember the service mode: %s", error)


def running_mode(status: Mapping[str, Any]) -> str:
    """The mode of a running backend (an older one reports none: desktop)."""
    return HEADLESS if status.get("headless") is True else DESKTOP


def supervised(command: ServiceCommand) -> ServiceCommand:
    """``command`` restarted after a crash when no service manager does it: a
    packaged backend under its own supervisor. The dev supervisor already
    restarts a crashed backend."""
    if command.dev or SUPERVISE_FLAG in command.argv:
        return command
    return replace(command, argv=[*command.argv, SUPERVISE_FLAG])


def _windows_process_ids() -> set[int] | None:
    """The processes Windows lists as running, every session's included: one
    that has ended is not listed, even while something still holds a handle
    to it. None when the list cannot be read."""
    import ctypes

    class ProcessEntry(ctypes.Structure):  # PROCESSENTRY32W
        _fields_ = [
            ("dwSize", ctypes.c_uint32),
            ("cntUsage", ctypes.c_uint32),
            ("th32ProcessID", ctypes.c_uint32),
            ("th32DefaultHeapID", ctypes.c_size_t),
            ("th32ModuleID", ctypes.c_uint32),
            ("cntThreads", ctypes.c_uint32),
            ("th32ParentProcessID", ctypes.c_uint32),
            ("pcPriClassBase", ctypes.c_int32),
            ("dwFlags", ctypes.c_uint32),
            ("szExeFile", ctypes.c_wchar * 260),
        ]

    try:
        kernel32: Any = ctypes.WinDLL("kernel32", use_last_error=True)  # type: ignore[attr-defined,unused-ignore]
        kernel32.CreateToolhelp32Snapshot.argtypes = [ctypes.c_uint32, ctypes.c_uint32]
        kernel32.CreateToolhelp32Snapshot.restype = ctypes.c_void_p
        kernel32.Process32FirstW.argtypes = [ctypes.c_void_p, ctypes.c_void_p]
        kernel32.Process32NextW.argtypes = [ctypes.c_void_p, ctypes.c_void_p]
        kernel32.CloseHandle.argtypes = [ctypes.c_void_p]
        snapshot = kernel32.CreateToolhelp32Snapshot(0x2, 0)  # TH32CS_SNAPPROCESS
        if snapshot in (None, ctypes.c_void_p(-1).value):
            return None
        try:
            entry = ProcessEntry()
            entry.dwSize = ctypes.sizeof(ProcessEntry)
            pids: set[int] = set()
            more = kernel32.Process32FirstW(snapshot, ctypes.byref(entry))
            while more:
                pids.add(int(entry.th32ProcessID))
                more = kernel32.Process32NextW(snapshot, ctypes.byref(entry))
            # ERROR_NO_MORE_FILES: the whole list was read.
            complete = int(ctypes.get_last_error()) == 18  # type: ignore[attr-defined,unused-ignore]
            return pids if pids and complete else None
        finally:
            kernel32.CloseHandle(snapshot)
    except (AttributeError, OSError):
        return None


def process_alive(pid: int) -> bool:
    """Whether process ``pid`` still runs (a zombie waiting to be reaped has
    ended)."""
    if pid <= 0:
        return False
    if IS_WINDOWS:
        import ctypes

        kernel32: Any = ctypes.WinDLL("kernel32", use_last_error=True)  # type: ignore[attr-defined,unused-ignore]
        kernel32.OpenProcess.argtypes = [ctypes.c_ulong, ctypes.c_int, ctypes.c_ulong]
        kernel32.OpenProcess.restype = ctypes.c_void_p
        kernel32.GetExitCodeProcess.argtypes = [ctypes.c_void_p, ctypes.c_void_p]
        kernel32.CloseHandle.argtypes = [ctypes.c_void_p]
        handle = kernel32.OpenProcess(0x1000, False, pid)  # QUERY_LIMITED_INFORMATION
        if not handle:
            # Access denied: it is where this session may not look (a recorder
            # the startup task started, in session 0). Windows says so of one
            # that has ended too, for as long as anything holds a handle to
            # it: only its list of processes tells them apart. Any other
            # error: there is no such process.
            if int(ctypes.get_last_error()) != 5:  # type: ignore[attr-defined,unused-ignore]
                return False
            listed = _windows_process_ids()
            return listed is None or pid in listed
        try:
            code = ctypes.c_ulong()
            if not kernel32.GetExitCodeProcess(handle, ctypes.byref(code)):
                return False
            return code.value == 259  # STILL_ACTIVE
        finally:
            kernel32.CloseHandle(handle)
    try:
        os.kill(pid, 0)
    except ProcessLookupError:
        return False
    except PermissionError:
        return True
    try:
        state = Path(f"/proc/{pid}/stat").read_text().rsplit(")", 1)[1].split()[0]
    except (OSError, IndexError):
        return True
    return state != "Z"


def service_pids(status: Mapping[str, Any]) -> list[int]:
    """The backend's process and, when it runs under one, its supervisor's."""
    return [
        pid
        for pid in (status.get("pid"), status.get("supervisor_pid"))
        if isinstance(pid, int) and not isinstance(pid, bool) and pid > 0
    ]


def backend_environment() -> dict[str, str]:
    """The backend's settings from this environment, for the service."""
    return {
        name: value
        for name, value in os.environ.items()
        if value
        and name not in _NOT_BACKEND_ENV
        and (name.startswith(_BACKEND_ENV_PREFIXES) or name in _BACKEND_ENV)
    }


def source_gstreamer_env(root: Path) -> dict[str, str]:
    """Prefer the verified VA bug-fix runtime installed for a source checkout."""
    if not sys.platform.startswith("linux"):
        return {}
    runtime = root / ".cache" / "gstreamer-1.24.13"
    plugins = next(runtime.glob("lib/*/gstreamer-1.0"), None)
    if plugins is None or not (plugins / "libgstva.so").is_file():
        return {}
    libdir = plugins.parent

    def prepend(path: Path, current: str | None) -> str:
        value = str(path)
        existing = current.split(os.pathsep) if current else []
        return os.pathsep.join([value, *(part for part in existing if part != value)])

    return {
        "LD_LIBRARY_PATH": prepend(libdir, os.environ.get("LD_LIBRARY_PATH")),
        "GST_PLUGIN_PATH_1_0": prepend(plugins, os.environ.get("GST_PLUGIN_PATH_1_0")),
        "GST_REGISTRY_1_0": str(root / ".cache" / "gstreamer-registry-1.24.13.bin"),
    }


def release_gstreamer_version(root: Path) -> str | None:
    """The GStreamer version release packages bundle (``build_release_gstreamer.sh``)."""
    try:
        text = (root / "scripts" / "build_release_gstreamer.sh").read_text(encoding="utf-8")
    except OSError:
        return None
    for line in text.splitlines():
        if line.startswith("GST_VERSION="):
            return line.split("=", 1)[1].strip()
    return None


def source_gstreamer_sdk(root: Path) -> Path | None:
    """The release GStreamer a source checkout runs its backend on: what the
    packages ship, so development meets what users get.

    Unset: ``.cache/gstreamer-sdk-<version>`` (built by
    ``scripts/install_gstreamer_dev_sdk.sh``) when it is there, else the system's.
    ``0``: the system's. ``1``: that folder, and any other value a directory: asked
    for but missing is an error, never a silent fallback to the system's.
    """
    value = os.environ.get("NW_GSTREAMER_SDK", "").strip()
    if value == "0":
        return None
    if value == "":
        version = release_gstreamer_version(root)
        sdk = root / ".cache" / f"gstreamer-sdk-{version}"
        return sdk if version and (sdk / "lib" / "gstreamer-1.0").is_dir() else None
    if value == "1":
        version = release_gstreamer_version(root)
        if version is None:
            raise ServiceError(
                "NW_GSTREAMER_SDK: no GST_VERSION in scripts/build_release_gstreamer.sh"
            )
        sdk = root / ".cache" / f"gstreamer-sdk-{version}"
    else:
        sdk = Path(value).expanduser()
    if not (sdk / "lib" / "gstreamer-1.0").is_dir():
        raise ServiceError(
            f"NW_GSTREAMER_SDK: no GStreamer runtime at {sdk}; "
            "build it with scripts/install_gstreamer_dev_sdk.sh"
        )
    return sdk


def gstreamer_sdk_env(sdk: Path, cache: Path) -> dict[str, str]:
    """Run on a release GStreamer SDK alone (its plugins only, as a bundle does).

    For the backend process only: the build links the system's development files.
    """
    plugins = str(sdk / "lib" / "gstreamer-1.0")
    return {
        "PATH": os.pathsep.join([str(sdk / "bin"), os.environ.get("PATH", "")]),
        "LD_LIBRARY_PATH": bundled_library_path(sdk),
        "GST_PLUGIN_PATH_1_0": plugins,
        "GST_PLUGIN_SYSTEM_PATH_1_0": plugins,
        "GST_PLUGIN_SCANNER_1_0": str(sdk / "libexec" / "gstreamer-1.0" / "gst-plugin-scanner"),
        "GST_REGISTRY_1_0": str(cache / f"gstreamer-registry-{sdk.name}.bin"),
    }


def service_command(endpoint: str | None = None, mode: str = DESKTOP) -> ServiceCommand:
    """What the service runs, with the settings it gets when (re)started."""
    headless = mode == HEADLESS
    env = {
        **backend_environment(),
        "NW_IPC_ENDPOINT": endpoint or service_endpoint(),
        # Explicit either way: an NW_HEADLESS left in a shell must not decide.
        "NW_HEADLESS": "1" if headless else "0",
    }
    root = source_root()
    if root is not None:
        for name in _DEV_ENV:
            value = os.environ.get(name)
            if value:
                env[name] = value
        # A release GStreamer (NW_GSTREAMER_SDK, forwarded with the other NW_*
        # settings) replaces the system's in the dev supervisor's backend;
        # checked here so a missing one fails the start.
        if source_gstreamer_sdk(root) is None:
            env.update(source_gstreamer_env(root))
        argv = python_command("neurowatch.service", "supervise", windowless=True)
        return ServiceCommand(argv, cwd=root, env=env, dev=True, headless=headless)
    backend = packaged_backend()
    if backend is None:
        raise ServiceError("The NeuroWatch backend (nw-backend) was not found next to the app")
    env.update(bundled_gstreamer_env(backend.parent.parent))
    return ServiceCommand([str(backend)], cwd=backend.parent, env=env, headless=headless)


def bundled_gstreamer_env(base: Path) -> dict[str, str]:
    """The matched GStreamer runtime shipped in ``<base>/gstreamer``.

    The service may start at login from the tray, not through the bundle's
    launcher, so it sets this up itself on both Linux and Windows.
    """
    gst = base / "gstreamer"
    if not gst.is_dir():
        return {}
    plugins = str(gst / "lib" / "gstreamer-1.0")
    scanner = "gst-plugin-scanner.exe" if IS_WINDOWS else "gst-plugin-scanner"
    path = os.pathsep.join([str(gst / "bin"), str(base / "bin"), os.environ.get("PATH", "")])
    if IS_WINDOWS:
        registry_dir = Path(os.environ.get("LOCALAPPDATA") or Path.home() / "AppData/Local")
        registry_dir /= "Neurowatch"
    else:
        registry_dir = Path(os.environ.get("XDG_CACHE_HOME") or Path.home() / ".cache")
        registry_dir /= "neurowatch"
    env = {
        "PATH": path,
        "GST_PLUGIN_PATH_1_0": plugins,
        "GST_PLUGIN_SYSTEM_PATH_1_0": plugins,
        "GST_PLUGIN_SCANNER_1_0": str(gst / "libexec" / "gstreamer-1.0" / scanner),
        "GST_REGISTRY_1_0": str(registry_dir / "gstreamer-registry.bin"),
    }
    if IS_WINDOWS:
        env["GIO_MODULE_DIR"] = str(gst / "lib" / "gio" / "modules")
    else:
        env["LD_LIBRARY_PATH"] = backend_library_path(gst)
    return env


def backend_library_path(
    gst: Path,
    environ: Mapping[str, str] | None = None,
    *,
    bundle: str | None = None,
    has_library: Callable[[str], bool] | None = None,
) -> str:
    """The bundled GStreamer's libraries first, then the library path the
    session started NeuroWatch with: packaging such as a Snap puts libraries
    it ships there, and plugins load their dependencies (the ALSA, Opus,
    PulseAudio and V4L2 plugins link system libraries) from it. The UI's
    PyInstaller folder is never inherited: it belongs to the
    UI's Python/Qt bundle and can substitute incompatible backend libraries.
    Without an inherited path this is ``bundled_library_path`` alone."""
    paths: dict[str, str] = {}
    for entry in [
        *bundled_library_path(gst, has_library).split(os.pathsep),
        *inherited_library_path(environ, bundle=bundle),
    ]:
        paths.setdefault(os.path.normpath(entry), entry)
    return os.pathsep.join(paths.values())


def bundled_library_path(gst: Path, has_library: Callable[[str], bool] | None = None) -> str:
    """The bundled GStreamer's libraries, plus its nettle 3 (for librtmp) only
    on a system without nettle 3 of its own (Arch: nettle 4 only). A system
    with nettle 3 keeps its own: its TLS library may need a newer one."""
    has_library = has_library or _system_has_library
    paths = [str(gst / "lib")]
    fallback = gst / "lib" / "nettle3"
    if fallback.is_dir() and not has_library("libnettle.so.8"):
        paths.append(str(fallback))
    return os.pathsep.join(paths)


def _system_has_library(soname: str) -> bool:
    import ctypes

    try:
        ctypes.CDLL(soname)
    except OSError:
        return False
    return True


def systemd_unit(command: ServiceCommand) -> str:
    """The systemd user unit that runs ``command``."""
    lines = [
        "# Written by NeuroWatch; `neurowatch service uninstall` removes it.",
        "[Unit]",
        "Description=NeuroWatch backend (camera capture and recording)"
        + (", headless" if command.headless else "")
        + (" - development build" if command.dev else ""),
        "",
        "[Service]",
        "Type=simple",
        f"ExecStart={_unit_exec(command.argv)}",
    ]
    if command.cwd is not None:
        lines.append(f"WorkingDirectory={_unit_escape(_one_line(str(command.cwd), 'directory'))}")
    for name, value in sorted(command.env.items()):
        lines.append(f'Environment="{_unit_escape(_one_line(f"{name}={value}", "variable"))}"')
    lines += [
        "Restart=on-failure",
        "RestartSec=3",
        f"TimeoutStopSec={int(STOP_TIMEOUT_S)}",
        "",
        "[Install]",
        "WantedBy=default.target",
        "",
    ]
    return "\n".join(lines)


def _one_line(value: str, what: str) -> str:
    """``value``, refused when it has a line break: in a unit or a desktop entry
    it would start a new setting."""
    if any(ch in value for ch in "\r\n\x00"):
        raise ServiceError(f"The {what} contains a line break, which a startup file cannot hold")
    return value


def _unit_escape(value: str) -> str:
    return value.replace("\\", "\\\\").replace('"', '\\"').replace("%", "%%")


def _unit_exec(argv: Sequence[str]) -> str:
    """An ``ExecStart=`` line value: quoted, with systemd's own escapes undone
    (``%`` specifiers, ``$`` variables and backslash sequences)."""
    text = shlex.join(_one_line(str(arg), "command") for arg in argv)
    return text.replace("\\", "\\\\").replace("%", "%%").replace("$", "$$")


_DESKTOP_SAFE = frozenset("abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789_-./:=+@,")


def _desktop_exec(argv: Sequence[str]) -> str:
    """An ``Exec=`` value of a desktop entry: arguments quoted per the spec
    (reserved characters backslash-escaped inside double quotes), ``%`` doubled
    so no field code is expanded, then the string-value escape for backslashes."""
    parts: list[str] = []
    for raw in argv:
        arg = _one_line(str(raw), "command")
        if arg and all(ch in _DESKTOP_SAFE for ch in arg):
            parts.append(arg)
            continue
        quoted = "".join("\\" + ch if ch in '"`$\\' else ch for ch in arg)
        parts.append('"' + quoted.replace("%", "%%") + '"')
    return " ".join(parts).replace("\\", "\\\\")


def tray_desktop_entry(argv: Sequence[str]) -> str:
    """XDG autostart entry that starts the tray at login (Linux)."""
    return "\n".join(
        [
            "[Desktop Entry]",
            "Type=Application",
            "Name=NeuroWatch",
            "Comment=NeuroWatch background service status",
            f"Exec={_desktop_exec(argv)}",
            "Icon=video-display",
            "Terminal=false",
            "X-GNOME-Autostart-enabled=true",
            "NoDisplay=true",
            "",
        ]
    )


class SystemdUser:
    """``systemctl --user`` for the backend's unit (Linux)."""

    def __init__(self, runner: Runner = subprocess.run, unit_dir: Path | None = None) -> None:
        self._run = runner
        self.unit_dir = unit_dir or systemd_unit_path().parent
        self.unit_name = f"{SERVICE_NAME}.service"
        #: Why the last ``available()`` found no user manager, in plain words.
        self.unavailable_reason: str | None = None

    @property
    def unit_path(self) -> Path:
        return self.unit_dir / self.unit_name

    def available(self) -> bool:
        if IS_WINDOWS:
            return False
        if shutil.which("systemctl") is None:
            self.unavailable_reason = "systemctl was not found"
            return False
        result = self._systemctl("show-environment", check=False)
        if result.returncode == 0:
            self.unavailable_reason = None
            return True
        detail = (result.stderr or result.stdout or "").strip().splitlines()
        self.unavailable_reason = (
            "no systemd user manager answered (systemctl --user: "
            f"{detail[-1] if detail else f'exit {result.returncode}'})"
        )
        logger.info("systemd user services are not available: %s", self.unavailable_reason)
        return False

    def installed(self) -> bool:
        return self.unit_path.is_file()

    def unit_endpoint(self) -> str | None:
        """The IPC endpoint the installed unit's service listens on."""
        return read_unit_endpoint(self.unit_path)

    def active(self) -> bool:
        result = self._systemctl("is-active", self.unit_name, check=False)
        return result.stdout.strip() in ("active", "activating", "reloading")

    def enabled(self) -> bool:
        result = self._systemctl("is-enabled", self.unit_name, check=False)
        return result.stdout.strip() == "enabled"

    def install(self, command: ServiceCommand, *, enable: bool) -> None:
        text = systemd_unit(command)
        current = self.unit_path.read_text() if self.installed() else None
        if current != text:
            self.unit_dir.mkdir(parents=True, exist_ok=True)
            self.unit_path.write_text(text)
            self._systemctl("daemon-reload")
            logger.info("Wrote systemd user unit %s", self.unit_path)
        if enable and not self.enabled():
            self._systemctl("enable", self.unit_name)
            logger.info("Enabled %s at login", self.unit_name)

    def uninstall(self) -> None:
        if not self.installed():
            return
        self._systemctl("disable", "--now", self.unit_name, check=False)
        self.unit_path.unlink(missing_ok=True)
        self._systemctl("daemon-reload", check=False)
        self._systemctl("reset-failed", self.unit_name, check=False)

    def start(self) -> None:
        # The backend opens X11 video windows for native overlays; a user
        # manager started before the desktop may not have the display yet.
        names = [name for name in _DISPLAY_ENV if os.environ.get(name)]
        if names:
            self._systemctl("import-environment", *names, check=False)
        self._systemctl("reset-failed", self.unit_name, check=False)
        self._systemctl("start", "--no-block", self.unit_name)

    def stop(self) -> None:
        self._systemctl("stop", self.unit_name)

    def failed(self) -> bool:
        return self._systemctl("is-failed", self.unit_name, check=False).stdout.strip() == "failed"

    def lingering(self) -> bool:
        """Whether this user's services start at boot, without a login."""
        result = self._loginctl("show-user", getpass.getuser(), "--property=Linger", "--value")
        return result.returncode == 0 and result.stdout.strip() == "yes"

    def enable_linger(self) -> bool:
        """Start this user's services at boot (a headless machine nobody logs
        in to). Allowed for one's own account on common distributions."""
        if self.lingering():
            return True
        result = self._loginctl("enable-linger")
        if result.returncode != 0:
            logger.warning(
                "Could not enable lingering (%s); NeuroWatch starts at login, not at boot."
                " To start it at boot: sudo loginctl enable-linger %s",
                (result.stderr or result.stdout).strip(),
                getpass.getuser(),
            )
            return False
        logger.info("Enabled lingering: NeuroWatch starts at boot")
        return True

    def disable_linger(self) -> bool:
        """Start this user's services at login again, not at boot."""
        if not self.lingering():
            return True
        result = self._loginctl("disable-linger")
        if result.returncode != 0:
            logger.warning(
                "Could not disable lingering (%s): sudo loginctl disable-linger %s",
                (result.stderr or result.stdout).strip(),
                getpass.getuser(),
            )
            return False
        logger.info("Disabled lingering: NeuroWatch starts at login")
        return True

    def _loginctl(self, *args: str) -> subprocess.CompletedProcess[str]:
        try:
            return self._run(
                ["loginctl", *args],
                capture_output=True,
                text=True,
                timeout=30,
                env=_system_tool_env(),
            )
        except (OSError, subprocess.TimeoutExpired) as error:
            return subprocess.CompletedProcess(args, 1, "", str(error))

    def _systemctl(self, *args: str, check: bool = True) -> subprocess.CompletedProcess[str]:
        try:
            result = self._run(
                ["systemctl", "--user", *args],
                capture_output=True,
                text=True,
                timeout=60,
                env=_system_tool_env(),
            )
        except (OSError, subprocess.TimeoutExpired) as error:
            if check:
                raise ServiceError(f"systemctl --user {' '.join(args)} failed: {error}") from error
            return subprocess.CompletedProcess(args, 1, "", str(error))
        if check and result.returncode != 0:
            detail = (result.stderr or result.stdout).strip()
            raise ServiceError(f"systemctl --user {' '.join(args)} failed: {detail}")
        return result


def _system_tool_env() -> dict[str, str]:
    """The environment for ``systemctl`` and ``loginctl``: the system's own
    libraries (a packaged build's bundled ones can stop them from starting),
    and the user's runtime folder when the session did not set one (it holds
    the user manager's bus)."""
    env = host_environment()
    if not env.get("XDG_RUNTIME_DIR"):
        runtime = login_runtime_dir()
        if runtime is not None:
            env["XDG_RUNTIME_DIR"] = str(runtime)
    return env


def _remove_quietly(path: Path) -> None:
    """Remove a file that is no longer needed; one that stays is only logged."""
    try:
        path.unlink(missing_ok=True)
    except OSError as error:
        logger.warning("Could not remove %s: %s", path, error)


class LoginItems:
    """Start the tray at login: XDG autostart (Linux), a ``Run`` value (Windows).

    Inside a Flatpak sandbox the XDG autostart folder is the sandbox's own,
    which the desktop session never reads: the desktop's Background portal
    adds (or removes) the entry on the host instead. The portal cannot be
    asked what it registered, so the command it agreed to is kept in the
    state folder (``_PORTAL_RECORD``). The record is written before the
    desktop is asked and put in place once it agreed; if that fails, the
    desktop is asked to undo the change. Removing the entry asks the desktop
    only when something was recorded, so a user who never turned starting at
    sign-in on is never asked."""

    def __init__(
        self,
        autostart_dir: Path | None = None,
        registry: Any = None,
        *,
        flatpak: bool | None = None,
        portal: Callable[..., None] = request_background,
        record: Path | None = None,
    ) -> None:
        self.autostart_dir = autostart_dir or (
            Path(os.environ.get("XDG_CONFIG_HOME") or Path.home() / ".config") / "autostart"
        )
        self._registry = registry
        self.flatpak = in_flatpak() if flatpak is None else flatpak
        self._portal = portal
        self._record = record

    def install(self, argv: Sequence[str]) -> None:
        if IS_WINDOWS:
            self._set_run_value(subprocess.list2cmdline(list(argv)))
            return
        if self.flatpak:
            self._portal_install([str(arg) for arg in argv])
            return
        path = self.autostart_dir / _TRAY_DESKTOP
        text = tray_desktop_entry(argv)
        if not path.is_file() or path.read_text() != text:
            self.autostart_dir.mkdir(parents=True, exist_ok=True)
            path.write_text(text)
            logger.info("Tray starts at login: %s", path)

    def uninstall(self) -> None:
        if IS_WINDOWS:
            self._set_run_value(None)
            return
        if self.flatpak:
            self._portal_uninstall()
            return
        (self.autostart_dir / _TRAY_DESKTOP).unlink(missing_ok=True)

    def installed(self) -> bool:
        if IS_WINDOWS:
            return self._get_run_value() is not None
        if self.flatpak:
            return self._recorded() is not None
        return (self.autostart_dir / _TRAY_DESKTOP).is_file()

    # -- Flatpak: the desktop's Background portal -------------------------

    def _record_path(self) -> Path:
        return self._record or state_dir() / _PORTAL_RECORD

    def _pending_path(self) -> Path:
        record = self._record_path()
        return record.with_name(record.name + _PORTAL_PENDING_SUFFIX)

    def _recorded(self) -> list[str] | None:
        try:
            value = json.loads(self._record_path().read_text())
        except (OSError, ValueError):
            return None
        if isinstance(value, list) and value and all(isinstance(arg, str) for arg in value):
            return value
        return None

    def _portal_install(self, argv: list[str]) -> None:
        previous = self._recorded()
        if previous == argv:
            return
        pending = self._pending_path()
        # Written before the desktop is asked: a folder that cannot be written
        # to (a full disk, no permission) then leaves the desktop unchanged.
        try:
            pending.parent.mkdir(parents=True, exist_ok=True)
            pending.write_text(json.dumps(argv))
        except OSError as error:
            _remove_quietly(pending)
            raise StartAtSignInError(f"its record could not be saved ({error})") from error
        try:
            self._ask_portal(autostart=True, commandline=argv)
        except StartAtSignInError:
            _remove_quietly(pending)
            raise
        try:
            pending.replace(self._record_path())
        except OSError as error:
            self._undo_portal_install(previous, error)
        logger.info("Tray starts at login (desktop background portal): %s", shlex.join(argv))

    def _undo_portal_install(self, previous: list[str] | None, error: OSError) -> NoReturn:
        """The desktop registered a command whose record could not be saved:
        ask it to go back to what the record says (the previous command, or
        nothing), so the two agree again."""
        try:
            if previous is None:
                self._ask_portal(autostart=False)
            else:
                self._ask_portal(autostart=True, commandline=previous)
        except StartAtSignInError as undo_error:
            # The pending record stays, so uninstall() still asks the desktop.
            raise StartAtSignInError(
                f"its record could not be saved ({error}) and undoing it failed"
                f" ({undo_error}), so the desktop may still start NeuroWatch at sign-in"
            ) from error
        _remove_quietly(self._pending_path())
        raise StartAtSignInError(f"its record could not be saved ({error})") from error

    def _portal_uninstall(self) -> None:
        record, pending = self._record_path(), self._pending_path()
        if not record.exists() and not pending.exists():
            return  # never registered: the desktop is not asked
        self._ask_portal(autostart=False)
        record.unlink(missing_ok=True)
        pending.unlink(missing_ok=True)

    def _ask_portal(self, **request: Any) -> None:
        try:
            self._portal(**request)
        except BackgroundPortalError as error:
            raise StartAtSignInError(str(error)) from error

    def _winreg(self) -> Any:
        if self._registry is not None:
            return self._registry
        import winreg

        return winreg

    def _set_run_value(self, command: str | None) -> None:
        reg = self._winreg()
        with reg.OpenKey(reg.HKEY_CURRENT_USER, _RUN_KEY, 0, reg.KEY_SET_VALUE) as key:
            if command is None:
                try:
                    reg.DeleteValue(key, _RUN_VALUE)
                except FileNotFoundError:
                    pass
            else:
                reg.SetValueEx(key, _RUN_VALUE, 0, reg.REG_SZ, command)

    def _get_run_value(self) -> str | None:
        reg = self._winreg()
        try:
            with reg.OpenKey(reg.HKEY_CURRENT_USER, _RUN_KEY) as key:
                value, _kind = reg.QueryValueEx(key, _RUN_VALUE)
        except FileNotFoundError:
            return None
        return str(value)


def shown_startup_prefs(
    prefs: StartupPrefs,
    login_items: LoginItems | None = None,
    key_lock: CloudKeyLock | None = None,
) -> StartupPrefs:
    """The startup choices as Settings shows them. Under Flatpak only the
    desktop can start NeuroWatch at sign-in, so it shows as on only once the
    desktop has agreed to. Windows: connecting to NeuroWatch Cloud before
    sign-in shows as the cloud key is locked."""
    if IS_WINDOWS:
        on_computer = prefs.at_boot and (key_lock or CloudKeyLock()).on_computer()
        prefs = replace(prefs, cloud_at_boot=on_computer)
    items = login_items if login_items is not None else LoginItems()
    if items.flatpak:
        return replace(prefs, at_login=items.installed())
    return prefs


# The largest capture of a detached service's raw output kept across a start.
CONSOLE_LOG_MAX_BYTES = 1024 * 1024


def console_log() -> Path:
    """Where a detached service's standard output and error go: what is printed
    outside its log (a crash before the log is set up, a library's own messages).
    The backend writes ``service.log`` itself, rotated by size
    (``NW_SERVICE_LOG_FILE``), so a redirect of everything into one file never grows
    for ever. A capture that has grown is set aside as ``.1`` (one kept) before the
    next start."""
    path = log_path("service-console")
    try:
        if path.stat().st_size > CONSOLE_LOG_MAX_BYTES:
            os.replace(path, path.with_name(path.name + ".1"))
    except OSError:
        pass  # none yet, or still held by a running service: appended to
    return path


def boot_log() -> Path:
    """The startup task's own lines (``service boot``), set aside as ``.1``
    once large, as ``console_log`` is."""
    path = log_path("boot-task")
    try:
        if path.stat().st_size > CONSOLE_LOG_MAX_BYTES:
            os.replace(path, path.with_name(path.name + ".1"))
    except OSError:
        pass
    return path


def boot_command() -> list[str]:
    """What the Windows startup task runs: ``neurowatch-ui.exe service boot``."""
    return python_command("neurowatch.service", "boot", windowless=True)


def start_foreground(command: ServiceCommand, log_file: Path) -> subprocess.Popen[Any]:
    """Start ``command`` as a child this process waits for (the startup task's
    recorder: Task Scheduler sees it running for as long as it records)."""
    env = {**os.environ, **command.env}
    log = open_private(log_file)
    kwargs: dict[str, Any] = {
        "cwd": str(command.cwd) if command.cwd else None,
        "env": env,
        "stdin": subprocess.DEVNULL,
        "stdout": log,
        "stderr": subprocess.STDOUT,
        "close_fds": True,
    }
    if IS_WINDOWS:
        kwargs["creationflags"] = subprocess.CREATE_NO_WINDOW  # type: ignore[attr-defined]
    try:
        return subprocess.Popen(command.argv, **kwargs)
    finally:
        log.close()


def _boot_recorder_gone() -> bool:
    """No startup task's ``service boot`` runs (it holds this lock while it does)."""
    lock = InstanceLock(lock_path("boot-recorder"))
    if not lock.acquire():
        return False
    lock.release()
    return True


def _boot_stop_note() -> Path:
    return state_dir() / "boot-task-stop-request"


def spawn_detached(command: ServiceCommand, log_file: Path) -> subprocess.Popen[Any]:
    """Start ``command`` so it outlives this process and its terminal."""
    env = {**os.environ, **command.env}
    log = open_private(log_file)  # owner only; the child keeps its own copy
    kwargs: dict[str, Any] = {
        "cwd": str(command.cwd) if command.cwd else None,
        "env": env,
        "stdin": subprocess.DEVNULL,
        "stdout": log,
        "stderr": subprocess.STDOUT,
        "close_fds": True,
    }
    try:
        if IS_WINDOWS:
            flags = (
                subprocess.DETACHED_PROCESS  # type: ignore[attr-defined]
                | subprocess.CREATE_NEW_PROCESS_GROUP  # type: ignore[attr-defined]
                | subprocess.CREATE_NO_WINDOW  # type: ignore[attr-defined]
            )
            try:
                return subprocess.Popen(
                    command.argv,
                    creationflags=flags | subprocess.CREATE_BREAKAWAY_FROM_JOB,  # type: ignore[attr-defined]
                    **kwargs,
                )
            except OSError:
                # A job that forbids breakaway: still detached from the console.
                return subprocess.Popen(command.argv, creationflags=flags, **kwargs)
        return subprocess.Popen(command.argv, start_new_session=True, **kwargs)
    finally:
        log.close()


class ServiceController:
    """The background service as one thing, whatever runs it."""

    def __init__(
        self,
        *,
        endpoint: str | None = None,
        systemd: SystemdUser | None = None,
        login_items: LoginItems | None = None,
        spawn: Callable[[ServiceCommand, Path], Any] = spawn_detached,
        status: Callable[[str], Mapping[str, Any] | None] | None = None,
        shutdown: Callable[[str], Any] | None = None,
        sleep: Sleep = time.sleep,
        alive: Callable[[int], bool] = process_alive,
        boot_task: BootTask | None = None,
        key_lock: CloudKeyLock | None = None,
        run_child: Callable[[ServiceCommand, Path], Any] = start_foreground,
    ) -> None:
        self.endpoint = endpoint or service_endpoint()
        self.systemd = systemd if systemd is not None else SystemdUser()
        self.login_items = login_items if login_items is not None else LoginItems()
        #: Windows: the task that starts the recorder when Windows starts.
        self.boot_task = boot_task if boot_task is not None else BootTask()
        #: Windows: whether the cloud key opens before its user signs in.
        self.key_lock = key_lock if key_lock is not None else CloudKeyLock()
        self._spawn = spawn
        self._run_child = run_child
        self._status = status or (lambda ep: probe.backend_status(ep, timeout=1.0))
        self._shutdown = shutdown or (lambda ep: probe.request("system.shutdown", endpoint=ep))
        self._sleep = sleep
        self._alive = alive
        self._systemd_ok: bool | None = None
        self._no_systemd_reason: str | None = None
        self._process: Any = None  # a detached service started here
        self._started_at = 0.0
        #: A startup delay the welcome screen can explain while this worker waits.
        self.startup_message: str | None = None

    # -- queries -------------------------------------------------------

    def status(self) -> Mapping[str, Any] | None:
        """``system.status`` of the running backend, or None when stopped."""
        return self._status(self.endpoint)

    def running(self) -> bool:
        return self.status() is not None

    def uses_systemd(self) -> bool:
        """systemd runs this service: a user manager is available, and its
        unit is not already another endpoint's (one unit per user; a service
        on another endpoint, such as a test's, must never rewrite or start
        the user's own)."""
        if self._systemd_ok is None:
            available = self.systemd.available()
            unit_endpoint = self.systemd.unit_endpoint() if available else None
            if unit_endpoint is not None and unit_endpoint != self.endpoint:
                logger.info(
                    "The systemd unit serves %s, not %s: running this service as a"
                    " background process instead",
                    unit_endpoint,
                    self.endpoint,
                )
                self._no_systemd_reason = (
                    f"the systemd unit already runs a NeuroWatch service on {unit_endpoint}"
                )
                available = False
            self._systemd_ok = available
        return self._systemd_ok

    def boot_task_applies(self) -> bool:
        """Windows, an installed build, the default endpoint: the recorder may
        start from the boot task. The task always runs the recorder on the
        default endpoint, so a service on another one (a test's, a release
        check's) never starts, stops or waits for it."""
        return IS_WINDOWS and source_root() is None and self.endpoint == DEFAULT_WINDOWS_ENDPOINT

    def starts_before_sign_in(self) -> bool:
        """Windows: this user's startup task starts the recorder at boot."""
        return self.boot_task_applies() and self.boot_task.installed()

    def describe(self) -> dict[str, Any]:
        """For ``neurowatch service status``."""
        status = self.status()
        systemd = self.uses_systemd() and self.systemd.installed()
        at_boot_task = self.starts_before_sign_in()
        if systemd and (status is None or self.systemd.active()):
            manager = "systemd user service"
        elif IS_WINDOWS and at_boot_task:
            manager = f"Windows startup task ({TASK_NAME}, runs without a sign-in)"
        elif IS_WINDOWS:
            manager = "per-user background process"
        else:
            manager = "background process"
        return {
            "running": status is not None,
            "endpoint": self.endpoint,
            "manager": manager,
            "mode": running_mode(status) if status else saved_mode(),
            "dev": source_root() is not None,
            "starts_at_login": self.starts_at_login(),
            "starts_at_boot": at_boot_task
            if IS_WINDOWS
            else saved_mode() == HEADLESS
            and self.uses_systemd()
            and self.starts_at_login()
            and self.systemd.lingering(),
            "status": dict(status) if status else None,
        }

    def starts_at_login(self) -> bool:
        if self.uses_systemd():
            return self.systemd.installed() and self.systemd.enabled()
        return self.login_items.installed()

    def autostart_problem(self, mode: str) -> str | None:
        """Why the service in ``mode`` does not start at boot (headless) or
        login (desktop) although starting was asked for, in plain words; None
        when it does, or when the user switched starting at sign-in off."""
        if not load_prefs().at_login:
            return None
        if IS_WINDOWS:
            return None if self.login_items.installed() else "its login entry is missing"
        if not self.uses_systemd():
            # Desktop mode: the tray's login item starts the service.
            if mode == DESKTOP and self.login_items.installed():
                return None
            reason = (
                self._no_systemd_reason
                or self.systemd.unavailable_reason
                or "systemd user services are not available"
            )
            return f"it is not registered to start by itself ({reason})"
        if not self.starts_at_login():
            return "it is not registered with systemd; run: neurowatch service install"
        if mode == HEADLESS and not self.systemd.lingering():
            return (
                "it starts at login, not at boot; to start it at boot run: "
                f"sudo loginctl enable-linger {getpass.getuser()}"
            )
        return None

    # -- install -------------------------------------------------------

    def install(self, *, autostart: bool = True, mode: str | None = None) -> None:
        """Register the service in ``mode`` (default: the last one); with
        ``autostart`` and the user's startup choice (``startup.StartupPrefs``)
        it starts at every login (headless, or "record from boot": at boot),
        with the desktop mode's tray or window. Otherwise nothing is
        registered."""
        prefs = load_prefs()
        if not autostart or not prefs.at_login:
            return
        mode = mode or saved_mode()
        command = service_command(self.endpoint, mode)
        if self.uses_systemd():
            self.systemd.install(command, enable=True)
            if mode == HEADLESS or prefs.at_boot:
                self.systemd.enable_linger()
        if mode == DESKTOP:
            self.login_items.install(
                ui_command()
                if prefs.open_window
                else python_command("neurowatch.tray", windowless=True)
            )

    def apply_startup(self, prefs: StartupPrefs) -> list[str]:
        """Save the user's startup choices and register (or unregister) the
        service to match. Returns what could not be done, in plain words."""
        save_prefs(prefs)
        problems: list[str] = []
        try:
            if prefs.at_login:
                self.install(autostart=True)
            else:
                self.uninstall()
        except StartAtSignInError as error:
            # Keep the choice to what really starts at sign-in, so Settings shows that.
            save_prefs(replace(prefs, at_login=self.login_items.installed()))
            turn = "on" if prefs.at_login else "off"
            problems.append(f"Could not turn {turn} starting at sign-in: {error}.")
        except (OSError, ServiceError) as error:
            problems.append(f"Could not change what starts at sign-in: {error}")
        if IS_WINDOWS:
            # Off with starting at sign-in: uninstall() removed the task.
            if prefs.at_login:
                problem = self.set_start_at_boot(prefs.at_boot)
                if problem:
                    problems.append(problem)
                # Only with recording from boot on (the prompt may be refused).
                problem = self.set_cloud_at_boot(prefs.cloud_at_boot and load_prefs().at_boot)
                if problem:
                    problems.append(problem)
            return problems
        if not self.uses_systemd():
            return problems
        user = getpass.getuser()
        if prefs.at_login and prefs.at_boot:
            if not self.systemd.enable_linger():
                problems.append(
                    "Recording from boot needs permission once: run "
                    f"sudo loginctl enable-linger {user}"
                )
        elif saved_mode() != HEADLESS and not self.systemd.disable_linger():
            # Headless mode starts at boot by design; leave it.
            problems.append(
                f"Could not stop starting at boot: run sudo loginctl disable-linger {user}"
            )
        return problems

    def uninstall(self) -> None:
        """Stop starting at login, and on Windows at boot (the running service
        keeps running)."""
        if self.uses_systemd():
            self.systemd.uninstall()
        self.login_items.uninstall()
        if IS_WINDOWS:
            problem = self.set_start_at_boot(False)
            if problem:
                raise ServiceError(problem)

    def set_start_at_boot(self, wanted: bool) -> str | None:
        """Windows: register (or remove) the task that starts the recorder
        when Windows starts, asking for an administrator's permission. The
        saved choice follows what is registered. Returns what went wrong, in
        plain words."""
        helper = python_command("neurowatch.service", windowless=True)
        try:
            if wanted:
                if not self.boot_task_applies():
                    raise BootTaskError(
                        "it needs an installed NeuroWatch (not a source checkout) on its"
                        f" default connection ({DEFAULT_WINDOWS_ENDPOINT})"
                    )
                self.boot_task.enable(boot_command(), helper)
            else:
                self.boot_task.disable(helper)
        except (OSError, BootTaskError) as error:
            save_prefs(replace(load_prefs(), at_boot=self.boot_task.installed()))
            return f"Could not turn {'on' if wanted else 'off'} recording from boot: {error}."
        save_prefs(replace(load_prefs(), at_boot=wanted))
        if not wanted:
            # Nothing runs before sign-in any more: the cloud key needs no
            # weaker lock (``apply_startup`` reports a failure).
            problem = self.set_cloud_at_boot(False)
            if problem:
                logger.warning("%s", problem)
        return None

    def set_cloud_at_boot(self, wanted: bool) -> str | None:
        """Windows: lock the cloud key to this computer, so NeuroWatch Cloud
        connects before its user signs in, or back to the user. The saved
        choice follows the key. Returns what went wrong, in plain words."""
        reason = self.key_lock.set(wanted)
        save_prefs(replace(load_prefs(), cloud_at_boot=wanted if reason is None else not wanted))
        if reason is None:
            return None
        return (
            f"Could not turn {'on' if wanted else 'off'} connecting to NeuroWatch Cloud"
            f" before sign-in: {reason}."
        )

    # -- lifecycle -----------------------------------------------------

    def ensure_running(
        self, *, autostart: bool = True, mode: str | None = None, timeout: float | None = None
    ) -> bool:
        """Start the service unless it is running; True once it answers.

        ``mode`` (desktop / headless) is the one asked for: a service running
        in the other mode is restarted in it. None accepts either and starts
        the last mode asked for (the tray at login).

        One process at a time starts it (a lock), so the UI and the tray
        opening together never start two backends.
        """
        lock = InstanceLock(lock_path("service-start"))
        self.startup_message = None
        deadline = time.monotonic() + (timeout if timeout is not None else self._start_timeout())
        while not lock.acquire():
            if self.startup_message is None:
                self.startup_message = (
                    "Waiting for another NeuroWatch launch to finish starting the recorder."
                )
                logger.info("%s", self.startup_message)
            status = self.status()
            if status is not None and mode in (None, running_mode(status)):
                self.startup_message = None
                return True
            if time.monotonic() > deadline:
                self.startup_message = None
                return False
            self._sleep(0.25)
        self.startup_message = None
        try:
            if mode is not None:
                save_mode(mode)
            wanted = mode or saved_mode()
            status = self.status()
            if status is not None:
                self._register(autostart, wanted)
                if mode is None or running_mode(status) == mode:
                    return True
                logger.info("Restarting the NeuroWatch service in %s mode", mode)
                if not self.stop():
                    raise ServiceError("The service did not stop to change its mode")
            else:
                self._register(autostart, wanted)
            self._start(wanted)
            return self._wait(lambda: self.running(), deadline, starting=True)
        finally:
            lock.release()

    def start(self, *, timeout: float | None = None, mode: str | None = None) -> bool:
        return self.ensure_running(autostart=False, mode=mode, timeout=timeout)

    def stop(self, *, timeout: float = STOP_TIMEOUT_S) -> bool:
        """Stop the service; True once it no longer answers and its processes
        have exited: the backend (which stops answering before it has
        finished its recordings) and its supervisor (``--supervise``), or in
        development the dev supervisor. So a start right after never finds
        the old one still finishing, and an update never finds its files in
        use (nor kills a backend its supervisor would start again)."""
        deadline = time.monotonic() + timeout
        pids: list[int] = []
        if self.uses_systemd() and self.systemd.installed() and self.systemd.active():
            self.systemd.stop()
        else:
            status = self.status()
            if status is not None:
                pids = service_pids(status)
                self._shutdown(self.endpoint)
        if not self._wait(lambda: not self.running(), deadline):
            return False
        if pids and not self._wait(lambda: not any(self._alive(p) for p in pids), deadline):
            logger.warning("The NeuroWatch service still runs (process %s)", pids)
            return False
        if source_root() is not None:
            return self._wait(_dev_supervisor_gone, deadline)
        if self.boot_task_applies() and not _boot_recorder_gone():
            # The startup task's `service boot` ends once its recorder has: an
            # update must not find it holding the program's files, and it must
            # not start the recorder again after a failure pause.
            try:
                _boot_stop_note().write_text("stop")
            except OSError:
                pass
            if not self._wait(_boot_recorder_gone, deadline):
                logger.warning("The Windows startup task still runs")
                return False
        return True

    def restart(self, *, mode: str | None = None) -> bool:
        if not self.stop():
            raise ServiceError("The service did not stop")
        return self.start(mode=mode)

    # -- internals -----------------------------------------------------

    def _register(self, autostart: bool, mode: str) -> None:
        if autostart and self.login_items.flatpak and not self.login_items.installed():
            # Under Flatpak the desktop may ask the user first: ask only when
            # they turn starting at sign-in on, not every time the app opens.
            return
        try:
            self.install(autostart=autostart, mode=mode)
        except (OSError, ServiceError) as error:
            # Starting at login is a convenience: the service still runs now.
            logger.warning("Could not register NeuroWatch to start at login: %s", error)

    def _start(self, mode: str) -> None:
        command = service_command(self.endpoint, mode)
        if self.uses_systemd() and self.systemd.installed():
            # The unit is rewritten if this checkout or bundle moved.
            self.systemd.install(command, enable=False)
            logger.info("Starting %s", self.systemd.unit_name)
            self._started_at = time.time()
            self.systemd.start()
            return
        if self.starts_before_sign_in() and self._start_through_boot_task():
            return
        command = supervised(command)
        log = log_path("service")
        logger.info("Starting NeuroWatch service: %s (log %s)", shlex.join(command.argv), log)
        self._started_at = time.time()
        if command.dev:
            # A checkout: the dev supervisor's build output is the log.
            self._process = self._spawn(command, log)
            return
        # The backend writes its log itself, within a size limit.
        command = replace(command, env={**command.env, "NW_SERVICE_LOG_FILE": str(log)})
        self._process = self._spawn(command, console_log())

    def _start_through_boot_task(self) -> bool:
        """Windows, "Record from boot": start the recorder by running the
        startup task, so it runs outside this sign-in session and keeps
        recording after a sign-out. False when the task did not begin
        running: the caller starts a recorder for this session instead."""
        logger.info("Starting NeuroWatch through the Windows startup task %s", TASK_NAME)
        self._started_at = time.time()
        self._process = None
        if self.boot_task.run():
            launched = time.monotonic() + BOOT_TASK_LAUNCH_S
            if self._wait(lambda: not _boot_recorder_gone() or self.running(), launched):
                return True
        # A task that begins late must not start a second recorder: without
        # the request it waits for this start's lock, then finds it running.
        self.boot_task.take_run_request()
        logger.warning(
            "The Windows startup task did not start the recorder; starting it for this"
            " sign-in session instead (it stops when you sign out)"
        )
        return False

    def run_at_boot(
        self,
        *,
        attempts: int = BOOT_START_ATTEMPTS,
        pause: float = BOOT_RETRY_PAUSE_S,
    ) -> int:
        """The Windows startup task's action (``service boot``): run the
        supervised recorder in the foreground until it stops, unless one
        already runs. A recorder failing at once (drivers or disks not ready
        yet) is started again ``attempts`` times, ``pause`` seconds apart;
        ``service stop`` ends the pauses."""
        held = InstanceLock(lock_path("boot-recorder"))
        # A start or stop checks this lock by taking it for a moment: only a
        # lock held for a while is another startup task's.
        for _ in range(20):
            if held.acquire():
                break
            self._sleep(0.1)
        else:
            logger.info("The startup task's recorder already runs")
            return 0
        try:
            _boot_stop_note().unlink(missing_ok=True)
            failures = 0
            while True:
                code, ran_for = self._run_boot_recorder()
                if code is None or code == 0:
                    return 0
                failures = 1 if ran_for >= BOOT_STABLE_AFTER_S else failures + 1
                if failures >= attempts:
                    logger.error("The recorder failed %d times; the startup task stops", failures)
                    return code
                logger.warning(
                    "The recorder stopped (status %s); starting it again in %.0f s", code, pause
                )
                waited = 0.0
                while waited < pause:
                    if _boot_stop_note().exists():
                        logger.info("Stopped on request")
                        return 0
                    self._sleep(1.0)
                    waited += 1.0
        finally:
            _boot_stop_note().unlink(missing_ok=True)
            held.release()

    def _run_boot_recorder(self) -> tuple[int | None, float]:
        """One run of the startup task's recorder: its exit status and how
        long it ran, or None when another recorder already answers."""
        asked = self.boot_task.take_run_request()
        lock = InstanceLock(lock_path("service-start"))
        if not asked:
            # Not asked by a start that holds the lock: wait for any start in
            # progress, which may be starting a recorder itself.
            deadline = time.monotonic() + self._start_timeout()
            while not lock.acquire():
                if self.status() is not None or time.monotonic() > deadline:
                    break
                self._sleep(0.25)
        try:
            if self.status() is not None:
                logger.info("A NeuroWatch recorder already runs; the startup task leaves it")
                return None, 0.0
            command = supervised(service_command(self.endpoint, saved_mode()))
            log = log_path("service")
            command = replace(command, env={**command.env, "NW_SERVICE_LOG_FILE": str(log)})
            logger.info("Starting the NeuroWatch recorder: %s", shlex.join(command.argv))
            started = time.monotonic()
            process = self._run_child(command, console_log())
            if lock.held:
                deadline = started + self._start_timeout()
                while process.poll() is None and not self.running():
                    if time.monotonic() > deadline:
                        break
                    self._sleep(0.25)
                lock.release()
            code = process.wait()
            logger.info("The recorder stopped (status %s)", code)
            return int(code), time.monotonic() - started
        finally:
            lock.release()

    def _start_timeout(self) -> float:
        return DEV_START_TIMEOUT_S if source_root() is not None else START_TIMEOUT_S

    def _wait(self, done: Callable[[], bool], deadline: float, *, starting: bool = False) -> bool:
        while True:
            if done():
                return True
            if self.uses_systemd() and self.systemd.installed() and self.systemd.failed():
                return done()
            if starting:
                failure = self._start_failure()
                if failure:
                    raise ServiceError(f"{failure} See the log: {log_path('service')}")
            if time.monotonic() > deadline:
                return False
            self._sleep(0.25)

    def _start_failure(self) -> str | None:
        """Why a start just made cannot succeed, if that is already known."""
        process = self._process
        poll = getattr(process, "poll", None)
        if callable(poll):
            code = poll()
            if code is not None:
                return f"The service exited (status {code})."
        if source_root() is None:
            return None
        from neurowatch.service.dev import FAILED_PHASES, read_state

        state = read_state()
        at = state.get("at")
        if (
            state.get("phase") in (*FAILED_PHASES, "stopped")
            and isinstance(at, float)
            and at >= self._started_at
        ):
            if state["phase"] == "stopped":
                return "The development service stopped before the backend became ready."
            if state["phase"] == "build-failed":
                return "The backend did not build."
            return f"The backend exited (status {state.get('code')})."
        return None


def _dev_supervisor_gone() -> bool:
    lock = InstanceLock(lock_path("dev-supervisor"))
    if not lock.acquire():
        return False
    lock.release()
    return True


def default_controller(sleep: Sleep = time.sleep) -> ServiceController:
    return ServiceController(sleep=sleep)
