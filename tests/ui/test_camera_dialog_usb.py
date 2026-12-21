"""Add Camera's Stream URLs mode: choosing a USB camera plugged into this computer."""

from __future__ import annotations

import pytest
from PySide6.QtCore import Qt
from PySide6.QtTest import QTest
from PySide6.QtWidgets import QMenu

from neurowatch.dialogs import camera_dialog
from neurowatch.ipc.sync_client import BackendOfflineError, IpcError
from neurowatch.models.camera import CameraConfig

ENDPOINT = "unix:/tmp/neurowatch-usb-test.sock"
WINDOWS_PATH = (
    r"\\?\usb#vid_046d&pid_0825&mi_00#6&1a2b3c4d&0&0000"
    r"#{e5323777-f976-4f5b-9b55-b94699c46e44}\global"
)
WINDOWS_ADDRESS = "mfvideo:" + WINDOWS_PATH


class FakeBackend:
    """``camera.local_devices`` answers with ``answer`` (or raises it)."""

    def __init__(self, answer: object) -> None:
        self.answer = answer
        self.calls: list[str] = []

    def client(self, endpoint: str | None = None) -> FakeBackend.Client:
        return FakeBackend.Client(self)

    class Client:
        def __init__(self, backend: FakeBackend) -> None:
            self.backend = backend

        def call(self, method: str, params: dict | None = None) -> object:
            self.backend.calls.append(method)
            if method != "camera.local_devices":
                return {}
            if isinstance(self.backend.answer, Exception):
                raise self.backend.answer
            return self.backend.answer


def _devices(*devices: dict) -> dict:
    return {"devices": list(devices)}


DESK = {"name": "Desk Webcam", "url": WINDOWS_ADDRESS, "api": "mediafoundation", "camera_id": None}
BENCH = {"name": "Bench", "url": "/dev/video0", "api": "v4l2", "camera_id": "cam-bench"}


@pytest.fixture
def online(monkeypatch, _no_camera_settings_network) -> None:
    """Backend calls reach the fake client (the shared fixture keeps them offline)."""
    monkeypatch.setattr(camera_dialog, "_RpcWorker", _no_camera_settings_network)


def _open_menu(qtbot, monkeypatch, answer: object, camera: CameraConfig | None = None):
    backend = FakeBackend(answer)
    monkeypatch.setattr(camera_dialog, "SyncIpcClient", backend.client)
    dlg = camera_dialog.AddEditCameraDialog(camera=camera, ipc_endpoint=ENDPOINT)
    qtbot.addWidget(dlg)
    dlg._show_camera_tab("urls")
    dlg._usb_btn.click()
    qtbot.waitUntil(lambda: dlg._usb_menu is not None, timeout=5000)
    assert "camera.local_devices" in backend.calls
    menu = dlg._usb_menu
    entries = [(action.text(), action.isEnabled()) for action in menu.actions()]
    return dlg, menu, entries


@pytest.mark.parametrize(
    ("url", "local"),
    [
        ("/dev/video0", True),
        (" /dev/video2 ", True),
        ("/dev/video-x", True),
        (WINDOWS_ADDRESS, True),
        ("rtsp://cam/stream", False),
        ("http://cam/mjpeg", False),
        (r"C:\clips\a.mp4", False),
        ("/tmp/clip.mp4", False),
        ("mfvideo", False),
        ("MFVIDEO:" + WINDOWS_PATH, False),
        ("", False),
    ],
)
def test_usb_camera_addresses_are_local_devices(url: str, local: bool) -> None:
    assert camera_dialog._is_local_device(url) is local


def test_the_usb_button_sits_beside_the_main_url(qtbot) -> None:
    dlg = camera_dialog.AddEditCameraDialog()
    qtbot.addWidget(dlg)
    dlg._show_camera_tab("urls")
    assert dlg._usb_btn.text() == "USB camera…"
    assert dlg._usb_btn.parentWidget() is dlg._a_url.parentWidget()


