"""Turning the hourly update check off: the saved choice, NW_UPDATE_CHECK, the
place the choice is kept, the Settings card and the main window."""

from __future__ import annotations

import json
import logging
import pathlib
import threading
from collections.abc import Callable
from types import SimpleNamespace
from typing import ClassVar

import pytest
from PySide6.QtCore import QEvent, Qt
from PySide6.QtWidgets import QApplication, QLabel, QWidget

from neurowatch.dialogs.settings_dialog import (
    UPDATE_CHECK_ENV_HINT,
    UPDATE_CHECK_HINT,
    SettingsDialog,
)
from neurowatch.main import MainWindow
from neurowatch.models import updates
from neurowatch.models.edition import Edition
from neurowatch.service import paths, update_prefs
from neurowatch.service.manager import backend_environment
from neurowatch.service.update_prefs import (
    load_update_check,
    save_update_check,
    update_check_enabled,
    update_check_forced_off,
)
from neurowatch.widgets import update_notice

# ---------------------------------------------------------------------------
# The saved choice (updates.json in the state folder)
# ---------------------------------------------------------------------------


def test_load_without_a_saved_choice_is_on() -> None:
    assert not (paths.state_dir() / "updates.json").exists()
    assert load_update_check() is True
    assert update_check_enabled() is True


def test_save_is_atomic_and_holds_only_the_choice(monkeypatch) -> None:
    moves: list[tuple[str, str]] = []
    original = pathlib.Path.replace

    def spy(self, target):
        moves.append((pathlib.Path(self).name, pathlib.Path(target).name))
        return original(self, target)

    monkeypatch.setattr(pathlib.Path, "replace", spy)

    save_update_check(False)

    folder = paths.state_dir()
    assert moves == [("updates.tmp", "updates.json")]
    assert json.loads((folder / "updates.json").read_text()) == {"check_for_updates": False}
    assert not (folder / "updates.tmp").exists()
    assert load_update_check() is False
    assert update_check_enabled() is False

    save_update_check(True)
    assert json.loads((folder / "updates.json").read_text()) == {"check_for_updates": True}
    assert load_update_check() is True


@pytest.mark.parametrize(
    "content",
    [
        None,
        "",
        "{bad",
        "[]",
        '"x"',
        "{}",
        '{"check_for_updates": "false"}',
        '{"check_for_updates": 0}',
        '{"check_for_updates": null}',
        b"\xff",
        "directory",
    ],
    ids=[
        "missing",
        "empty",
        "corrupt",
        "list",
        "string",
        "no-key",
        "text-false",
        "zero",
        "null",
        "not-utf8",
        "directory",
    ],
)
def test_bad_file_loads_as_on(content) -> None:
    path = paths.state_dir() / "updates.json"
    if content == "directory":
        path.mkdir()
    elif isinstance(content, bytes):
        path.write_bytes(content)
    elif content is not None:
        path.write_text(content)

    assert load_update_check() is True
    assert update_check_enabled() is True


def test_load_ignores_unknown_keys() -> None:
    (paths.state_dir() / "updates.json").write_text(
        '{"check_for_updates": false, "something_else": true}'
    )
    assert load_update_check() is False


def test_save_to_unwritable_state_is_logged_not_raised(monkeypatch, caplog) -> None:
    def refuse(self, target):
        raise OSError("read-only")

    monkeypatch.setattr(pathlib.Path, "replace", refuse)

    with caplog.at_level(logging.WARNING, logger=update_prefs.__name__):
        save_update_check(False)

    assert "read-only" in caplog.text
    assert not (paths.state_dir() / "updates.json").exists()
    assert load_update_check() is True


def _state_folder_refused(monkeypatch) -> None:
    """The per-user state folder cannot be created (a read-only parent, say)."""

    def refuse() -> pathlib.Path:
        raise PermissionError("Permission denied: state folder")

    monkeypatch.setattr(update_prefs, "state_dir", refuse)


def test_save_when_the_state_folder_cannot_be_made_is_logged_not_raised(
    monkeypatch, caplog
) -> None:
    _state_folder_refused(monkeypatch)

    with caplog.at_level(logging.WARNING, logger=update_prefs.__name__):
        save_update_check(False)

    assert "Permission denied" in caplog.text
    assert load_update_check() is True


