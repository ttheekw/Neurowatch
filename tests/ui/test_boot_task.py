"""Windows "Record from boot": the startup task, and how the service uses it.

Every Windows call (``whoami``, ``schtasks``, the administrator prompt) is
faked: these run on any platform.
"""

from __future__ import annotations

import subprocess
import threading
import time
import xml.etree.ElementTree as ElementTree
from pathlib import Path
from typing import Any

import pytest

from neurowatch.service import boot_task, cli, manager
from neurowatch.service.boot_task import (
    EXIT_OK,
    EXIT_OTHER_USER,
    TASK_NAME,
    BootTask,
    BootTaskError,
    Identity,
    parse_task_xml,
    task_xml,
)
from neurowatch.service.lock import InstanceLock
from neurowatch.service.manager import LoginItems, ServiceCommand, ServiceController, SystemdUser
from neurowatch.service.paths import DEFAULT_WINDOWS_ENDPOINT, lock_path, state_dir
from neurowatch.service.startup import StartupPrefs, load_prefs, save_prefs

ME = Identity(sid="S-1-5-21-1-2-3-1001", name="pc\\alex")
OTHER_SID = "S-1-5-21-1-2-3-1002"
NS = {"t": "http://schemas.microsoft.com/windows/2004/02/mit/task"}


@pytest.fixture(autouse=True)
def _state_dir(tmp_path, monkeypatch) -> None:
    monkeypatch.setenv("XDG_STATE_HOME", str(tmp_path / "state"))
    monkeypatch.setenv("NW_CONFIG", str(tmp_path / "config" / "config.json"))  # no cloud key
    monkeypatch.delenv("NW_IPC_ENDPOINT", raising=False)


@pytest.fixture
def packaged(tmp_path, monkeypatch) -> Path:
    backend = tmp_path / "bin" / "nw-backend"
    backend.parent.mkdir()
    backend.write_text("#!/bin/sh\n")
    monkeypatch.setenv("NW_SOURCE_ROOT", str(tmp_path / "not-a-checkout"))
    monkeypatch.setenv("NW_BACKEND_BIN", str(backend))
    return backend


@pytest.fixture
def windows(monkeypatch, packaged) -> None:
    """The service manager believes it runs on Windows (locks and paths stay
    this platform's)."""
    monkeypatch.setattr(manager, "IS_WINDOWS", True)
    monkeypatch.setattr(manager, "BOOT_TASK_LAUNCH_S", 0.05)


class FakeScheduler:
    """``whoami`` and ``schtasks`` as Windows answers them."""

    def __init__(self, task: str | None = None) -> None:
        self.task = task  # the registered XML
        self.calls: list[list[str]] = []
        self.created: list[str] = []
        self.run_ok = True
        #: The task's security descriptor does not let its user read it.
        self.hidden_from_user = False
        self.elevated = False

    def __call__(self, argv: list[str], **_kwargs: Any) -> subprocess.CompletedProcess[Any]:
        self.calls.append(list(argv))
        if argv[0] == "whoami":
            return subprocess.CompletedProcess(argv, 0, f'"{ME.name}","{ME.sid}"\r\n'.encode(), b"")
        verb = argv[1]
        if verb == "/Query":
            if self.task is None or (self.hidden_from_user and not self.elevated):
                return subprocess.CompletedProcess(argv, 1, b"", b"ERROR: not found")
            # schtasks writes the definition as UTF-16.
            return subprocess.CompletedProcess(argv, 0, self.task.encode("utf-16"), b"")
        if verb == "/Create":
            text = Path(argv[argv.index("/XML") + 1]).read_text(encoding="utf-16")
            self.created.append(text)
            self.task = text
            return subprocess.CompletedProcess(argv, 0, b"SUCCESS", b"")
        if verb == "/Delete":
            self.task = None
            return subprocess.CompletedProcess(argv, 0, b"SUCCESS", b"")
        if verb == "/Run":
            code = 0 if self.run_ok and self.task is not None else 1
            return subprocess.CompletedProcess(argv, code, b"", b"")
        raise AssertionError(argv)

    def verbs(self) -> list[str]:
        return [call[1] for call in self.calls if call[0] == "schtasks"]


class FakeElevation:
    """The administrator prompt: runs the helper in process (as cli does)."""

    def __init__(self, scheduler: FakeScheduler, *, refuse: bool = False) -> None:
        self.scheduler = scheduler
        self.refuse = refuse
        self.calls: list[list[str]] = []

    def __call__(self, argv: list[str]) -> int:
        self.calls.append(list(argv))
        if self.refuse:
            raise BootTaskError("Windows did not get an administrator's permission")
        # Over the shoulder: the administrator is another account.
        helper = BootTask(self.scheduler, identity=Identity("S-1-5-21-1-2-3-500", "pc\\admin"))
        command = argv[argv.index("--sid") - 1]
        sid, name = argv[argv.index("--sid") + 1], argv[argv.index("--name") + 1]
        self.scheduler.elevated = True
        try:
            if command == "register-boot-task":
                return helper.register(manager.boot_command(), sid, name)
            return helper.remove(sid, name)
        finally:
            self.scheduler.elevated = False