def test_the_menu_lists_each_camera_and_those_already_added_cannot_be_chosen(
    qtbot, monkeypatch, online
) -> None:
    dlg, menu, entries = _open_menu(qtbot, monkeypatch, _devices(DESK, BENCH))
    assert entries == [("Desk Webcam", True), ("Bench (already added)", False)]
    assert dlg._usb_btn.isEnabled(), "the button works again once the answer came"
    menu.close()


def test_choosing_a_usb_camera_fills_its_address_and_takes_no_login(
    qtbot, monkeypatch, online
) -> None:
    dlg, menu, _ = _open_menu(qtbot, monkeypatch, _devices(DESK))
    dlg._user.setText("admin")
    dlg._pass.setText("secret")
    dlg._a_sub_url.setText("rtsp://cam/sub")
    dlg._a_protocol.setCurrentText("RTSP")
    menu.actions()[0].trigger()
    menu.close()

    assert dlg._a_url.text() == WINDOWS_ADDRESS
    assert dlg._a_sub_url.text() == ""
    assert dlg._a_protocol.currentText() == "Auto"
    assert dlg._name.text() == "Desk Webcam"
    assert not dlg._user.isEnabled()
    assert not dlg._pass.isEnabled()
    cfg = dlg.get_config()
    assert cfg.url == WINDOWS_ADDRESS
    assert cfg.username == ""
    assert not cfg.password_b64


def test_a_name_already_typed_is_kept(qtbot, monkeypatch, online) -> None:
    dlg, menu, _ = _open_menu(qtbot, monkeypatch, _devices(DESK))
    dlg._name.setText("Reception")
    menu.actions()[0].trigger()
    menu.close()
    assert dlg._name.text() == "Reception"


def test_the_camera_being_edited_can_choose_its_own_device(qtbot, monkeypatch, online) -> None:
    camera = CameraConfig(id="cam-bench", name="Bench", url="/dev/video0")
    _, menu, entries = _open_menu(qtbot, monkeypatch, _devices(BENCH), camera=camera)
    assert entries == [("Bench", True)]
    menu.close()


def test_no_usb_camera_found_says_so(qtbot, monkeypatch, online) -> None:
    _, menu, entries = _open_menu(qtbot, monkeypatch, _devices())
    assert entries == [("No USB cameras found", False)]
    menu.close()


@pytest.mark.parametrize(
    ("error", "shown"),
    [
        (IpcError(-32603, "Looking for USB cameras took too long"), "took too long"),
        (BackendOfflineError("down"), "offline"),
    ],
)
def test_a_failed_search_shows_why(
    qtbot, monkeypatch, online, error: Exception, shown: str
) -> None:
    _, menu, entries = _open_menu(qtbot, monkeypatch, error)
    assert len(entries) == 1
    text, enabled = entries[0]
    assert shown in text and not enabled
    menu.close()


def _network_camera() -> CameraConfig:
    """A network camera with three streams, a login and a network identity."""
    return CameraConfig.from_dict(
        {
            "id": "cam-gate",
            "name": "Gate",
            "url": "rtsp://10.0.0.5/main",
            "sub_url": "rtsp://10.0.0.5/sub",
            "username": "admin",
            "has_password": True,
            "streams": [
                {"id": "1", "url": "rtsp://10.0.0.5/main", "name": "Main"},
                {"id": "2", "url": "rtsp://10.0.0.5/sub", "name": "Sub"},
                {"id": "3", "url": "rtsp://10.0.0.5/third", "name": "Third"},
            ],
            "discovery": {"endpoint_reference": "urn:uuid:gate", "source": "p1"},
            "onvif": {"device_url": "http://10.0.0.5/onvif/device_service"},
        }
    )


def _choose(menu: QMenu) -> None:
    """Choose the first camera as a user does: the menu hides, then the choice runs."""
    menu.setActiveAction(menu.actions()[0])
    QTest.keyClick(menu, Qt.Key.Key_Return)


