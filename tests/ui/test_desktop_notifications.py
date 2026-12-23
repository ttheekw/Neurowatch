"""Exercise the tray and the actual Qt D-Bus marshalling against a private bus."""

from __future__ import annotations

import json
import os
import select
import shutil
import subprocess
import sys
from contextlib import ExitStack
from types import SimpleNamespace

import pytest
from PySide6.QtCore import ClassInfo, QObject, Signal, Slot
from PySide6.QtGui import QDesktopServices
from PySide6.QtWidgets import QSystemTrayIcon

from neurowatch import tray as tray_module


@pytest.fixture
def tray(qapp, monkeypatch):
    monkeypatch.setattr(tray_module, "has_session_bus", lambda: False)
    opened, messages, launched = [], [], []
    monkeypatch.setattr(
        QDesktopServices, "openUrl", lambda url: opened.append(url.toLocalFile()) or True
    )
    app = tray_module.TrayApp(launch_ui=lambda: launched.append(True), ensure_service=False)
    monkeypatch.setattr(app.icon, "showMessage", lambda *args: messages.append(args))
    yield SimpleNamespace(app=app, opened=opened, messages=messages, launched=launched)
    app.shutdown()


def clip(tmp_path, name):
    path = tmp_path / f"{name}.mp4"
    path.write_bytes(b"clip")
    return {"title": name, "message": "Motion <Gate>", "clip_path": str(path)}


def test_qt_fallback_uses_last_notification_and_consumes_it(tray, tmp_path):
    first, second = clip(tmp_path, "first"), clip(tmp_path, "second")
    tray.app.show_alert(first)
    tray.app.show_alert(second)
    assert [m[0] for m in tray.messages] == ["first", "second"]
    tray.app.icon.messageClicked.emit()
    assert tray.opened == [second["clip_path"]]
    tray.app.icon.messageClicked.emit()
    assert tray.launched == [True]
    tray.app.show_alert(first)
    tray.app.show_alert({"title": "No clip"})
    tray.app.icon.messageClicked.emit()
    assert tray.opened == [second["clip_path"]]
    assert tray.launched == [True, True]


def test_windows_uses_qt_without_trying_dbus(tray, tmp_path, monkeypatch):
    monkeypatch.setattr(tray_module, "sys", SimpleNamespace(platform="win32"))
    monkeypatch.setattr(tray_module, "IS_WINDOWS", True)
    monkeypatch.setattr(
        tray_module, "has_session_bus", lambda: pytest.fail("unexpected D-Bus access")
    )
    alert = clip(tmp_path, "windows")
    tray.app.show_alert(alert)
    assert tray.messages[0][1] == "Motion <Gate>"
    tray.app.icon.messageClicked.emit()
    assert tray.opened == [alert["clip_path"]]


def test_missing_qtdbus_uses_qt(tray, tmp_path, monkeypatch):
    monkeypatch.setattr(tray_module, "sys", SimpleNamespace(platform="linux"))
    monkeypatch.setattr(tray_module, "has_session_bus", lambda: True)
    monkeypatch.setitem(sys.modules, "neurowatch.desktop_notifications", None)
    alert = clip(tmp_path, "fallback")
    tray.app.show_alert(alert)
    assert tray.messages[0][0] == "fallback"
    tray.app.icon.messageClicked.emit()
    assert tray.opened == [alert["clip_path"]]


def test_service_warning_clears_fallback_clip(tray, tmp_path):
    tray.app.show_alert(clip(tmp_path, "first"))
    tray.app._on_action_done("start", False)
    assert tray.messages[-1][2] == QSystemTrayIcon.MessageIcon.Warning
    tray.app.icon.messageClicked.emit()
    assert tray.opened == [] and tray.launched == [True]


START_ID = 2**31 + 1  # deliberately above INT32_MAX


def _serve_notifications():
    """A mock freedesktop service on a separate process, controlled over pipes."""
    from PySide6.QtCore import QCoreApplication, QSocketNotifier
    from PySide6.QtDBus import QDBusConnection

    from neurowatch.desktop_notifications import PATH, SERVICE

    app = QCoreApplication([])
    bus = QDBusConnection.sessionBus()

    @ClassInfo(**{"D-Bus Interface": SERVICE})
    class Server(QObject):
        ActionInvoked = Signal("uint", str)
        NotificationClosed = Signal("uint", "uint")

        def __init__(self):
            super().__init__()
            self.capabilities = ["actions", "body-markup"]
            self.calls = []
            self.next_id = START_ID
            self.fail = False

        @Slot(result="QStringList")
        def GetCapabilities(self):  # noqa: N802 - D-Bus method name
            return self.capabilities

        @Slot(
            str,
            "uint",
            str,
            str,
            str,
            "QStringList",
            "QVariantMap",
            int,
            result="uint",
        )
        def Notify(self, *args):  # noqa: N802 - D-Bus method name
            self.calls.append(args)
            if self.fail:
                return 0
            result = self.next_id
            self.next_id += 1
            return result

        def control(self):
            command, *args = json.loads(sys.stdin.readline())
            if command == "calls":
                result = self.calls
            elif command == "click":
                self.ActionInvoked.emit(*args)
                result = True
            elif command == "close":
                self.NotificationClosed.emit(*args)
                result = True
            elif command == "unregister":
                result = bus.unregisterService(SERVICE)
            else:
                setattr(self, command, args[0])
                result = True
            print(json.dumps(result), flush=True)

    server = Server()
    assert bus.registerService(SERVICE)
    assert bus.registerObject(PATH, server, QDBusConnection.RegisterOption.ExportAllContents)
    control = QSocketNotifier(sys.stdin.fileno(), QSocketNotifier.Type.Read)
    control.activated.connect(server.control)
    print("ready", flush=True)
    app.exec()