# ---------------------------------------------------------------------------
# NW_UPDATE_CHECK turns the check off whatever was saved
# ---------------------------------------------------------------------------


@pytest.mark.parametrize(
    ("value", "forced_off"),
    [
        ("0", True),
        ("false", True),
        ("no", True),
        ("off", True),
        ("OFF", True),
        (" Off ", True),
        ("1", False),
        ("true", False),
        ("", False),
        (None, False),
    ],
)
@pytest.mark.parametrize("saved", [True, False])
def test_env_values(monkeypatch, value, forced_off, saved) -> None:
    save_update_check(saved)
    if value is None:
        monkeypatch.delenv(update_prefs.ENV_VAR, raising=False)
        environ: dict[str, str] = {}
    else:
        monkeypatch.setenv(update_prefs.ENV_VAR, value)
        environ = {update_prefs.ENV_VAR: value}

    assert update_check_forced_off(environ) is forced_off
    assert update_check_forced_off() is forced_off
    assert update_check_enabled() is (False if forced_off else saved)
    assert load_update_check() is saved, "the variable never changes the saved choice"


def test_env_var_name() -> None:
    assert update_prefs.ENV_VAR == "NW_UPDATE_CHECK"


# ---------------------------------------------------------------------------
# Windows keeps the choice under %LOCALAPPDATA%\Neurowatch
# ---------------------------------------------------------------------------


def test_windows_state_path(monkeypatch, tmp_path) -> None:
    local = tmp_path / "Local"
    monkeypatch.setattr(paths, "IS_WINDOWS", True)
    monkeypatch.setenv("LOCALAPPDATA", str(local))

    save_update_check(False)

    saved = local / "Neurowatch" / "updates.json"
    assert saved.is_file()
    assert json.loads(saved.read_text()) == {"check_for_updates": False}
    assert load_update_check() is False


# ---------------------------------------------------------------------------
# The checker honours the choice from the moment it is installed
# ---------------------------------------------------------------------------


class _Window(QWidget):
    """The two hooks ``update_notice.install`` needs from the main window."""

    def __init__(self) -> None:
        super().__init__()
        self.indicators: list[QWidget] = []
        self.callbacks: list[Callable[[], None]] = []

    def add_status_indicator(self, widget: QWidget) -> None:
        self.indicators.append(widget)

    def add_shutdown_callback(self, callback: Callable[[], None]) -> None:
        self.callbacks.append(callback)


def _urlopen_counter(monkeypatch) -> list[object]:
    """Record every update request. Raises ``OSError`` like the offline fixture, so a
    call on the worker thread stays quiet and the test asserts on the list instead."""
    calls: list[object] = []

    def counter(*args, **kwargs):
        calls.append(args)
        raise OSError("Counted update request")

    monkeypatch.setattr(updates, "urlopen", counter)
    return calls


def _release_build(monkeypatch) -> None:
    """A release label, so ``read_latest`` really asks (development builds never do)."""
    monkeypatch.setattr(update_notice, "build_identity", lambda: SimpleNamespace(label="1.0.0"))


def test_default_is_on_and_checks_at_start(qtbot) -> None:
    assert update_check_enabled() is True
    fetched: list[str] = []

    def fetch(current: str) -> str | None:
        fetched.append(current)
        return "v1.2.3"

    checker = update_notice.UpdateChecker("1.0.0", fetch=fetch)
    qtbot.addWidget(checker.notice)
    assert checker.enabled is True

    checker.start()

    qtbot.waitUntil(lambda: checker.notice.text() == "Update available: v1.2.3")
    qtbot.waitUntil(lambda: checker.worker is None)
    assert fetched == ["1.0.0"]
    assert checker.timer.isActive()
    assert checker.timer.interval() == 3_600_000
    checker.stop()