def _task(sid: str = ME.sid, argv: list[str] | None = None) -> str:
    return task_xml(argv or manager.boot_command(), sid, "C:\\NeuroWatch")


def _boot_task(scheduler: FakeScheduler, tmp_path: Path, **kwargs: Any) -> BootTask:
    elevate = kwargs.pop("elevate", None) or FakeElevation(scheduler)
    return BootTask(
        scheduler, elevate, identity=kwargs.pop("identity", None), request_file=tmp_path / "req"
    )


# ---------------------------------------------------------------------------
# The task definition
# ---------------------------------------------------------------------------


def test_the_task_starts_the_recorder_at_boot_as_the_user_without_a_password() -> None:
    root = ElementTree.fromstring(_task())
    principal = root.find("t:Principals/t:Principal", NS)
    assert principal is not None
    assert principal.findtext("t:UserId", namespaces=NS) == ME.sid
    # S4U: no password stored; least privilege: never elevated.
    assert principal.findtext("t:LogonType", namespaces=NS) == "S4U"
    assert principal.findtext("t:RunLevel", namespaces=NS) == "LeastPrivilege"
    trigger = root.find("t:Triggers/t:BootTrigger", NS)
    assert trigger is not None and trigger.findtext("t:Delay", namespaces=NS) == "PT30S"
    assert root.find("t:Triggers/t:LogonTrigger", NS) is None


def test_task_scheduler_never_stops_or_slows_the_recorder() -> None:
    settings = ElementTree.fromstring(_task()).find("t:Settings", NS)
    assert settings is not None
    values = {child.tag.split("}")[1]: (child.text or "").strip() for child in settings}
    # The default limit (72 hours) would end recording after three days.
    assert values["ExecutionTimeLimit"] == "PT0S"
    # A laptop on battery keeps recording.
    assert values["DisallowStartIfOnBatteries"] == "false"
    assert values["StopIfGoingOnBatteries"] == "false"
    # One recorder: a second start while it runs is ignored.
    assert values["MultipleInstancesPolicy"] == "IgnoreNew"
    # The default priority (7) runs below normal, with low disk priority.
    assert values["Priority"] == "5"
    assert values["AllowStartOnDemand"] == "true"


def test_only_administrators_change_the_task_and_its_user_may_run_it() -> None:
    root = ElementTree.fromstring(_task())
    sddl = root.findtext("t:RegistrationInfo/t:SecurityDescriptor", namespaces=NS)
    assert sddl == f"D:(A;;FA;;;BA)(A;;FA;;;SY)(A;;FRFX;;;{ME.sid})"


def test_the_action_survives_spaces_and_xml_characters_in_the_path() -> None:
    exe = "C:\\Users\\A & B\\AppData\\Local\\Programs\\NeuroWatch\\neurowatch-ui.exe"
    text = task_xml([exe, "service", "boot"], ME.sid, "C:\\Users\\A & B")
    task = parse_task_xml(text)
    assert task is not None
    assert (task.user, task.command, task.arguments) == (ME.sid, exe, "service boot")
    with pytest.raises(BootTaskError):
        task_xml([exe + "\n", "service", "boot"], ME.sid, "C:\\")


# ---------------------------------------------------------------------------
# Registering, removing, running
# ---------------------------------------------------------------------------


def test_who_this_is_comes_from_whoami(tmp_path) -> None:
    scheduler = FakeScheduler()
    assert _boot_task(scheduler, tmp_path).identity() == ME


def test_turning_it_on_asks_for_permission_once_and_registers_this_user(tmp_path) -> None:
    scheduler = FakeScheduler()
    elevation = FakeElevation(scheduler)
    task = _boot_task(scheduler, tmp_path, elevate=elevation)
    helper = ["neurowatch-ui.exe", "service"]

    task.enable(manager.boot_command(), helper)

    assert elevation.calls == [[*helper, "register-boot-task", "--sid", ME.sid, "--name", ME.name]]
    assert task.installed()
    assert scheduler.created and "<LogonType>S4U</LogonType>" in scheduler.created[0]
    # Already registered with the same command: no second prompt (an update).
    task.enable(manager.boot_command(), helper)
    assert len(elevation.calls) == 1


def test_a_moved_install_registers_its_new_path(tmp_path) -> None:
    scheduler = FakeScheduler(_task(argv=["C:\\old\\neurowatch-ui.exe", "service", "boot"]))
    elevation = FakeElevation(scheduler)
    _boot_task(scheduler, tmp_path, elevate=elevation).enable(manager.boot_command(), ["x"])
    assert len(elevation.calls) == 1
    registered = parse_task_xml(scheduler.task or "")
    assert registered is not None and registered.command == manager.boot_command()[0]


