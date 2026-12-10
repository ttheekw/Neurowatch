"""Windows: start the recorder when Windows starts, before anyone signs in.

On Windows the recorder normally starts when its user signs in (the tray's
``Run`` entry starts it), so after a restart nothing records until someone
signs in. "Record from boot" (Settings → Startup, ``neurowatch service
install --at-boot``, or the installer's option) registers a Task Scheduler
task instead:

* triggered when Windows starts (``BOOT_DELAY`` later, so drivers and the
  network have come up);
* run as the user who turned it on, without storing a password (S4U logon),
  with that user's limited rights (never elevated) and that user's profile,
  so the recorder uses the same configuration, database and recordings;
* never stopped by Task Scheduler: no time limit, not on battery, one
  instance at a time;
* its action is ``neurowatch-ui.exe service boot`` (``ServiceController.
  run_at_boot``), which runs the same supervised backend as any other start.

A task with a boot trigger can only be registered (and removed) by an
administrator, so the per-user app asks Windows for permission once (UAC)
and runs ``service register-boot-task`` / ``remove-boot-task`` elevated. The
task's security descriptor lets its user read and run it, so starting it
again (``schtasks /Run``) needs no permission.

While the task is registered for this user, every start of the recorder
runs the task (``ServiceController._start``), so the recorder always runs
outside any sign-in session and keeps recording when the user signs out.
The desktop app and the tray attach to it over IPC like to any other
recorder; its frame rings are in the global namespace, which
``ipc.frame_reader`` also looks in.

No Qt here: the elevated helper and the boot action run without a window.
"""

from __future__ import annotations

import csv
import io
import json
import logging
import os
import subprocess
import sys
import tempfile
import time
import xml.etree.ElementTree as ElementTree
from collections.abc import Callable, Sequence
from dataclasses import dataclass
from pathlib import Path
from typing import Any
from xml.sax.saxutils import escape

from neurowatch.service.paths import state_dir

logger = logging.getLogger(__name__)

#: The task's name in the Task Scheduler library (root folder).
TASK_NAME = "NeuroWatch Recorder"
#: How long after Windows starts the task runs the recorder.
BOOT_DELAY = "PT30S"
#: A start asked for through the task (``run``) is fresh for this long.
RUN_REQUEST_FRESH_S = 120.0
_RUN_REQUEST = "boot-task-run-request"
#: Which account this app registered the task for (``enable``): if Windows
#: will not let that account read the task, it can still be removed.
_RECORD = "boot-task.json"
_TASK_XMLNS = "http://schemas.microsoft.com/windows/2004/02/mit/task"
_DESCRIPTION = (
    "Starts the NeuroWatch recorder when Windows starts, before anyone signs in."
    " Turn it off in NeuroWatch: Settings, Startup, Record from boot."
)
#: Exit statuses of the elevated helpers.
EXIT_OK, EXIT_FAILED, EXIT_OTHER_USER = 0, 1, 4
#: ``ShellExecuteExW``: the user said no to the permission prompt.
_ERROR_CANCELLED = 1223

Runner = Callable[..., "subprocess.CompletedProcess[Any]"]
Elevate = Callable[[Sequence[str]], int]


class BootTaskError(RuntimeError):
    """The task could not be registered or removed."""


@dataclass(frozen=True)
class Identity:
    """A Windows account: its SID and ``COMPUTER\\name``."""

    sid: str
    name: str


@dataclass(frozen=True)
class Registered:
    """What the registered task runs, and as whom."""

    user: str
    command: str
    arguments: str


def _no_window() -> dict[str, Any]:
    if sys.platform == "win32":
        return {"creationflags": subprocess.CREATE_NO_WINDOW}  # type: ignore[attr-defined]
    return {}