def test_saved_on_at_start_makes_one_request(qtbot, monkeypatch) -> None:
    """Positive control for the test below: the same setup with the check on asks once."""
    calls = _urlopen_counter(monkeypatch)
    _release_build(monkeypatch)
    window = _Window()
    qtbot.addWidget(window)

    checker = update_notice.install(window, enabled=update_check_enabled())

    qtbot.waitUntil(lambda: len(calls) == 1)
    qtbot.waitUntil(lambda: checker.worker is None)
    assert checker.timer.isActive()
    checker.stop()


def test_off_at_start_makes_no_request(qtbot, monkeypatch) -> None:
    save_update_check(False)
    calls = _urlopen_counter(monkeypatch)
    _release_build(monkeypatch)
    window = _Window()
    qtbot.addWidget(window)

    checker = update_notice.install(window, enabled=update_check_enabled())
    qtbot.wait(50)
    assert checker.enabled is False
    assert checker.worker is None
    assert not checker.timer.isActive()

    # Two simulated hours of timer time, and a direct call for good measure.
    checker.timer.timeout.emit()
    checker.timer.timeout.emit()
    checker.check()
    qtbot.wait(50)

    assert checker.worker is None
    assert not checker.timer.isActive()
    assert calls == []
    assert checker.notice.isHidden()
    checker.stop()


def test_disabled_checker_ignores_a_result(qtbot) -> None:
    checker = update_notice.UpdateChecker("1.0.0", fetch=lambda current: "v1.2.3", enabled=False)
    qtbot.addWidget(checker.notice)

    checker._received(True, "v1.2.3")

    assert checker.notice.isHidden()
    assert checker.notice.text() == ""


def test_disabled_install_still_has_notice(qtbot, monkeypatch) -> None:
    _release_build(monkeypatch)
    window = _Window()
    qtbot.addWidget(window)

    checker = update_notice.install(window, enabled=False)

    assert window.indicators == [checker.notice]
    assert len(window.callbacks) == 1
    # The main window sets the edition on the notice whether or not checks are on.
    checker.notice.edition = "unlimited"
    assert checker.notice.edition == "unlimited"
    assert checker.notice.isHidden()
    window.callbacks[0]()
    assert not checker.timer.isActive()
    assert checker.worker is None


# ---------------------------------------------------------------------------
# Turning the check off and on while the window is open
# ---------------------------------------------------------------------------


class _Gate:
    """A fetch that waits until the test releases it, so a check stays in flight.

    Each call is recorded. The wait is bounded and then raises ``OSError`` (quiet, like
    the offline fixture), so a missed release never hangs the test run."""

    def __init__(self, version: str | None = "v1.2.3") -> None:
        self.version = version
        self.calls: list[str] = []
        self.entered = threading.Event()
        self.released = threading.Event()

    def fetch(self, current: str) -> str | None:
        self.calls.append(current)
        self.entered.set()
        if not self.released.wait(10):
            raise OSError("The test did not release the update check")
        return self.version


@pytest.fixture
def gate():
    gate = _Gate()
    yield gate
    gate.released.set()


@pytest.fixture
def make_checker(qtbot):
    """Builds checkers for the installed version 1.0.0 and stops each one at teardown,
    so a result still held by a failed test never reaches a deleted notice."""
    made: list[update_notice.UpdateChecker] = []

    def make(
        fetch: Callable[[str], str | None], *, enabled: bool = True
    ) -> update_notice.UpdateChecker:
        checker = update_notice.UpdateChecker("1.0.0", fetch=fetch, enabled=enabled)
        qtbot.addWidget(checker.notice)
        made.append(checker)
        return checker

    yield make
    for checker in made:
        checker.stop()


def _show_notice(qtbot, checker: update_notice.UpdateChecker, version: str = "v1.2.3") -> None:
    """Let one quick check run so the notice shows ``version``."""
    checker.fetch = lambda current: version
    checker.start()
    qtbot.waitUntil(lambda: checker.notice.text() == f"Update available: {version}")
    qtbot.waitUntil(lambda: checker.worker is None)