def test_a_refused_permission_prompt_is_an_error_and_registers_nothing(tmp_path) -> None:
    scheduler = FakeScheduler()
    task = _boot_task(scheduler, tmp_path, elevate=FakeElevation(scheduler, refuse=True))
    with pytest.raises(BootTaskError, match="administrator"):
        task.enable(manager.boot_command(), ["x"])
    assert scheduler.task is None


def test_another_accounts_task_is_never_replaced_or_removed(tmp_path) -> None:
    theirs = _task(OTHER_SID)
    scheduler = FakeScheduler(theirs)
    task = _boot_task(scheduler, tmp_path)
    assert not task.installed()
    with pytest.raises(BootTaskError, match="another Windows account"):
        task.enable(manager.boot_command(), ["x"])
    assert scheduler.task == theirs
    # Elevated helpers refuse it too.
    helper = BootTask(scheduler, identity=ME)
    assert helper.register(manager.boot_command(), ME.sid) == EXIT_OTHER_USER
    assert helper.remove(ME.sid) == EXIT_OTHER_USER
    assert scheduler.task == theirs
    # Turning it off here leaves theirs alone, without a prompt.
    elevation = FakeElevation(scheduler)
    _boot_task(scheduler, tmp_path, elevate=elevation).disable(["x"])
    assert elevation.calls == [] and scheduler.task == theirs


def test_turning_it_off_removes_the_task_with_permission(tmp_path) -> None:
    scheduler = FakeScheduler(_task())
    elevation = FakeElevation(scheduler)
    _boot_task(scheduler, tmp_path, elevate=elevation).disable(["neurowatch-ui.exe", "service"])
    assert elevation.calls == [
        ["neurowatch-ui.exe", "service", "remove-boot-task", "--sid", ME.sid, "--name", ME.name]
    ]
    assert scheduler.task is None
    # Nothing registered: nothing asked.
    _boot_task(scheduler, tmp_path, elevate=elevation).disable(["x"])
    assert len(elevation.calls) == 1


def test_a_task_its_user_cannot_read_is_still_known_and_removed(tmp_path) -> None:
    # If Windows does not let the account read its task, NeuroWatch still
    # knows it registered it: uninstall must not leave it behind.
    scheduler = FakeScheduler()
    scheduler.hidden_from_user = True
    elevation = FakeElevation(scheduler)
    task = _boot_task(scheduler, tmp_path, elevate=elevation)

    task.enable(manager.boot_command(), ["x"])
    assert scheduler.task is not None and task.installed()

    task.disable(["x"])
    assert scheduler.task is None and not task.installed()
    assert [call[-5] for call in elevation.calls] == ["register-boot-task", "remove-boot-task"]


def test_the_administrator_recognises_the_users_task_shown_by_name(tmp_path) -> None:
    # Windows may show the principal as COMPUTER\\name; the administrator who
    # approves the prompt may be another account: the name comes along.
    scheduler = FakeScheduler(_task(ME.name))
    elevation = FakeElevation(scheduler)
    task = _boot_task(scheduler, tmp_path, elevate=elevation, identity=ME)
    task.enable(["C:\\new\\neurowatch-ui.exe", "service", "boot"], ["x"])
    assert elevation.calls and scheduler.created, "re-registered, not refused as another's"
    scheduler.task = _task(ME.name)
    task.disable(["x"])
    assert scheduler.task is None


def test_a_task_registered_under_the_accounts_name_is_recognised(tmp_path) -> None:
    for shown in (ME.name.upper(), "alex"):
        scheduler = FakeScheduler(_task(shown))
        assert _boot_task(scheduler, tmp_path, identity=ME).installed(), shown
    assert not _boot_task(FakeScheduler(_task("pc\\sam")), tmp_path, identity=ME).installed()


def test_running_the_task_leaves_a_fresh_request_for_its_recorder(tmp_path) -> None:
    now = [1000.0]
    scheduler = FakeScheduler(_task())
    task = BootTask(scheduler, request_file=tmp_path / "req", clock=lambda: now[0])
    assert task.run()
    assert scheduler.calls[-1] == ["schtasks", "/Run", "/TN", TASK_NAME]
    assert task.take_run_request()
    assert not task.take_run_request(), "used up"
    task.request_run()
    now[0] += boot_task.RUN_REQUEST_FRESH_S + 1
    assert not task.take_run_request(), "stale: a start that gave up long ago"
    scheduler.run_ok = False
    assert not task.run()
    assert not (tmp_path / "req").exists(), "a failed run takes its request back"


def test_a_missing_or_hung_tool_is_not_a_registered_task(tmp_path) -> None:
    def broken(argv, **_kwargs):
        raise subprocess.TimeoutExpired(argv, 60)

    task = BootTask(broken, request_file=tmp_path / "req")
    assert not task.installed()
    assert not task.run()


# ---------------------------------------------------------------------------
# The service manager on Windows
# ---------------------------------------------------------------------------


