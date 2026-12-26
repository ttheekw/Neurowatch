"""Pytest configuration and shared fixtures."""

from __future__ import annotations

import os

# Force the offscreen Qt platform for the entire test session BEFORE any Qt
# module is imported (pytest-qt reads QT_QPA_PLATFORM at plugin load time).
# This only affects the pytest process — production runtime is untouched.
os.environ.setdefault("QT_QPA_PLATFORM", "offscreen")
# Tests (and the subprocess probes that run the real main()) must never start,
# register or stop the user's real background service, or reach the window of
# a NeuroWatch the user has open.
os.environ["NW_SERVICE"] = "external"
os.environ["NW_UI_INSTANCE"] = f"neurowatch-ui-test-{os.getpid()}"
# A NW_UPDATE_CHECK exported in the developer's shell must not change results.
os.environ.pop("NW_UPDATE_CHECK", None)

import pytest


@pytest.fixture(autouse=True)
def _private_state_dir(tmp_path_factory):
    """A recorded start failure of the user's real recorder never reaches a test.

    Not through ``monkeypatch``: an autouse fixture asking for it makes it set up
    first and torn down last, after the tests' own fixtures that undo patches.
    """
    saved = os.environ.get("XDG_STATE_HOME")
    os.environ["XDG_STATE_HOME"] = str(tmp_path_factory.mktemp("xdg-state"))
    yield
    if saved is None:
        os.environ.pop("XDG_STATE_HOME", None)
    else:
        os.environ["XDG_STATE_HOME"] = saved


@pytest.fixture(autouse=True)
def _recorder_time_zone():
    """Recorder times start in this process's own time zone, as with a backend
    that reports none; a zone a test sets never reaches the next test."""
    from neurowatch.utils import recorder_time

    recorder_time.reset()
    yield
    recorder_time.reset()


@pytest.fixture(autouse=True)
def _no_playback_drawing_network():
    """Playback widgets never query the user's drawing database in UI tests."""
    from neurowatch.ipc import playback_analytics
    from neurowatch.models.drawing_history import DrawingWindow

    original = playback_analytics._HistoryWorker

    class OfflineHistoryWorker(original):
        def run(self):
            self.done.emit(
                DrawingWindow(tuple(self.cameras), self.at_ms - 10_000, self.at_ms + 30_000, {})
            )

    playback_analytics._HistoryWorker = OfflineHistoryWorker
    try:
        yield original
    finally:
        playback_analytics._HistoryWorker = original


@pytest.fixture(autouse=True)
def _no_event_image_network():
    """New preview widgets must never query a user's real event database.

    A subclass keeps its harmless run method even after fixture teardown,
    unlike temporarily patching a worker method while threads may be queued.
    Worker-contract tests can explicitly use the returned original class.
    """
    from neurowatch.widgets import event_list

    original = event_list._ImageWorker

    class OfflineImageWorker(original):
        def run(self):
            self.done.emit(self._event_id, self._generation, None)

    # Do not request pytest's monkeypatch fixture here: doing so makes tests'
    # own patches outlive unrelated teardown fixtures (e.g. build-info caches).
    event_list._ImageWorker = OfflineImageWorker
    try:
        yield original
    finally:
        event_list._ImageWorker = original


@pytest.fixture(autouse=True)
def _no_camera_settings_network():
    """Shown camera dialogs must not poll or control the user's recorder.

    A subclass stays offline even if a queued thread starts after teardown.
    Tests that exercise actions install their own fake worker explicitly.
    """
    from neurowatch.dialogs import camera_dialog

    original = camera_dialog._RpcWorker

    class OfflineSettingsWorker(original):
        def run(self):
            self.done.emit(RuntimeError("Offline camera settings test"))

    camera_dialog._RpcWorker = OfflineSettingsWorker
    try:
        yield original
    finally:
        camera_dialog._RpcWorker = original


@pytest.fixture(autouse=True)
def _no_security_check_network():
    """The Diagnostics view's camera security check never asks a user's real
    recorder. Tests of the section install the original (returned) themselves."""
    from neurowatch.widgets import camera_security

    original = camera_security._SecurityWorker

    class OfflineSecurityWorker(original):
        def run(self):
            self.done.emit(RuntimeError("Offline security check test"))

    camera_security._SecurityWorker = OfflineSecurityWorker
    try:
        yield original
    finally:
        camera_security._SecurityWorker = original


@pytest.fixture(autouse=True)
def _no_picture_health_network():
    """Picture health panels and the settings card never ask the user's recorder.

    A subclass stays offline even if a queued thread starts after teardown.
    Tests that exercise calls use the returned original class with a fake client.
    """
    from neurowatch.widgets import picture_health_panel

    original = picture_health_panel._PictureHealthWorker

    class OfflinePictureHealthWorker(original):
        def run(self):
            self.done.emit(RuntimeError("Offline picture health test"))

    picture_health_panel._PictureHealthWorker = OfflinePictureHealthWorker
    try:
        yield original
    finally:
        picture_health_panel._PictureHealthWorker = original


@pytest.fixture(autouse=True)
def _no_alert_network():
    """Desktop alert feeds (main window, tray) never ask a user's real recorder."""
    from neurowatch.ipc import alert_feed

    original = alert_feed._ask
    alert_feed._ask = lambda method, params, endpoint: None
    yield
    alert_feed._ask = original


@pytest.fixture(autouse=True)
def _no_update_network():
    """Update checks in widget tests never reach the public service."""
    from neurowatch.models import updates

    def offline(*args, **kwargs):
        raise OSError("Offline update test")

    original = updates.urlopen
    updates.urlopen = offline
    try:
        yield
    finally:
        updates.urlopen = original


@pytest.fixture(autouse=True)
def _no_cloud_poll():
    """The main window's cloud light never asks a recorder for ``cloud.status``
    (tests/ui/cloud tests its poll on its own).

    Not through ``monkeypatch``: that would make every test's monkeypatch
    outlive its other fixtures' teardown."""
    from neurowatch.cloud import desktop

    original = desktop._CloudPoll.start
    desktop._CloudPoll.start = lambda self, *args: None
    yield
    desktop._CloudPoll.start = original


@pytest.fixture
def app(qtbot):
    """Provide a QApplication instance for widget tests."""
    from PySide6.QtWidgets import QApplication

    instance = QApplication.instance()
    if instance is None:
        instance = QApplication([])
    return instance


class UnexpectedMessage(AssertionError):
    """A themed message or question opened that the test did not stub."""


@pytest.fixture(autouse=True)
def _no_unexpected_messages():
    """A modal message waits for a click, so one a test did not expect would
    hang the run: it fails at once with its title and text instead. Tests
    that expect one stub ``show_message``/``ask``/``confirm_action`` where
    they are used (``monkeypatch.setattr(module, "ask", ...)``)."""
    from neurowatch.dialogs.message import MessageDialog

    def refuse(dialog: MessageDialog) -> int:
        raise UnexpectedMessage(
            f"unexpected modal message {dialog.windowTitle()!r}: {dialog.text_label.text()!r}"
        )

    original = MessageDialog.exec
    MessageDialog.exec = refuse  # type: ignore[method-assign]
    yield
    MessageDialog.exec = original  # type: ignore[method-assign]