def test_turning_off_keeps_a_shown_notice(qtbot, make_checker) -> None:
    fetched: list[str] = []

    def fetch(current: str) -> str | None:
        fetched.append(current)
        return "v9.9.9"

    checker = make_checker(fetch)
    _show_notice(qtbot, checker)
    checker.fetch = fetch

    checker.set_enabled(False)

    assert checker.enabled is False
    assert not checker.notice.isHidden()
    assert checker.notice.text() == "Update available: v1.2.3"
    assert not checker.timer.isActive()
    checker.check()
    checker.timer.timeout.emit()
    assert checker.worker is None
    assert fetched == []
    checker.stop()


@pytest.mark.parametrize(
    ("showing", "arriving"),
    [(False, "v1.2.3"), (True, None), (True, "v9.9.9")],
    ids=["no-notice-yet", "notice-showing-result-none", "notice-showing-result-newer"],
)
def test_result_after_turn_off_is_discarded(qtbot, make_checker, gate, showing, arriving) -> None:
    gate.version = arriving
    checker = make_checker(gate.fetch)
    if showing:
        _show_notice(qtbot, checker)
        checker.fetch = gate.fetch
        checker.check()
    else:
        checker.start()
    qtbot.waitUntil(gate.entered.is_set)
    in_flight = checker.worker
    assert in_flight is not None

    checker.set_enabled(False)
    assert checker.worker is in_flight, "the running check is left to finish"
    gate.released.set()
    qtbot.waitUntil(lambda: checker.worker is None)

    assert gate.calls == ["1.0.0"]
    if showing:
        assert not checker.notice.isHidden()
        assert checker.notice.text() == "Update available: v1.2.3"
    else:
        assert checker.notice.isHidden()
        assert checker.notice.text() == ""
    assert not checker.timer.isActive()
    checker.stop()


def test_turning_on_checks_at_once_and_rearms(qtbot, make_checker) -> None:
    fetched: list[str] = []

    def fetch(current: str) -> str | None:
        fetched.append(current)
        return "v1.2.3"

    checker = make_checker(fetch, enabled=False)
    checker.start()
    assert not checker.timer.isActive()

    checker.set_enabled(True)

    assert checker.enabled is True
    assert checker.worker is not None, "the check starts straight away"
    assert checker.timer.isActive()
    assert checker.timer.interval() == 3_600_000
    qtbot.waitUntil(lambda: checker.notice.text() == "Update available: v1.2.3")
    qtbot.waitUntil(lambda: checker.worker is None)
    assert not checker.notice.isHidden()
    assert fetched == ["1.0.0"]
    checker.stop()


def test_turning_on_updates_a_notice_kept_while_off(qtbot, make_checker) -> None:
    checker = make_checker(lambda current: "v1.2.3")
    _show_notice(qtbot, checker)
    checker.set_enabled(False)
    checker.fetch = lambda current: None  # Up to date by now.

    checker.set_enabled(True)

    qtbot.waitUntil(lambda: checker.worker is None)
    assert checker.notice.isHidden()
    checker.stop()


def test_quick_off_on_never_runs_two_workers(qtbot, make_checker, gate) -> None:
    checker = make_checker(gate.fetch)
    checker.start()
    qtbot.waitUntil(gate.entered.is_set)
    in_flight = checker.worker
    assert in_flight is not None

    for wanted in (False, True, False, True):
        checker.set_enabled(wanted)
        assert checker.worker is in_flight

    assert gate.calls == ["1.0.0"]
    assert checker.timer.isActive()
    gate.released.set()
    # Checks are on again when the result arrives, so it counts as the check.
    qtbot.waitUntil(lambda: checker.notice.text() == "Update available: v1.2.3")
    qtbot.waitUntil(lambda: checker.worker is None)
    assert gate.calls == ["1.0.0"]
    checker.stop()