class Backend:
    def __init__(self, running: bool = False) -> None:
        self.running = running
        self.shutdowns = 0

    def status(self, _endpoint: str) -> dict[str, Any] | None:
        return {"status": "running", "headless": False} if self.running else None

    def shutdown(self, _endpoint: str) -> None:
        self.shutdowns += 1
        self.running = False


class TaskThatStarts(BootTask):
    """Running the task starts the recorder (its ``service boot``)."""

    def __init__(self, scheduler: FakeScheduler, backend: Backend, tmp_path: Path) -> None:
        super().__init__(scheduler, FakeElevation(scheduler), request_file=tmp_path / "req")
        self.backend = backend
        self.starts = 0
        self.launches = True

    def run(self) -> bool:
        if not super().run():
            return False
        if self.launches:
            self.starts += 1
            self.backend.running = True
        return True


def _controller(tmp_path, backend: Backend, task: BootTask, **kwargs: Any):
    spawned: list[ServiceCommand] = []

    def spawn(command: ServiceCommand, _log: Path) -> None:
        spawned.append(command)
        backend.running = True

    def no_systemd(argv, **_kw):
        return subprocess.CompletedProcess(argv, 1, "", "")

    controller = ServiceController(
        endpoint=kwargs.pop("endpoint", DEFAULT_WINDOWS_ENDPOINT),
        systemd=SystemdUser(runner=no_systemd, unit_dir=tmp_path / "units"),
        login_items=LoginItems(autostart_dir=tmp_path / "autostart", registry=FakeRegistry()),
        spawn=spawn,
        status=backend.status,
        shutdown=backend.shutdown,
        sleep=lambda _s: None,
        boot_task=task,
        **kwargs,
    )
    return controller, spawned


class FakeRegistry:
    """``winreg`` for the tray's ``Run`` value."""

    HKEY_CURRENT_USER = object()
    KEY_SET_VALUE = 2
    REG_SZ = 1

    def __init__(self) -> None:
        self.values: dict[str, str] = {}

    class _Key:
        def __enter__(self):
            return self

        def __exit__(self, *_exc):
            return False

    def OpenKey(self, *_args):  # noqa: N802 - winreg's name
        return self._Key()

    def SetValueEx(self, _key, name, _reserved, _kind, value):  # noqa: N802
        self.values[name] = value

    def DeleteValue(self, _key, name):  # noqa: N802
        if name not in self.values:
            raise FileNotFoundError(name)
        del self.values[name]

    def QueryValueEx(self, _key, name):  # noqa: N802
        if name not in self.values:
            raise FileNotFoundError(name)
        return self.values[name], 1


def test_with_the_task_every_start_runs_the_task_not_a_session_process(tmp_path, windows) -> None:
    backend = Backend()
    task = TaskThatStarts(FakeScheduler(_task()), backend, tmp_path)
    controller, spawned = _controller(tmp_path, backend, task)

    assert controller.ensure_running(autostart=False, mode=None)

    assert task.starts == 1 and spawned == []


def test_without_the_task_windows_starts_a_session_process_as_before(tmp_path, windows) -> None:
    backend = Backend()
    scheduler = FakeScheduler()
    task = TaskThatStarts(scheduler, backend, tmp_path)
    controller, spawned = _controller(tmp_path, backend, task)

    assert controller.ensure_running(autostart=False, mode=None)

    assert task.starts == 0 and len(spawned) == 1
    assert manager.SUPERVISE_FLAG in spawned[0].argv
    assert "/Run" not in scheduler.verbs()


def test_the_tray_at_sign_in_attaches_to_the_recorder_the_task_started(tmp_path, windows) -> None:
    backend = Backend(running=True)
    scheduler = FakeScheduler(_task())
    task = TaskThatStarts(scheduler, backend, tmp_path)
    controller, spawned = _controller(tmp_path, backend, task)

    assert controller.ensure_running(autostart=False, mode=None)  # the tray
    assert controller.ensure_running(autostart=True, mode="desktop")  # the window

    assert task.starts == 0 and spawned == [] and backend.shutdowns == 0
    assert "/Run" not in scheduler.verbs()


def test_a_task_that_does_not_start_falls_back_to_a_session_recorder(tmp_path, windows) -> None:
    backend = Backend()
    task = TaskThatStarts(FakeScheduler(_task()), backend, tmp_path)
    task.launches = False  # Windows refused to run it
    controller, spawned = _controller(tmp_path, backend, task)

    assert controller.ensure_running(autostart=False, mode=None)

    assert len(spawned) == 1
    # A task beginning late must not take this start for its own request.
    assert not task.take_run_request()