def task_xml(argv: Sequence[str], sid: str, working_dir: str) -> str:
    """The task definition (Task Scheduler schema 1.2) that runs ``argv`` as
    the account ``sid`` when Windows starts."""
    if not argv:
        raise BootTaskError("nothing to run")
    for value in (*argv, sid, working_dir):
        if any(ch in str(value) for ch in "\r\n\x00"):
            raise BootTaskError("the command contains a line break")
    command = escape(str(argv[0]))
    arguments = escape(subprocess.list2cmdline([str(arg) for arg in argv[1:]]))
    user = escape(sid)
    # Administrators and SYSTEM manage it; its user may read and run it
    # (schtasks /Run, /Query) but not change it.
    security = escape(f"D:(A;;FA;;;BA)(A;;FA;;;SY)(A;;FRFX;;;{sid})")
    return f"""<?xml version="1.0" encoding="UTF-16"?>
<Task version="1.2" xmlns="{_TASK_XMLNS}">
  <RegistrationInfo>
    <Author>NeuroWatch</Author>
    <Description>{_DESCRIPTION}</Description>
    <SecurityDescriptor>{security}</SecurityDescriptor>
  </RegistrationInfo>
  <Triggers>
    <BootTrigger>
      <Enabled>true</Enabled>
      <Delay>{BOOT_DELAY}</Delay>
    </BootTrigger>
  </Triggers>
  <Principals>
    <Principal id="Author">
      <UserId>{user}</UserId>
      <LogonType>S4U</LogonType>
      <RunLevel>LeastPrivilege</RunLevel>
    </Principal>
  </Principals>
  <Settings>
    <MultipleInstancesPolicy>IgnoreNew</MultipleInstancesPolicy>
    <DisallowStartIfOnBatteries>false</DisallowStartIfOnBatteries>
    <StopIfGoingOnBatteries>false</StopIfGoingOnBatteries>
    <AllowHardTerminate>true</AllowHardTerminate>
    <StartWhenAvailable>false</StartWhenAvailable>
    <RunOnlyIfNetworkAvailable>false</RunOnlyIfNetworkAvailable>
    <IdleSettings>
      <StopOnIdleEnd>false</StopOnIdleEnd>
      <RestartOnIdle>false</RestartOnIdle>
    </IdleSettings>
    <AllowStartOnDemand>true</AllowStartOnDemand>
    <Enabled>true</Enabled>
    <Hidden>false</Hidden>
    <RunOnlyIfIdle>false</RunOnlyIfIdle>
    <WakeToRun>false</WakeToRun>
    <ExecutionTimeLimit>PT0S</ExecutionTimeLimit>
    <Priority>5</Priority>
    <RestartOnFailure>
      <Interval>PT1M</Interval>
      <Count>3</Count>
    </RestartOnFailure>
  </Settings>
  <Actions Context="Author">
    <Exec>
      <Command>{command}</Command>
      <Arguments>{arguments}</Arguments>
      <WorkingDirectory>{escape(working_dir)}</WorkingDirectory>
    </Exec>
  </Actions>
</Task>
"""


def parse_task_xml(text: str) -> Registered | None:
    """The user and command of a task definition; None when unreadable."""
    try:
        root = ElementTree.fromstring(text.lstrip("﻿").strip())
    except ElementTree.ParseError:
        return None
    ns = {"t": _TASK_XMLNS}
    user = root.findtext("t:Principals/t:Principal/t:UserId", default="", namespaces=ns)
    command = root.findtext("t:Actions/t:Exec/t:Command", default="", namespaces=ns)
    arguments = root.findtext("t:Actions/t:Exec/t:Arguments", default="", namespaces=ns)
    return Registered(user=user.strip(), command=command.strip(), arguments=arguments.strip())


def _decode(output: bytes | str | None) -> str:
    """Text from a Windows tool, whichever encoding it wrote."""
    if output is None:
        return ""
    if isinstance(output, str):
        return output
    if output.startswith((b"\xff\xfe", b"\xfe\xff")) or b"\x00" in output[:64]:
        try:
            return output.decode("utf-16")
        except UnicodeDecodeError:
            pass
    for encoding in ("utf-8", "mbcs", "latin-1"):
        try:
            return output.decode(encoding)
        except (UnicodeDecodeError, LookupError):
            continue
    return output.decode("latin-1", errors="replace")