def test_turning_on_after_a_result_was_dropped_checks_again(qtbot, make_checker, gate) -> None:
    """Off, the result arrives and is dropped, then on again before the worker has
    ended: the dropped result cannot stand in for the check, so one more check runs
    as soon as the worker ends (still one at a time)."""
    checker = make_checker(gate.fetch)
    checker.start()
    qtbot.waitUntil(gate.entered.is_set)
    in_flight = checker.worker
    assert in_flight is not None

    # Hold the worker thread just after it has sent its result.
    sent = threading.Event()
    hold = threading.Event()

    def pause_after_result(success: bool, version: object) -> None:
        sent.set()
        hold.wait(10)

    in_flight.done.connect(pause_after_result, Qt.ConnectionType.DirectConnection)
    checker.set_enabled(False)
    gate.released.set()
    try:
        qtbot.waitUntil(sent.is_set)
        QApplication.processEvents()  # Delivers the result while checks are off.
        assert checker.notice.isHidden()
        assert checker.worker is in_flight

        checker.set_enabled(True)
        assert checker.worker is in_flight, "never two workers"
        assert gate.calls == ["1.0.0"]
    finally:
        hold.set()

    qtbot.waitUntil(lambda: len(gate.calls) == 2)
    qtbot.waitUntil(lambda: checker.notice.text() == "Update available: v1.2.3")
    qtbot.waitUntil(lambda: checker.worker is None)
    assert gate.calls == ["1.0.0", "1.0.0"]
    checker.stop()


@pytest.mark.parametrize("enabled", [True, False])
def test_set_enabled_after_shutdown_does_nothing(qtbot, make_checker, enabled) -> None:
    fetched: list[str] = []

    def fetch(current: str) -> str | None:
        fetched.append(current)
        return "v1.2.3"

    checker = make_checker(fetch, enabled=enabled)
    checker.start()
    qtbot.waitUntil(lambda: checker.worker is None and len(fetched) == int(enabled))
    checker.stop()

    checker.set_enabled(not enabled)
    checker.set_enabled(True)

    assert checker.enabled is enabled
    assert not checker.timer.isActive()
    assert checker.worker is None
    assert fetched == ["1.0.0"] * int(enabled)


def test_edition_reaches_a_notice_shown_after_turning_on(qtbot, monkeypatch) -> None:
    opened: list[str] = []
    monkeypatch.setattr(
        update_notice.QDesktopServices, "openUrl", lambda url: opened.append(url.toString())
    )
    _release_build(monkeypatch)
    window = _Window()
    qtbot.addWidget(window)
    checker = update_notice.install(window, enabled=False)
    checker.notice.edition = "unlimited"
    checker.fetch = lambda current: "v1.0.1"

    checker.set_enabled(True)

    qtbot.waitUntil(lambda: checker.notice.text() == "Update available: v1.0.1")
    qtbot.waitUntil(lambda: checker.worker is None)
    checker.notice.click()
    assert opened == ["https://neurowatch.app/downloads?version=v1.0.1&edition=unlimited"]
    window.callbacks[0]()


# ---------------------------------------------------------------------------
# Settings > General > Updates
# ---------------------------------------------------------------------------


def _dialog(qtbot, monkeypatch, config: dict | None = None, **kwargs) -> SettingsDialog:
    monkeypatch.setattr(SettingsDialog, "_scan_drives", lambda self: None)
    monkeypatch.setattr(SettingsDialog, "_read_archive_status", lambda self: None)
    dlg = SettingsDialog(config or {}, **kwargs)
    qtbot.addWidget(dlg)
    return dlg


def _general_cards(dlg: SettingsDialog) -> list[QWidget]:
    layout = dlg._pages["general"]
    return [w for i in range(layout.count()) if (w := layout.itemAt(i).widget()) is not None]


def _hints(dlg: SettingsDialog) -> list[str]:
    return [label.text() for label in dlg._stack.widget(0).findChildren(QLabel)]


def test_updates_card_on_general_page(qtbot, monkeypatch) -> None:
    dlg = _dialog(qtbot, monkeypatch)

    assert dlg._stack.widget(0).isAncestorOf(dlg._check_updates)
    cards = _general_cards(dlg)
    site = next(i for i, card in enumerate(cards) if card.isAncestorOf(dlg._site_name))
    assert cards[site + 1].isAncestorOf(dlg._check_updates), "right under Site and appearance"
    assert dlg._check_updates.text() == "Check for updates every hour"
    assert dlg._check_updates.isChecked(), "on by default"
    assert dlg._check_updates.isEnabled()
    assert dlg._check_updates.accessibleDescription() == UPDATE_CHECK_HINT
    assert UPDATE_CHECK_HINT in _hints(dlg)
    assert UPDATE_CHECK_ENV_HINT not in _hints(dlg)
    assert "\N{EM DASH}" not in UPDATE_CHECK_HINT
    assert dlg.update_check() is True