def test_a_service_on_another_endpoint_never_uses_the_task(tmp_path, windows) -> None:
    # The release check runs an isolated recorder on its own port: the task
    # (which serves the default endpoint) must not start the user's recorder.
    backend = Backend()
    scheduler = FakeScheduler(_task())
    task = TaskThatStarts(scheduler, backend, tmp_path)
    controller, spawned = _controller(tmp_path, backend, task, endpoint="tcp:127.0.0.1:47123")

    assert controller.ensure_running(autostart=False, mode=None)
    assert controller.stop()

    assert task.starts == 0 and len(spawned) == 1
    assert scheduler.verbs() == []
    assert not controller.describe()["starts_at_boot"]


def test_stop_waits_for_the_tasks_wrapper_to_end(tmp_path, windows) -> None:
    backend = Backend(running=True)
    controller, _ = _controller(tmp_path, backend, BootTask(FakeScheduler(_task())))
    wrapper = InstanceLock(lock_path("boot-recorder"))
    assert wrapper.acquire()
    released: list[bool] = []

    def end_wrapper() -> None:
        # The wrapper ends once its recorder has, and was told not to retry.
        deadline = time.monotonic() + 5
        while not (state_dir() / "boot-task-stop-request").exists():
            if time.monotonic() > deadline:
                return
            time.sleep(0.01)
        wrapper.release()
        released.append(True)

    ender = threading.Thread(target=end_wrapper)
    ender.start()
    try:
        assert controller.stop(timeout=5)
    finally:
        ender.join()
        wrapper.release()
    assert released == [True] and backend.shutdowns == 1


def test_status_says_it_records_from_boot(tmp_path, windows) -> None:
    backend = Backend(running=True)
    controller, _ = _controller(tmp_path, backend, BootTask(FakeScheduler(_task())))
    info = controller.describe()
    assert info["starts_at_boot"] is True
    assert TASK_NAME in info["manager"]
    controller, _ = _controller(tmp_path, backend, BootTask(FakeScheduler()))
    assert controller.describe()["starts_at_boot"] is False


def test_settings_turn_it_on_and_off_and_follow_what_is_registered(tmp_path, windows) -> None:
    backend = Backend(running=True)
    scheduler = FakeScheduler()
    elevation = FakeElevation(scheduler)
    task = BootTask(scheduler, elevation, request_file=tmp_path / "req")
    controller, _ = _controller(tmp_path, backend, task)

    assert controller.apply_startup(StartupPrefs(at_login=True, at_boot=True)) == []
    assert task.installed() and load_prefs().at_boot
    assert controller.apply_startup(StartupPrefs(at_login=True, at_boot=False)) == []
    assert scheduler.task is None and not load_prefs().at_boot
    # Turning starting at sign-in off removes recording from boot too.
    controller.apply_startup(StartupPrefs(at_login=True, at_boot=True))
    assert controller.apply_startup(StartupPrefs(at_login=False, at_boot=False)) == []
    assert scheduler.task is None


def test_a_refused_prompt_keeps_settings_showing_what_is_registered(tmp_path, windows) -> None:
    backend = Backend(running=True)
    scheduler = FakeScheduler()
    task = BootTask(scheduler, FakeElevation(scheduler, refuse=True), request_file=tmp_path / "r")
    controller, _ = _controller(tmp_path, backend, task)

    [problem] = controller.apply_startup(StartupPrefs(at_login=True, at_boot=True))

    assert "Could not turn on recording from boot" in problem and "administrator" in problem
    assert load_prefs() == StartupPrefs(at_login=True, at_boot=False)


class FakeKeyLock:
    """The cloud key file's lock (``cloud.key_lock``)."""

    def __init__(self, computer: bool = False, problem: str | None = None) -> None:
        self.computer = computer
        self.problem = problem

    def on_computer(self) -> bool:
        return self.computer

    def set(self, computer: bool) -> str | None:
        if self.problem is not None and computer != self.computer:
            return self.problem
        self.computer = computer
        return None


def test_cloud_before_sign_in_follows_recording_from_boot(tmp_path, windows) -> None:
    scheduler, key_lock = FakeScheduler(), FakeKeyLock()
    task = BootTask(scheduler, FakeElevation(scheduler), request_file=tmp_path / "req")
    controller, _ = _controller(tmp_path, Backend(running=True), task, key_lock=key_lock)
    both = StartupPrefs(at_login=True, at_boot=True, cloud_at_boot=True)

    assert controller.apply_startup(StartupPrefs(at_login=True, at_boot=True)) == []
    assert not key_lock.computer, "off unless asked for"
    assert controller.apply_startup(both) == []
    assert key_lock.computer and load_prefs() == both
    assert manager.shown_startup_prefs(load_prefs(), key_lock=key_lock) == both
    # Each way of turning recording from boot off locks the key to the user again.
    assert controller.apply_startup(StartupPrefs(at_login=True)) == []
    assert not key_lock.computer and not load_prefs().cloud_at_boot
    controller.apply_startup(both)
    assert controller.apply_startup(StartupPrefs(at_login=False)) == []
    assert not key_lock.computer
    controller.apply_startup(both)
    controller.uninstall()
    assert not key_lock.computer and scheduler.task is None