class _Server:
    def __init__(self, process):
        self.process = process
        assert self._read() == "ready"

    def _read(self):
        assert select.select([self.process.stdout], [], [], 5)[0], "mock service timed out"
        return self.process.stdout.readline().strip()

    def call(self, command, *args):
        self.process.stdin.write(json.dumps([command, *args]) + "\n")
        self.process.stdin.flush()
        return json.loads(self._read())

    @property
    def calls(self):
        return self.call("calls")


@pytest.fixture
def native_bus(qapp, monkeypatch):
    if not sys.platform.startswith("linux") or not shutil.which("dbus-daemon"):
        pytest.skip("requires a Linux D-Bus daemon")
    qt_dbus = pytest.importorskip("PySide6.QtDBus")
    from neurowatch import desktop_notifications as native

    # Never send messages to the user's notification service. A separate
    # process exercises the real wire types, callbacks and sender IDs.
    with ExitStack() as stack:
        daemon = stack.enter_context(
            subprocess.Popen(
                ["dbus-daemon", "--session", "--nofork", "--print-address=1"],
                stdout=subprocess.PIPE,
                text=True,
            )
        )
        stack.callback(daemon.terminate)
        address = daemon.stdout.readline().strip()
        connection = qt_dbus.QDBusConnection
        client = connection.connectToBus(address, "test-notification-client")
        assert client.isConnected()
        stack.callback(connection.disconnectFromBus, "test-notification-client")

        def register():
            process = stack.enter_context(
                subprocess.Popen(
                    [sys.executable, __file__],
                    stdin=subprocess.PIPE,
                    stdout=subprocess.PIPE,
                    text=True,
                    env={**os.environ, "DBUS_SESSION_BUS_ADDRESS": address},
                )
            )
            stack.callback(process.terminate)
            return _Server(process)

        server = register()
        monkeypatch.setattr(connection, "sessionBus", lambda: client)
        yield SimpleNamespace(server=server, register=register, module=native)


@pytest.fixture
def native_tray(native_bus, tray, monkeypatch):
    monkeypatch.setattr(tray_module, "has_session_bus", lambda: True)
    yield tray
    # Stop the worker before disconnecting the isolated D-Bus connections.
    tray.app.shutdown()


def test_native_clicks_open_their_own_clips_out_of_order(native_tray, native_bus, tmp_path, qtbot):
    tray = native_tray
    server = native_bus.server
    first, second, third = (clip(tmp_path, name) for name in ("first", "second", "third"))
    start_id = START_ID
    for alert in (first, second, third):
        tray.app.show_alert(alert)
    qtbot.waitUntil(lambda: len(server.calls) == 3)
    assert server.calls[0] == [
        "NeuroWatch",
        0,
        "dialog-information",
        "first",
        "Motion &lt;Gate&gt;",
        ["default", "Open"],
        {},
        10000,
    ]
    for offset, alert in ((1, second), (0, first), (2, third)):
        # Qt's Linux tray can also emit a generic click for a broadcast
        # ActionInvoked. It must not trigger another open.
        tray.app.icon.messageClicked.emit()
        server.call("click", start_id + offset, "default")
        qtbot.waitUntil(
            lambda alert=alert: bool(tray.opened) and tray.opened[-1] == alert["clip_path"]
        )
    server.call("click", start_id + 1, "default")  # duplicate click
    qtbot.wait(50)
    assert tray.opened == [a["clip_path"] for a in (second, first, third)]
    assert not tray.messages and not tray.launched


def test_native_closed_evicted_and_unknown_notifications_are_ignored(
    native_tray,
    native_bus,
    monkeypatch,
    tmp_path,
    qtbot,
):
    tray, server = native_tray, native_bus.server
    monkeypatch.setattr(native_bus.module, "MAX_TRACKED", 2)
    start_id = START_ID
    for n in range(3):
        tray.app.show_alert(clip(tmp_path, str(n)))
    qtbot.waitUntil(lambda: len(server.calls) == 3)
    server.call("close", start_id + 1, 2)
    for notification_id in (start_id, start_id + 1, start_id + 100):
        server.call("click", notification_id, "default")
    server.call("click", start_id + 2, "unrecognized-action")
    server.call("click", start_id + 2, "default")
    qtbot.waitUntil(lambda: len(tray.opened) == 1)
    assert tray.opened == [str(tmp_path / "2.mp4")]
    assert not tray.launched and not tray.messages