def test_updates_card_shows_the_saved_choice(qtbot, monkeypatch) -> None:
    dlg = _dialog(qtbot, monkeypatch, update_check=False)

    assert not dlg._check_updates.isChecked()
    assert dlg._check_updates.isEnabled()
    assert dlg.update_check() is False

    dlg._check_updates.click()
    assert dlg.update_check() is True


def test_unticking_returns_off(qtbot, monkeypatch) -> None:
    dlg = _dialog(qtbot, monkeypatch, update_check=True)

    dlg._check_updates.click()

    assert dlg.update_check() is False


def test_update_choice_is_not_sent_to_the_backend(qtbot, monkeypatch) -> None:
    on = _dialog(qtbot, monkeypatch, update_check=True).get_config()
    off = _dialog(qtbot, monkeypatch, update_check=False).get_config()
    forced = _dialog(qtbot, monkeypatch, update_check_forced_off=True).get_config()

    assert on == off == forced


def test_cancel_in_the_dialog_saves_nothing(qtbot, monkeypatch) -> None:
    save_update_check(True)
    saved = (paths.state_dir() / "updates.json").read_text()
    dlg = _dialog(qtbot, monkeypatch, update_check=load_update_check())

    dlg._check_updates.click()
    dlg.reject()

    assert (paths.state_dir() / "updates.json").read_text() == saved
    assert load_update_check() is True


@pytest.mark.parametrize("saved", [True, False])
def test_env_locks_checkbox(qtbot, monkeypatch, saved) -> None:
    save_update_check(saved)
    before = (paths.state_dir() / "updates.json").read_text()

    dlg = _dialog(qtbot, monkeypatch, update_check=saved, update_check_forced_off=True)

    assert not dlg._check_updates.isChecked()
    assert not dlg._check_updates.isEnabled()
    assert dlg._update_check_env_note.text() == UPDATE_CHECK_ENV_HINT
    assert dlg._stack.widget(0).isAncestorOf(dlg._update_check_env_note)
    assert UPDATE_CHECK_HINT in _hints(dlg)
    assert dlg.update_check() is None, "nothing to save while the variable rules"

    dlg.accept()

    assert (paths.state_dir() / "updates.json").read_text() == before
    assert load_update_check() is saved


# ---------------------------------------------------------------------------
# The main window: start-up, Settings and the backend's environment
# ---------------------------------------------------------------------------


class _FakeClient:
    """Answers the main window's IPC calls in place of a backend and records them."""

    _endpoint = "unix:/nonexistent/test-update-check.sock"
    calls: ClassVar[list[tuple[str, object]]] = []

    def __init__(self, endpoint: str | None = None) -> None:
        pass

    def is_online(self) -> bool:
        return True

    def call(self, method, params=None):
        _FakeClient.calls.append((method, params))
        if method == "config.get":
            return {
                "version": 3,
                "site_name": "Test Site",
                "wall": {"rows": 3, "cols": 3, "auto_fit": True, "page_interval_sec": 0},
                "ui": {"theme": "dark", "fullscreen": False},
            }
        if method == "camera.list":
            return []
        if method == "camera.status_all":
            return {}
        return {"ok": True}


@pytest.fixture
def make_window(monkeypatch, qtbot):
    """Builds a real ``MainWindow`` against the fake client. Call it after the
    saved choice and the environment are set up: the window reads both when it
    is built."""
    _FakeClient.calls = []
    monkeypatch.setattr("neurowatch.main.SyncIpcClient", _FakeClient)
    monkeypatch.setattr("neurowatch.ipc.frame_reader.SHM_PREFIX", "/nonexistent/nw-test-")
    monkeypatch.setattr(SettingsDialog, "_scan_drives", lambda self: None)
    monkeypatch.setattr(SettingsDialog, "_read_archive_status", lambda self: None)
    made: list[MainWindow] = []

    def make() -> MainWindow:
        window = MainWindow()
        qtbot.addWidget(window)
        made.append(window)
        return window

    yield make
    for window in made:
        window._update_checker.stop()
        window.close()
        window.deleteLater()
    QApplication.sendPostedEvents(None, QEvent.Type.DeferredDelete)