def test_a_network_camera_switched_to_usb_keeps_only_the_usb_stream(
    qtbot, monkeypatch, online
) -> None:
    dlg, menu, _ = _open_menu(qtbot, monkeypatch, _devices(DESK), camera=_network_camera())
    assert dlg._a_more_streams.toPlainText(), "the edit opens with the third stream"
    _choose(menu)

    assert dlg._a_url.text() == WINDOWS_ADDRESS
    assert dlg._a_more_streams.toPlainText() == ""
    cfg = dlg.get_config()
    assert cfg.url == WINDOWS_ADDRESS
    assert cfg.sub_url == ""
    assert [s.url for s in cfg.streams] == [WINDOWS_ADDRESS]
    assert cfg.discovery is None, "a network search must not find it as already added"
    assert (cfg.username, cfg.password_b64) == ("", "")
    assert cfg.onvif is None


def test_streams_loaded_over_onvif_go_when_a_usb_camera_is_chosen(
    qtbot, monkeypatch, online
) -> None:
    backend = FakeBackend(_devices(DESK))
    monkeypatch.setattr(camera_dialog, "SyncIpcClient", backend.client)
    dlg = camera_dialog.AddEditCameraDialog(camera=_network_camera(), ipc_endpoint=ENDPOINT)
    qtbot.addWidget(dlg)
    dlg._show_camera_tab("onvif")
    dlg._a_url.clear()
    dlg._show_camera_tab("urls")  # starts from the streams found over ONVIF
    assert "rtsp://10.0.0.5/third" in dlg._a_more_streams.toPlainText()
    dlg._usb_btn.click()
    qtbot.waitUntil(lambda: dlg._usb_menu is not None, timeout=5000)
    _choose(dlg._usb_menu)

    cfg = dlg.get_config()
    assert [s.url for s in cfg.streams] == [WINDOWS_ADDRESS]
    assert cfg.discovery is None


def test_typing_the_network_address_back_keeps_its_identity(qtbot, monkeypatch, online) -> None:
    camera = _network_camera()
    dlg, menu, _ = _open_menu(qtbot, monkeypatch, _devices(DESK), camera=camera)
    _choose(menu)
    dlg._a_url.setText("rtsp://10.0.0.5/main")
    assert dlg.get_config().discovery == camera.discovery


def test_repeated_clicks_leave_at_most_one_menu(qtbot, monkeypatch, online) -> None:
    dlg, menu, _ = _open_menu(qtbot, monkeypatch, _devices(DESK))
    menu.close()
    for _ in range(4):
        dlg._usb_menu = None
        dlg._usb_btn.click()
        qtbot.waitUntil(lambda: dlg._usb_menu is not None, timeout=5000)
        dlg._usb_menu.close()
    qtbot.waitUntil(lambda: len(dlg._usb_btn.findChildren(QMenu)) == 0, timeout=5000)

    # A menu still works after the earlier ones went: its choice is made.
    dlg._usb_btn.click()
    qtbot.waitUntil(lambda: len(dlg._usb_btn.findChildren(QMenu)) == 1, timeout=5000)
    _choose(dlg._usb_btn.findChildren(QMenu)[0])
    assert dlg._a_url.text() == WINDOWS_ADDRESS
    qtbot.waitUntil(lambda: len(dlg._usb_btn.findChildren(QMenu)) == 0, timeout=5000)


# The USB Camera tab: a camera is picked from a list, with its picture.


def _open_tab(qtbot, monkeypatch, answer: object):
    backend = FakeBackend(answer)
    monkeypatch.setattr(camera_dialog, "SyncIpcClient", backend.client)
    tested: list[str] = []
    monkeypatch.setattr(
        camera_dialog.AddEditCameraDialog,
        "_on_test",
        lambda self: tested.append(self._main_url()),
    )
    dlg = camera_dialog.AddEditCameraDialog(ipc_endpoint=ENDPOINT)
    qtbot.addWidget(dlg)
    dlg.show()
    assert "camera.local_devices" not in backend.calls, "asked for only when wanted"
    dlg._add_usb_btn.click()
    assert dlg._tabs.tabText(dlg._tabs.currentIndex()) == "USB Camera"
    qtbot.waitUntil(lambda: dlg._usb_list_worker is None, timeout=5000)
    return dlg, backend, tested