def run_elevated(argv: Sequence[str], timeout_s: float = 600.0) -> int:
    """Run ``argv`` with an administrator's permission (the Windows prompt)
    and wait for it; returns its exit status. Raises ``BootTaskError`` when
    the permission is refused or the program cannot be started."""
    import ctypes
    from ctypes import wintypes

    class ShellExecuteInfo(ctypes.Structure):
        _fields_ = [
            ("cbSize", wintypes.DWORD),
            ("fMask", ctypes.c_ulong),
            ("hwnd", wintypes.HWND),
            ("lpVerb", wintypes.LPCWSTR),
            ("lpFile", wintypes.LPCWSTR),
            ("lpParameters", wintypes.LPCWSTR),
            ("lpDirectory", wintypes.LPCWSTR),
            ("nShow", ctypes.c_int),
            ("hInstApp", wintypes.HINSTANCE),
            ("lpIDList", ctypes.c_void_p),
            ("lpClass", wintypes.LPCWSTR),
            ("hkeyClass", wintypes.HKEY),
            ("dwHotKey", wintypes.DWORD),
            ("hIconOrMonitor", wintypes.HANDLE),
            ("hProcess", wintypes.HANDLE),
        ]

    shell32 = ctypes.WinDLL("shell32", use_last_error=True)  # type: ignore[attr-defined,unused-ignore]
    kernel32 = ctypes.WinDLL("kernel32", use_last_error=True)  # type: ignore[attr-defined,unused-ignore]
    info = ShellExecuteInfo()
    info.cbSize = ctypes.sizeof(ShellExecuteInfo)
    info.fMask = 0x00000040 | 0x00008000  # SEE_MASK_NOCLOSEPROCESS | SEE_MASK_NO_CONSOLE
    info.lpVerb = "runas"
    info.lpFile = str(argv[0])
    info.lpParameters = subprocess.list2cmdline([str(arg) for arg in argv[1:]])
    info.lpDirectory = str(Path(argv[0]).parent)
    info.nShow = 0  # SW_HIDE
    if not shell32.ShellExecuteExW(ctypes.byref(info)):
        error = ctypes.get_last_error()  # type: ignore[attr-defined,unused-ignore]
        if error == _ERROR_CANCELLED:
            raise BootTaskError("Windows did not get an administrator's permission")
        raise BootTaskError(f"could not ask for an administrator's permission (error {error})")
    if not info.hProcess:
        raise BootTaskError("the permission prompt did not start the helper")
    try:
        if kernel32.WaitForSingleObject(info.hProcess, int(timeout_s * 1000)) != 0:
            raise BootTaskError("the helper did not finish in time")
        code = wintypes.DWORD()
        if not kernel32.GetExitCodeProcess(info.hProcess, ctypes.byref(code)):
            raise BootTaskError("the helper's result could not be read")
        return int(code.value)
    finally:
        kernel32.CloseHandle(info.hProcess)