def test_a_refused_prompt_leaves_the_cloud_key_locked_to_the_user(tmp_path, windows) -> None:
    scheduler, key_lock = FakeScheduler(), FakeKeyLock()
    task = BootTask(scheduler, FakeElevation(scheduler, refuse=True), request_file=tmp_path / "r")
    controller, _ = _controller(tmp_path, Backend(running=True), task, key_lock=key_lock)
    problems = controller.apply_startup(
        StartupPrefs(at_login=True, at_boot=True, cloud_at_boot=True)
    )
    assert len(problems) == 1 and "recording from boot" in problems[0]
    assert not key_lock.computer and load_prefs() == StartupPrefs(at_login=True)


def test_a_cloud_key_that_cannot_be_locked_says_so_and_recording_stays_on(
    tmp_path, windows
) -> None:
    scheduler, key_lock = FakeScheduler(), FakeKeyLock(problem="it is in use")
    task = BootTask(scheduler, FakeElevation(scheduler), request_file=tmp_path / "req")
    controller, _ = _controller(tmp_path, Backend(running=True), task, key_lock=key_lock)
    [problem] = controller.apply_startup(
        StartupPrefs(at_login=True, at_boot=True, cloud_at_boot=True)
    )
    assert problem == (
        "Could not turn on connecting to NeuroWatch Cloud before sign-in: it is in use."
    )
    assert load_prefs() == StartupPrefs(at_login=True, at_boot=True)


def test_settings_show_how_the_cloud_key_is_locked(windows) -> None:
    saved = StartupPrefs(at_login=True, at_boot=True, cloud_at_boot=True)
    shown = manager.shown_startup_prefs(saved, key_lock=FakeKeyLock(computer=False))
    assert not shown.cloud_at_boot, "a new key, locked to the user again"


def test_opening_the_app_never_asks_for_permission(tmp_path, windows) -> None:
    # The window registers the sign-in start on every open; recording from
    # boot changes only when the user changes it (no prompt on every open).
    save_prefs(StartupPrefs(at_login=True, at_boot=True))
    backend = Backend()
    scheduler = FakeScheduler()
    elevation = FakeElevation(scheduler)
    task = TaskThatStarts(scheduler, backend, tmp_path)
    task._elevate = elevation
    controller, _ = _controller(tmp_path, backend, task)

    assert controller.ensure_running(autostart=True, mode="desktop")

    assert elevation.calls == []
    assert controller.login_items.installed()


def test_uninstall_removes_the_task_and_fails_when_it_cannot(tmp_path, windows) -> None:
    backend = Backend()
    scheduler = FakeScheduler(_task())
    controller, _ = _controller(
        tmp_path, backend, BootTask(scheduler, FakeElevation(scheduler, refuse=True))
    )
    with pytest.raises(manager.ServiceError, match="recording from boot"):
        controller.uninstall()
    assert scheduler.task is not None
    controller, _ = _controller(tmp_path, backend, BootTask(scheduler, FakeElevation(scheduler)))
    controller.uninstall()
    assert scheduler.task is None


def test_a_source_checkout_cannot_turn_it_on(tmp_path, monkeypatch) -> None:
    monkeypatch.setattr(manager, "IS_WINDOWS", True)
    monkeypatch.delenv("NW_SOURCE_ROOT", raising=False)
    scheduler = FakeScheduler()
    elevation = FakeElevation(scheduler)
    controller, _ = _controller(tmp_path, Backend(), BootTask(scheduler, elevation))
    problem = controller.set_start_at_boot(True)
    assert problem is not None and "installed NeuroWatch" in problem
    assert elevation.calls == []


def test_linux_never_touches_the_task(tmp_path, packaged, monkeypatch) -> None:
    monkeypatch.setattr(manager, "IS_WINDOWS", False)
    scheduler = FakeScheduler(_task())
    controller, spawned = _controller(
        tmp_path, Backend(), BootTask(scheduler, FakeElevation(scheduler))
    )
    controller.ensure_running(autostart=False, mode=None)
    controller.stop()
    controller.uninstall()
    controller.describe()
    assert scheduler.calls == [] and len(spawned) == 1


# ---------------------------------------------------------------------------
# The task's action: `service boot`
# ---------------------------------------------------------------------------


class Child:
    """The supervised recorder the startup task runs."""

    def __init__(self, backend: Backend, code: int, *, answers: bool = True) -> None:
        self.backend, self.code, self.answers = backend, code, answers

    def poll(self) -> int | None:
        if self.answers:
            self.backend.running = True
        return None

    def wait(self) -> int:
        self.backend.running = False
        return self.code


def _boot_controller(tmp_path, backend: Backend, codes: list[int], **kwargs: Any):
    children: list[ServiceCommand] = []

    def run_child(command: ServiceCommand, _log: Path) -> Child:
        children.append(command)
        return Child(backend, codes.pop(0))

    task = BootTask(FakeScheduler(_task()), request_file=tmp_path / "req")
    controller, _ = _controller(tmp_path, backend, task, run_child=run_child, **kwargs)
    return controller, children