def test_a_usb_camera_is_added_from_the_first_screen(qtbot, monkeypatch, online) -> None:
    dlg, _, tested = _open_tab(qtbot, monkeypatch, _devices(DESK, BENCH))
    rows = [dlg._usb_list.item(i).text() for i in range(dlg._usb_list.count())]
    assert rows == ["Desk Webcam", "Bench (already added)"]
    assert not dlg._ok_btn.isEnabled(), "nothing to add until one is chosen"
    assert tested == [], "no camera is turned on before it is chosen"

    dlg._usb_list.setCurrentRow(0)
    assert tested == [WINDOWS_ADDRESS], "its picture is taken once chosen"
    assert dlg._usb_name.text() == "Desk Webcam"
    assert dlg._ok_btn.isEnabled()
    dlg._usb_name.clear()
    dlg._name_usb_camera("")
    assert not dlg._ok_btn.isEnabled(), "it needs a name"
    QTest.keyClicks(dlg._usb_name, "Reception")
    dlg._ok_btn.click()
    assert dlg.result() == camera_dialog.QDialog.DialogCode.Accepted
    cfg = dlg.get_config()
    assert (cfg.name, cfg.url, cfg.username) == ("Reception", WINDOWS_ADDRESS, "")
    assert cfg.recording.local.enabled, "it records unless unticked"


def test_unticking_record_and_another_address_typed_before(qtbot, monkeypatch, online) -> None:
    dlg, _, _ = _open_tab(qtbot, monkeypatch, _devices(DESK))
    dlg._usb_list.setCurrentRow(0)
    dlg._usb_record.click()
    dlg._usb_name.setText("Reception")
    dlg._name_usb_camera("Reception")
    # The Camera tab is tried in between; the USB tab adds what it shows.
    dlg._show_camera_tab("urls")
    dlg._a_url.setText("rtsp://192.0.2.7/main")
    dlg._show_usb_tab()
    qtbot.waitUntil(lambda: dlg._usb_list_worker is None, timeout=5000)
    dlg._ok_btn.click()
    cfg = dlg.get_config()
    assert (cfg.name, cfg.url) == ("Reception", WINDOWS_ADDRESS)
    assert not cfg.recording.local.enabled


@pytest.mark.parametrize(
    ("answer", "shown"),
    [
        (_devices(), "No USB camera found"),
        (_devices(BENCH), "already added"),
        (BackendOfflineError("offline"), "offline"),
        (IpcError(-32601, "Method not found"), "Update NeuroWatch"),
        (IpcError(-32603, "Looking for USB cameras took too long"), "took too long"),
    ],
)
def test_the_usb_tab_says_why_nothing_can_be_added(
    qtbot, monkeypatch, online, answer: object, shown: str
) -> None:
    dlg, _, tested = _open_tab(qtbot, monkeypatch, answer)
    assert shown in dlg._usb_status.text()
    assert not dlg._ok_btn.isEnabled()
    assert dlg._usb_refresh_btn.isEnabled()
    assert tested == []


def test_editing_a_camera_has_no_usb_tab(qtbot) -> None:
    dlg = camera_dialog.AddEditCameraDialog(camera=CameraConfig(name="Gate", url="rtsp://c/1"))
    qtbot.addWidget(dlg)
    assert dlg._usb_tab is None
    assert "USB Camera" not in [dlg._tabs.tabText(i) for i in range(dlg._tabs.count())]


def test_every_tab_is_in_sight_beside_the_connection_test(qtbot, monkeypatch, online) -> None:
    monkeypatch.setattr(
        camera_dialog.AddEditCameraDialog, "_available_height", lambda self: 700
    )  # a short screen: the connection test moves beside the tabs
    dlg, _, _ = _open_tab(qtbot, monkeypatch, _devices(DESK))
    assert dlg.property("columns") == 2
    bar = dlg._tabs.tabBar()
    last = bar.tabRect(bar.count() - 1)
    assert last.right() <= dlg._tabs.width()