class BootTask:
    """The "NeuroWatch Recorder" task, through ``schtasks`` and ``whoami``."""

    def __init__(
        self,
        runner: Runner = subprocess.run,
        elevate: Elevate = run_elevated,
        *,
        identity: Identity | None = None,
        request_file: Path | None = None,
        record_file: Path | None = None,
        clock: Callable[[], float] = time.time,
    ) -> None:
        self._run = runner
        self._elevate = elevate
        self._identity = identity
        self._request_file = request_file
        self._record_file = record_file
        self._clock = clock

    # -- who and what -------------------------------------------------------

    def identity(self) -> Identity:
        """This process's account (``whoami /user``), cached."""
        if self._identity is None:
            result = self._tool(["whoami", "/user", "/fo", "csv", "/nh"])
            rows = list(csv.reader(io.StringIO(_decode(result.stdout))))
            row = next((r for r in rows if len(r) >= 2 and r[1].startswith("S-1-")), None)
            if result.returncode != 0 or row is None:
                raise BootTaskError("could not tell which Windows account this is")
            self._identity = Identity(sid=row[1].strip(), name=row[0].strip())
        return self._identity

    def registered(self) -> Registered | None:
        """The task as registered, when this account can read it."""
        result = self._tool(["schtasks", "/Query", "/TN", TASK_NAME, "/XML"])
        if result.returncode != 0:
            return None
        return parse_task_xml(_decode(result.stdout))

    def is_mine(self, task: Registered | None) -> bool:
        if task is None:
            return False
        return _belongs_to(task, self.identity())

    def installed(self) -> bool:
        """The task is registered and runs this account's recorder: as Windows
        shows it, or (when this account cannot read it) as this app
        registered it."""
        try:
            task = self.registered()
            if task is not None:
                return self.is_mine(task)
            return self.recorded()
        except BootTaskError:
            return False

    def _record_path(self) -> Path:
        return self._record_file or state_dir() / _RECORD

    def recorded(self) -> bool:
        """This app registered the task for this account (``_RECORD``)."""
        try:
            data = json.loads(self._record_path().read_text(encoding="utf-8"))
        except (OSError, ValueError):
            return False
        return isinstance(data, dict) and str(data.get("sid", "")).lower() == (
            self.identity().sid.lower()
        )

    def _write_record(self, sid: str | None) -> None:
        path = self._record_path()
        try:
            if sid is None:
                path.unlink(missing_ok=True)
            else:
                path.write_text(json.dumps({"sid": sid, "task": TASK_NAME}), encoding="utf-8")
        except OSError as error:
            logger.warning("Could not note the startup task: %s", error)

    # -- the user's side (no permission needed) -------------------------------

    def enable(self, argv: Sequence[str], helper: Sequence[str]) -> None:
        """Register the task to run ``argv`` (asking for permission), unless it
        already does for this account. ``helper`` is ``neurowatch service``,
        run elevated with ``register-boot-task``."""
        task = self.registered()
        if (
            self.is_mine(task)
            and task is not None
            and _same_path(task.command, str(argv[0]))
            and task.arguments == subprocess.list2cmdline([str(a) for a in argv[1:]])
        ):
            return
        me = self.identity()
        code = self._elevate([*helper, "register-boot-task", "--sid", me.sid, "--name", me.name])
        if code == EXIT_OTHER_USER:
            raise BootTaskError(
                "another Windows account already records from boot on this computer;"
                " turn it off there first"
            )
        if code != EXIT_OK:
            raise BootTaskError(f"Windows did not register the startup task (status {code})")
        self._write_record(me.sid)
        if self.registered() is None:
            logger.warning("The startup task was registered but this account cannot read it")

    def disable(self, helper: Sequence[str]) -> None:
        """Remove this account's task (asking for permission); another
        account's task is left alone."""
        if not self.installed():
            self._write_record(None)
            return
        me = self.identity()
        code = self._elevate([*helper, "remove-boot-task", "--sid", me.sid, "--name", me.name])
        if code != EXIT_OK or self.is_mine(self.registered()):
            raise BootTaskError(f"Windows did not remove the startup task (status {code})")
        self._write_record(None)

    def run(self) -> bool:
        """Start the task now (its recorder starts outside this session)."""
        self.request_run()
        result = self._tool(["schtasks", "/Run", "/TN", TASK_NAME])
        if result.returncode != 0:
            self.take_run_request()
            logger.warning("Could not start the task %s: %s", TASK_NAME, _decode(result.stderr))
            return False
        return True

    # -- the elevated side ----------------------------------------------------

    def register(self, argv: Sequence[str], sid: str, name: str = "") -> int:
        """Register the task for the account ``sid`` (``name``: its
        ``COMPUTER\\name``; needs an administrator, who may be another
        account). Never replaces another account's task."""
        task = self.registered()
        if task is not None and not _belongs_to(task, Identity(sid=sid, name=name)):
            logger.warning("The task %s belongs to %s", TASK_NAME, task.user)
            return EXIT_OTHER_USER
        text = task_xml(argv, sid, str(Path(argv[0]).parent))
        handle, name = tempfile.mkstemp(prefix="neurowatch-task-", suffix=".xml")
        try:
            with os.fdopen(handle, "w", encoding="utf-16") as file:
                file.write(text)
            result = self._tool(["schtasks", "/Create", "/TN", TASK_NAME, "/XML", name, "/F"])
        finally:
            Path(name).unlink(missing_ok=True)
        if result.returncode != 0:
            logger.error("schtasks /Create failed: %s", _decode(result.stderr or result.stdout))
            return EXIT_FAILED
        return EXIT_OK

    def remove(self, sid: str, name: str = "") -> int:
        """Remove the task when it is the account ``sid``'s (needs an
        administrator)."""
        task = self.registered()
        if task is None:
            return EXIT_OK
        if not _belongs_to(task, Identity(sid=sid, name=name)):
            return EXIT_OTHER_USER
        result = self._tool(["schtasks", "/Delete", "/TN", TASK_NAME, "/F"])
        if result.returncode != 0:
            logger.error("schtasks /Delete failed: %s", _decode(result.stderr or result.stdout))
            return EXIT_FAILED
        return EXIT_OK

    # -- a start asked for through the task ---------------------------------------

    def _request_path(self) -> Path:
        return self._request_file or state_dir() / _RUN_REQUEST

    def request_run(self) -> None:
        """Note that a start (holding the start lock) asked the task to run."""
        try:
            self._request_path().write_text(str(self._clock()))
        except OSError as error:
            logger.warning("Could not note the start request: %s", error)

    def take_run_request(self) -> bool:
        """Whether a start asked for this run recently; the note is used up."""
        path = self._request_path()
        try:
            at = float(path.read_text().strip())
        except (OSError, ValueError):
            return False
        finally:
            path.unlink(missing_ok=True)
        return 0.0 <= self._clock() - at <= RUN_REQUEST_FRESH_S

    def _tool(self, argv: list[str]) -> subprocess.CompletedProcess[Any]:
        try:
            return self._run(argv, capture_output=True, timeout=60, **_no_window())
        except (OSError, subprocess.TimeoutExpired) as error:
            return subprocess.CompletedProcess(argv, 1, b"", str(error).encode())


def _belongs_to(task: Registered, account: Identity) -> bool:
    """The task runs as ``account``: registered with its SID, though Windows
    may show it as ``COMPUTER\\name`` (or the bare name)."""
    names = {account.sid.lower()}
    if account.name:
        names |= {account.name.lower(), account.name.rsplit("\\", 1)[-1].lower()}
    return task.user.lower() in names


def _same_path(a: str, b: str) -> bool:
    return os.path.normcase(os.path.normpath(a)) == os.path.normcase(os.path.normpath(b))