def _settings(
    monkeypatch, qtbot, win: MainWindow, *, tick: bool | None, accept: bool
) -> list[bool]:
    """Open Settings with ``run_dialog`` standing in for the person: set the box
    to ``tick`` (None: leave it), then accept or cancel. Returns what the box
    showed when the dialog opened, after any backend save has finished."""
    shown: list[bool] = []

    def person(dlg: SettingsDialog) -> int:
        shown.append(dlg._check_updates.isChecked())
        if tick is not None:
            dlg._check_updates.setChecked(tick)
        if accept:
            return SettingsDialog.DialogCode.Accepted
        return SettingsDialog.DialogCode.Rejected

    monkeypatch.setattr("neurowatch.main.run_dialog", person)
    win._open_settings()
    qtbot.waitUntil(lambda: win._settings_worker is None)
    return shown


def _config_sets() -> list[dict]:
    return [params for method, params in _FakeClient.calls if method == "config.set"]


@pytest.mark.parametrize("saved", [True, False], ids=["saved-on", "saved-off"])
def test_main_window_honours_the_saved_choice(qtbot, monkeypatch, make_window, saved) -> None:
    """Off: no request at start, nor over two simulated hours. On (the positive
    control): the same window asks once and keeps the hourly timer."""
    save_update_check(saved)
    calls = _urlopen_counter(monkeypatch)
    _release_build(monkeypatch)

    win = make_window()
    checker = win._update_checker

    assert checker.enabled is saved
    if saved:
        qtbot.waitUntil(lambda: len(calls) == 1)
        qtbot.waitUntil(lambda: checker.worker is None)
        assert checker.timer.isActive()
        assert checker.timer.interval() == 3_600_000
        return
    qtbot.wait(50)
    checker.timer.timeout.emit()
    checker.timer.timeout.emit()
    qtbot.wait(50)
    assert checker.worker is None
    assert not checker.timer.isActive()
    assert calls == []
    # The edition still reaches the notice while checks are off.
    win._set_edition(Edition(edition="unlimited"))
    assert checker.notice.edition == "unlimited"


@pytest.mark.parametrize("value", ["0", "false", "no", "off", "OFF"])
def test_env_forces_off_over_saved_on(qtbot, monkeypatch, make_window, value) -> None:
    save_update_check(True)
    monkeypatch.setenv("NW_UPDATE_CHECK", value)
    calls = _urlopen_counter(monkeypatch)
    _release_build(monkeypatch)

    win = make_window()

    qtbot.wait(50)
    assert win._update_checker.enabled is False
    assert not win._update_checker.timer.isActive()
    assert win._update_checker.worker is None
    assert calls == []
    assert load_update_check() is True, "the saved choice is left as it was"


def test_cancel_in_settings_changes_nothing(qtbot, monkeypatch, make_window) -> None:
    win = make_window()
    checker = win._update_checker

    shown = _settings(monkeypatch, qtbot, win, tick=False, accept=False)

    assert shown == [True], "checked by default"
    assert not (paths.state_dir() / "updates.json").exists()
    assert checker.enabled is True
    assert checker.timer.isActive()
    assert _config_sets() == []


def test_accepting_settings_saves_and_applies(qtbot, monkeypatch, make_window) -> None:
    win = make_window()
    checker = win._update_checker
    path = paths.state_dir() / "updates.json"

    shown = _settings(monkeypatch, qtbot, win, tick=None, accept=True)
    assert shown == [True]
    assert not path.exists(), "nothing changed, nothing written"
    assert checker.enabled is True

    shown = _settings(monkeypatch, qtbot, win, tick=False, accept=True)
    assert shown == [True]
    assert json.loads(path.read_text()) == {"check_for_updates": False}
    assert load_update_check() is False
    assert checker.enabled is False
    assert not checker.timer.isActive()

    shown = _settings(monkeypatch, qtbot, win, tick=True, accept=True)
    assert shown == [False], "the dialog opens with the saved choice"
    assert json.loads(path.read_text()) == {"check_for_updates": True}
    assert load_update_check() is True
    assert checker.enabled is True
    assert checker.timer.isActive()
    qtbot.waitUntil(lambda: checker.worker is None)