def test_boot_runs_the_supervised_recorder_until_it_stops(tmp_path, windows) -> None:
    backend = Backend()
    controller, children = _boot_controller(tmp_path, backend, [0])

    assert controller.run_at_boot() == 0

    [command] = children
    assert command.argv[-1] == manager.SUPERVISE_FLAG
    assert command.env["NW_IPC_ENDPOINT"] == DEFAULT_WINDOWS_ENDPOINT
    assert command.env["NW_HEADLESS"] == "0", "the window attaches to it at sign-in"
    assert command.env["NW_SERVICE_LOG_FILE"].endswith("service.log")
    assert _free(lock_path("boot-recorder")) and _free(lock_path("service-start"))


def test_boot_leaves_a_recorder_that_already_runs(tmp_path, windows) -> None:
    controller, children = _boot_controller(tmp_path, Backend(running=True), [0])
    assert controller.run_at_boot() == 0
    assert children == []


def test_boot_starts_a_failing_recorder_again_a_few_times_then_stops(tmp_path, windows) -> None:
    backend = Backend()
    controller, children = _boot_controller(tmp_path, backend, [1, 1, 1, 0])
    assert controller.run_at_boot(attempts=5, pause=2) == 0
    assert len(children) == 4
    controller, children = _boot_controller(tmp_path, backend, [3, 3, 3, 3, 3])
    assert controller.run_at_boot(attempts=3, pause=2) == 3
    assert len(children) == 3, "bounded: no restart loop"


def test_service_stop_ends_the_pause_before_a_new_attempt(tmp_path, windows) -> None:
    backend = Backend()
    controller, children = _boot_controller(tmp_path, backend, [1, 0])
    controller._sleep = lambda _s: (state_dir() / "boot-task-stop-request").write_text("stop")
    assert controller.run_at_boot(attempts=5, pause=30) == 0
    assert len(children) == 1


def test_only_one_boot_wrapper_runs(tmp_path, windows) -> None:
    controller, children = _boot_controller(tmp_path, Backend(), [0])
    other = InstanceLock(lock_path("boot-recorder"))
    assert other.acquire()
    try:
        assert controller.run_at_boot() == 0
    finally:
        other.release()
    assert children == []


def test_boot_asked_for_by_a_start_does_not_wait_for_that_starts_lock(tmp_path, windows) -> None:
    # The tray holds the start lock while it runs the task and waits: the
    # task's recorder must start, not wait for the tray's lock (a deadlock).
    backend = Backend()
    controller, children = _boot_controller(tmp_path, backend, [0])
    starter = InstanceLock(lock_path("service-start"))
    assert starter.acquire()
    waits: list[float] = []
    controller._sleep = waits.append
    try:
        controller.boot_task.request_run()
        assert controller.run_at_boot() == 0
    finally:
        starter.release()
    assert len(children) == 1
    assert waits == [], "started at once, not after the tray's start timed out"


def test_boot_not_asked_for_waits_for_a_start_in_progress(tmp_path, windows) -> None:
    # Windows starting the task while someone else is starting a recorder:
    # the task's recorder waits, then finds that one running.
    backend = Backend()
    controller, children = _boot_controller(tmp_path, backend, [0])
    starter = InstanceLock(lock_path("service-start"))
    assert starter.acquire()
    calls = [0]

    def sleep(_seconds: float) -> None:
        calls[0] += 1
        if calls[0] == 3:
            backend.running = True  # the other start's recorder answers
            starter.release()

    controller._sleep = sleep
    try:
        assert controller.run_at_boot() == 0
    finally:
        starter.release()
    assert children == []


def _free(path: Path) -> bool:
    lock = InstanceLock(path)
    if not lock.acquire():
        return False
    lock.release()
    return True


# ---------------------------------------------------------------------------
# The command line
# ---------------------------------------------------------------------------


def test_install_at_boot_registers_the_task(tmp_path, windows, monkeypatch, capsys) -> None:
    monkeypatch.setattr(cli, "IS_WINDOWS", True)
    scheduler = FakeScheduler()
    controller, _ = _controller(tmp_path, Backend(), BootTask(scheduler, FakeElevation(scheduler)))
    assert cli.main(["install", "--at-boot"], controller=controller) == 0
    assert "records from boot" in capsys.readouterr().out
    assert scheduler.task is not None and load_prefs().at_boot and load_prefs().at_login


def test_install_at_boot_fails_visibly_when_refused(tmp_path, windows, monkeypatch, capsys) -> None:
    monkeypatch.setattr(cli, "IS_WINDOWS", True)
    scheduler = FakeScheduler()
    controller, _ = _controller(
        tmp_path, Backend(), BootTask(scheduler, FakeElevation(scheduler, refuse=True))
    )
    assert cli.main(["install", "--at-boot"], controller=controller) == 1
    assert "recording from boot" in capsys.readouterr().err