def test_native_server_restart_cannot_reuse_old_alert_ids(native_tray, native_bus, tmp_path, qtbot):
    tray, server = native_tray, native_bus.server
    first, second = clip(tmp_path, "first"), clip(tmp_path, "second")
    start_id = START_ID
    tray.app.show_alert(first)
    qtbot.waitUntil(lambda: len(server.calls) == 1)
    assert server.call("unregister")
    replacement = native_bus.register()
    # This click belongs to the new daemon, even though the old daemon used its ID.
    replacement.call("click", start_id, "default")
    tray.app.show_alert(second)
    qtbot.waitUntil(lambda: len(replacement.calls) == 1)
    replacement.call("click", start_id, "default")
    qtbot.waitUntil(lambda: len(tray.opened) == 1)
    assert tray.opened == [second["clip_path"]]


@pytest.mark.parametrize("failure", ["no-actions", "notify-failed", "no-service"])
def test_native_dispatch_failure_uses_qt_fallback(
    native_tray, native_bus, failure, tmp_path, qtbot
):
    tray, server = native_tray, native_bus.server
    if failure == "no-actions":
        server.call("capabilities", [])
    elif failure == "notify-failed":
        server.call("fail", True)
    else:
        assert server.call("unregister")
    alert = clip(tmp_path, "fallback")
    tray.app.show_alert(alert)
    qtbot.waitUntil(lambda: len(tray.messages) == 1)
    tray.app.icon.messageClicked.emit()
    assert tray.opened == [alert["clip_path"]]
    assert not tray.launched


def test_native_missing_clip_opens_app_and_disarms_old_qt_fallback(
    native_tray, native_bus, tmp_path, qtbot
):
    tray, server = native_tray, native_bus.server
    server.call("capabilities", [])
    fallback = clip(tmp_path, "fallback")
    tray.app.show_alert(fallback)
    qtbot.waitUntil(lambda: len(tray.messages) == 1)
    server.call("capabilities", ["actions"])
    alert = clip(tmp_path, "deleted")
    start_id = START_ID
    tray.app.show_alert(alert)
    qtbot.waitUntil(lambda: len(server.calls) == 1)
    assert server.calls[0][4] == "Motion <Gate>"
    (tmp_path / "deleted.mp4").unlink()
    server.call("click", start_id, "default")
    qtbot.waitUntil(lambda: tray.launched == [True])
    tray.app.icon.messageClicked.emit()
    assert tray.opened == [] and tray.launched == [True]


def test_native_failure_after_success_cannot_open_wrong_fallback_clip(
    native_tray, native_bus, tmp_path, qtbot
):
    tray, server = native_tray, native_bus.server
    first = clip(tmp_path, "first")
    tray.app.show_alert(first)
    qtbot.waitUntil(lambda: len(server.calls) == 1)
    server.call("fail", True)
    tray.app.show_alert(clip(tmp_path, "fallback"))
    qtbot.waitUntil(lambda: len(tray.messages) == 1)
    tray.app.icon.messageClicked.emit()
    server.call("click", START_ID, "default")
    qtbot.waitUntil(lambda: tray.opened == [first["clip_path"]])
    assert not tray.launched

    server.call("close", START_ID, 2)
    # The call returns once the service has emitted NotificationClosed. The
    # client receives it on its own thread later; until then the notification
    # may still be visible, so a fallback must keep ignoring Qt clicks.
    notifications = tray.app._native_notifications
    qtbot.waitUntil(lambda: not notifications._alerts)
    fallback = clip(tmp_path, "after-close")
    tray.app.show_alert(fallback)
    qtbot.waitUntil(lambda: len(tray.messages) == 2)
    tray.app.icon.messageClicked.emit()
    assert tray.opened == [first["clip_path"], fallback["clip_path"]]

    # A replacement service that cannot dispatch actions can use Qt clicks.
    assert server.call("unregister")
    replacement = native_bus.register()
    replacement.call("capabilities", [])
    fallback = clip(tmp_path, "replacement")
    tray.app.show_alert(fallback)
    qtbot.waitUntil(lambda: len(tray.messages) == 3)
    tray.app.icon.messageClicked.emit()
    assert tray.opened == [
        first["clip_path"],
        str(tmp_path / "after-close.mp4"),
        fallback["clip_path"],
    ]


def test_native_service_warning_opens_app(native_tray, native_bus, tmp_path, qtbot):
    tray, server = native_tray, native_bus.server
    alert = clip(tmp_path, "first")
    tray.app.show_alert(alert)
    tray.app._on_action_done("start", False)
    qtbot.waitUntil(lambda: len(server.calls) == 2)
    assert server.calls[1][2] == "dialog-warning"
    server.call("click", START_ID + 1, "default")
    qtbot.waitUntil(lambda: tray.launched == [True])
    server.call("click", START_ID, "default")
    qtbot.waitUntil(lambda: tray.opened == [alert["clip_path"]])


if __name__ == "__main__":
    _serve_notifications()