def test_state_folder_refused_still_saves_the_other_settings(
    qtbot, monkeypatch, make_window
) -> None:
    win = make_window()
    checker = win._update_checker
    _state_folder_refused(monkeypatch)

    shown = _settings(monkeypatch, qtbot, win, tick=False, accept=True)

    assert shown == [True]
    assert len(_config_sets()) == 1, "the rest of Settings is still sent to the backend"
    assert checker.enabled is False
    assert not checker.timer.isActive()


def test_after_a_failed_save_settings_shows_what_the_window_does(
    qtbot, monkeypatch, make_window
) -> None:
    """Unticking with a full disk: checks stop for this session. Reopening Settings
    shows the box unticked, and Save with no change keeps checks off."""
    win = make_window()
    checker = win._update_checker
    path = paths.state_dir() / "updates.json"
    real_write = pathlib.Path.write_text

    def disk_full(self, *args, **kwargs):
        if self.name == "updates.tmp":
            raise OSError("No space left on device")
        return real_write(self, *args, **kwargs)

    monkeypatch.setattr(pathlib.Path, "write_text", disk_full)

    _settings(monkeypatch, qtbot, win, tick=False, accept=True)
    assert checker.enabled is False
    assert not path.exists()

    shown = _settings(monkeypatch, qtbot, win, tick=None, accept=True)

    assert shown == [False], "the box shows that checks are off"
    assert checker.enabled is False, "Save with no change keeps checks off"
    assert not checker.timer.isActive()

    # Room on the disk again: Save with no change now keeps the choice.
    monkeypatch.setattr(pathlib.Path, "write_text", real_write)
    shown = _settings(monkeypatch, qtbot, win, tick=None, accept=True)

    assert shown == [False]
    assert json.loads(path.read_text()) == {"check_for_updates": False}
    assert checker.enabled is False


def test_accepting_while_forced_off_leaves_the_file(qtbot, monkeypatch, make_window) -> None:
    save_update_check(True)
    path = paths.state_dir() / "updates.json"
    before = path.read_text()
    monkeypatch.setenv("NW_UPDATE_CHECK", "0")
    win = make_window()
    locked: list[bool] = []

    def person(dlg: SettingsDialog) -> int:
        locked.append(not dlg._check_updates.isEnabled() and not dlg._check_updates.isChecked())
        return SettingsDialog.DialogCode.Accepted

    monkeypatch.setattr("neurowatch.main.run_dialog", person)
    win._open_settings()
    qtbot.waitUntil(lambda: win._settings_worker is None)

    assert locked == [True]
    assert path.read_text() == before
    assert win._update_checker.enabled is False
    assert not win._update_checker.timer.isActive()


def test_update_choice_does_not_change_the_backend_payload(qtbot, monkeypatch, make_window) -> None:
    win = make_window()

    _settings(monkeypatch, qtbot, win, tick=None, accept=True)
    _settings(monkeypatch, qtbot, win, tick=False, accept=True)
    _settings(monkeypatch, qtbot, win, tick=True, accept=True)

    sent = _config_sets()
    assert len(sent) == 3
    assert sent[0].keys() == sent[1].keys() == sent[2].keys()
    assert sent[0] == sent[1] == sent[2]
    assert "update" not in json.dumps(sent[0]).lower()
    qtbot.waitUntil(lambda: win._update_checker.worker is None)


def test_env_var_not_passed_to_backend(monkeypatch) -> None:
    monkeypatch.setenv("NW_UPDATE_CHECK", "0")
    monkeypatch.setenv("NW_CONFIG", "/nonexistent/config.json")

    env = backend_environment()

    assert "NW_UPDATE_CHECK" not in env
    assert env["NW_CONFIG"] == "/nonexistent/config.json", "other NW_ settings still pass"