def test_uninstall_command_fails_when_the_task_stays(tmp_path, windows, capsys) -> None:
    scheduler = FakeScheduler(_task())
    controller, _ = _controller(
        tmp_path, Backend(), BootTask(scheduler, FakeElevation(scheduler, refuse=True))
    )
    assert cli.main(["uninstall"], controller=controller) == 1
    assert "recording from boot" in capsys.readouterr().err


def test_uninstall_command_fails_when_the_elevated_helper_fails(tmp_path, windows, capsys) -> None:
    # The prompt was accepted but the helper could not remove the task: the
    # uninstaller (InitializeUninstall) must stop, as for a refused prompt.
    scheduler = FakeScheduler(_task())
    calls: list[list[str]] = []

    def failing_helper(argv: list[str]) -> int:
        calls.append(list(argv))
        return boot_task.EXIT_FAILED

    controller, _ = _controller(tmp_path, Backend(), BootTask(scheduler, failing_helper))
    assert cli.main(["uninstall"], controller=controller) == 1
    assert "recording from boot" in capsys.readouterr().err
    assert len(calls) == 1 and "remove-boot-task" in calls[0]
    assert scheduler.task is not None


def test_uninstall_command_succeeds_without_a_prompt_when_no_task_is_registered(
    tmp_path, windows, capsys
) -> None:
    # A normal uninstall (record from boot never turned on) is never blocked
    # and never asks for an administrator's permission.
    scheduler = FakeScheduler()
    elevation = FakeElevation(scheduler, refuse=True)
    controller, _ = _controller(tmp_path, Backend(), BootTask(scheduler, elevation))
    assert cli.main(["uninstall"], controller=controller) == 0
    assert elevation.calls == []
    assert capsys.readouterr().err == ""


def test_uninstall_command_leaves_another_accounts_task_alone(tmp_path, windows) -> None:
    scheduler = FakeScheduler(_task(OTHER_SID))
    elevation = FakeElevation(scheduler, refuse=True)
    controller, _ = _controller(tmp_path, Backend(), BootTask(scheduler, elevation))
    assert cli.main(["uninstall"], controller=controller) == 0
    assert elevation.calls == [] and scheduler.task is not None


def test_uninstall_command_removes_the_task_when_the_prompt_is_accepted(tmp_path, windows) -> None:
    scheduler = FakeScheduler(_task())
    elevation = FakeElevation(scheduler)
    controller, _ = _controller(tmp_path, Backend(), BootTask(scheduler, elevation))
    assert cli.main(["uninstall"], controller=controller) == 0
    assert scheduler.task is None and len(elevation.calls) == 1
    assert not load_prefs().at_boot


def test_the_task_commands_dispatch_and_check_their_input(tmp_path, windows, monkeypatch) -> None:
    monkeypatch.setattr(cli, "IS_WINDOWS", True)
    backend = Backend()
    controller, children = _boot_controller(tmp_path, backend, [0])
    assert cli.main(["boot"], controller=controller) == 0
    assert len(children) == 1
    assert cli.main(["register-boot-task"], controller=controller) == 2
    assert cli.main(["register-boot-task", "--sid", "nobody"], controller=controller) == 2
    scheduler = FakeScheduler()
    controller.boot_task = BootTask(scheduler, identity=ME)
    assert cli.main(["register-boot-task", "--sid", ME.sid], controller=controller) == EXIT_OK
    assert scheduler.task is not None
    assert cli.main(["remove-boot-task", "--sid", ME.sid], controller=controller) == EXIT_OK
    assert scheduler.task is None
    assert "boot-task:" in (state_dir() / "logs" / "boot-task.log").read_text()


def test_the_task_commands_are_windows_only(monkeypatch) -> None:
    monkeypatch.setattr(cli, "IS_WINDOWS", False)
    assert cli.main(["boot"]) == 2


def test_the_help_lists_only_the_users_commands(capsys) -> None:
    with pytest.raises(SystemExit):
        cli.main(["--help"])
    out = capsys.readouterr().out
    assert "--at-boot" in out
    assert "register-boot-task" not in out and "--sid" not in out


def test_the_boot_wrapper_lets_go_of_the_windows_log(tmp_path, windows, monkeypatch) -> None:
    # `service boot` runs for days; the window rotates neurowatch.log, which
    # Windows refuses while another process holds it open.
    import logging
    import logging.handlers

    monkeypatch.setattr(cli, "IS_WINDOWS", True)
    window_log = logging.handlers.RotatingFileHandler(tmp_path / "neurowatch.log")
    logging.getLogger().addHandler(window_log)
    controller, _ = _boot_controller(tmp_path, Backend(), [0])
    try:
        assert cli.main(["boot"], controller=controller) == 0
        assert window_log not in logging.getLogger().handlers
        assert window_log.stream is None, "closed"
    finally:
        logging.getLogger().removeHandler(window_log)
        window_log.close()
