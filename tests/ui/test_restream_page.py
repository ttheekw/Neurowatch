"""The Restreaming page: settings, stream addresses, Copy and live status.

The recorder is a small in-memory stand-in (``FakeRecorder``) answering
``restream.get|update|status`` the way the recorder does; its own checks are
tested in Rust (``crates/nw-backend/src/ipc/restream_handler.rs``).
"""

from __future__ import annotations

import copy
import threading
from collections.abc import Callable, Iterator
from typing import Any, ClassVar

import pytest
from PySide6.QtCore import QEvent, Qt
from PySide6.QtGui import QGuiApplication
from PySide6.QtTest import QTest
from PySide6.QtWidgets import QApplication, QLineEdit

from neurowatch.ipc.sync_client import BackendOfflineError, IpcError
from neurowatch.models.restream import KEPT_SECRET, VIEW_KEYS, VIEW_LABELS
from neurowatch.widgets import restream_page
from neurowatch.widgets.restream_page import RestreamPage

_LAN = "192.168.1.20"


def _views(clients: dict[str, int] | None = None, encoder: str | None = None) -> list[dict]:
    counts = clients or {}
    return [
        {
            "path": f"/views/{key}",
            "kind": "view",
            "name": VIEW_LABELS[key],
            "camera_id": None,
            "clients": counts.get(key, 0),
            "encoder": encoder if counts.get(key) else None,
        }
        for key in VIEW_KEYS
    ]


class FakeRecorder:
    """``restream.*`` kept in memory, with two cameras (one with a sub stream)."""

    def __init__(self) -> None:
        self.config: dict[str, Any] = {
            "enabled": False,
            "bind_address": "0.0.0.0",
            "port": 8554,
            "advertise_host": None,
            "access": {"require_login": False, "username": "", "password": ""},
            "composite": {
                "width": 1280,
                "height": 720,
                "fps": 10,
                "codec": "auto",
                "inactivity_secs": 30,
                "excluded_cameras": [],
            },
        }
        self.formats = ["auto", "h264", "vp8"]
        self.status: dict[str, Any] = {
            "state": "off",
            "detail": None,
            "bind": None,
            "host": _LAN,
            "port": 8554,
            "total_clients": 0,
            "streams": _views(),
        }
        self.calls: list[tuple[str, dict[str, Any]]] = []
        self.fail: dict[str, Exception] = {}
        # Set: restream.status waits for it (a slow recorder).
        self.hold: threading.Event | None = None

    def methods(self) -> list[str]:
        return [method for method, _ in self.calls]

    def __call__(self, method: str, params: dict[str, Any], timeout: float) -> dict[str, Any]:
        self.calls.append((method, copy.deepcopy(params)))
        failure = self.fail.get(method)
        if failure is not None:
            raise failure
        if method == "restream.status":
            if self.hold is not None:
                self.hold.wait(5)
            return copy.deepcopy(self.status)
        if method == "restream.update":
            saved = copy.deepcopy(params["config"])
            if saved["access"]["password"] not in ("", KEPT_SECRET):
                saved["access"]["password"] = KEPT_SECRET
            self.config = saved
            port = saved["port"]
            self.status = {
                **self.status,
                "state": "running" if saved["enabled"] else "off",
                "bind": f"0.0.0.0:{port}" if saved["enabled"] else None,
                "port": port,
            }
        return self._get()

    def _get(self) -> dict[str, Any]:
        host = self.config.get("advertise_host") or _LAN
        base = f"rtsp://{host}:{self.config['port']}"
        return {
            "config": copy.deepcopy(self.config),
            "video_formats": list(self.formats),
            "urls": {
                "views": [
                    {
                        "key": key,
                        "label": VIEW_LABELS[key],
                        "path": f"/views/{key}",
                        "url": f"{base}/views/{key}",
                    }
                    for key in VIEW_KEYS
                ],
                "cameras": [
                    {
                        "camera_id": "cam-1",
                        "name": "Front Door",
                        "slug": "front-door",
                        "main": f"{base}/cameras/front-door",
                        "sub": f"{base}/cameras/front-door/sub",
                    },
                    {
                        "camera_id": "cam-2",
                        "name": "Yard",
                        "slug": "yard",
                        "main": f"{base}/cameras/yard",
                        "sub": None,
                    },
                ],
            },
            "lan_address": _LAN,
            "status": copy.deepcopy(self.status),
        }


@pytest.fixture
def recorder() -> FakeRecorder:
    return FakeRecorder()


@pytest.fixture
def make_page(qtbot) -> Iterator[Callable[..., RestreamPage]]:
    pages: list[RestreamPage] = []

    def make(recorder: FakeRecorder, *, admin: bool = True) -> RestreamPage:
        page = RestreamPage(rpc=recorder, can_edit=lambda: admin)
        # Tests read the status themselves (``_poll_status``), never on a timer.
        page._timer.setInterval(600_000)
        qtbot.addWidget(page)
        page.resize(900, 700)
        page.show()
        pages.append(page)
        return page

    yield make
    for page in pages:
        page.shutdown()
    # Every background read has ended before the next test.
    qtbot.waitUntil(lambda: not restream_page._LIVE_WORKERS, timeout=6000)


def _open(qtbot, page: RestreamPage) -> RestreamPage:
    page.activate()
    qtbot.waitUntil(lambda: len(page.url_rows) == 6 and not page.busy())
    return page


def _row(page: RestreamPage, name: str) -> restream_page.UrlRow:
    return next(row for row in page.url_rows if row.name == name)


def test_nothing_is_read_until_the_page_opens(qtbot, recorder, make_page) -> None:
    page = make_page(recorder)
    QTest.qWait(50)
    assert recorder.calls == [], "building the page asks the recorder nothing"
    assert not page.polling()
    page._poll_status()
    assert recorder.calls == [], "no status read before the page is opened"
    _open(qtbot, page)
    assert recorder.methods() == ["restream.get"]
    assert page.polling(), "the status is read every few seconds while open"


def test_opening_shows_the_settings_and_every_address(qtbot, recorder, make_page) -> None:
    page = _open(qtbot, make_page(recorder))
    assert page.lan_label.text() == _LAN
    assert page.host_edit.placeholderText() == _LAN
    assert page.host_edit.text() == ""
    assert not page.enable_switch.isChecked()
    assert page.port_spin.value() == 8554
    assert page.resolution_combo.currentText() == "1280×720"
    assert page.fps_spin.value() == 10 and page.inactivity_spin.value() == 30
    items = [page.camera_list.item(i) for i in range(page.camera_list.count())]
    assert [item.text() for item in items] == ["Front Door", "Yard"]
    assert all(item.checkState() == Qt.CheckState.Checked for item in items)
    assert [row.name for row in page.url_rows] == [
        "Stitched View",
        "Motion View",
        "Smart View",
        "Front Door",
        "Front Door (sub stream)",
        "Yard",
    ]
    base = f"rtsp://{_LAN}:8554"
    assert [row.url_edit.text() for row in page.url_rows] == [
        f"{base}/views/stitched",
        f"{base}/views/motion",
        f"{base}/views/smart",
        f"{base}/cameras/front-door",
        f"{base}/cameras/front-door/sub",
        f"{base}/cameras/yard",
    ]
    assert all(row.url_edit.isReadOnly() for row in page.url_rows)
    smart = _row(page, "Smart View")
    assert smart.hint_label.text() == "every camera, with activity zoomed in"
    assert smart.copy_button.accessibleName() == "Copy the Smart View address"
    assert page.status_label.text().startswith("Off.")
    assert page.access_warning.isVisible(), "warned before switching on"
    assert page.save_button.isEnabled()


def test_copy_puts_the_exact_address_on_the_clipboard(qtbot, recorder, make_page) -> None:
    page = _open(qtbot, make_page(recorder))
    row = _row(page, "Front Door (sub stream)")
    row.copy_button.click()
    assert QGuiApplication.clipboard().text() == f"rtsp://{_LAN}:8554/cameras/front-door/sub"
    assert row.copy_button.text() == "Copied"
    qtbot.waitUntil(lambda: row.copy_button.text() == "Copy", timeout=3000)
    _row(page, "Motion View").copy_button.click()
    assert QGuiApplication.clipboard().text() == f"rtsp://{_LAN}:8554/views/motion"


def test_save_sends_the_edited_settings_and_keeps_the_password(qtbot, recorder, make_page) -> None:
    recorder.config["access"] = {"require_login": True, "username": "tv", "password": KEPT_SECRET}
    page = _open(qtbot, make_page(recorder))
    assert page.password_edit.text() == KEPT_SECRET
    assert page.password_edit.echoMode() == QLineEdit.EchoMode.Password
    page.enable_switch.setChecked(True)
    page.host_edit.setText("nvr.local")
    page.port_spin.setValue(9554)
    page.resolution_combo.setCurrentIndex(2)
    page.fps_spin.setValue(15)
    page.inactivity_spin.setValue(60)
    page.camera_list.item(1).setCheckState(Qt.CheckState.Unchecked)
    page.save_button.click()
    qtbot.waitUntil(lambda: recorder.methods()[-1] == "restream.update" and not page.busy())

    sent = recorder.calls[-1][1]["config"]
    assert sent["enabled"] is True
    assert sent["port"] == 9554 and sent["advertise_host"] == "nvr.local"
    assert sent["access"] == {"require_login": True, "username": "tv", "password": KEPT_SECRET}
    assert sent["composite"] == {
        "codec": "auto",
        "width": 1920,
        "height": 1080,
        "fps": 15,
        "inactivity_secs": 60,
        "excluded_cameras": ["cam-2"],
    }
    assert page.error_label.text() == ""
    assert page.url_rows[0].url_edit.text() == "rtsp://nvr.local:9554/views/stitched"
    assert page.status_label.text() == "Running on 0.0.0.0:9554 · no clients"
    assert page.camera_list.item(1).checkState() == Qt.CheckState.Unchecked


def test_a_new_password_is_sent_once_then_shown_masked(qtbot, recorder, make_page) -> None:
    page = _open(qtbot, make_page(recorder))
    assert not page.username_edit.isEnabled(), "the login fields follow the switch"
    page.login_check.setChecked(True)
    assert page.username_edit.isEnabled() and page.password_edit.isEnabled()
    page.username_edit.setText("tv")
    page.password_edit.setText("s3cret")
    page.save_button.click()
    qtbot.waitUntil(lambda: recorder.methods()[-1] == "restream.update" and not page.busy())
    assert recorder.calls[-1][1]["config"]["access"]["password"] == "s3cret"
    assert page.password_edit.text() == KEPT_SECRET, "the saved password is never shown"


def test_the_open_network_warning_follows_the_switches(qtbot, recorder, make_page) -> None:
    page = _open(qtbot, make_page(recorder))
    assert page.access_warning.isVisible()
    assert "will be able to watch" in page.access_warning.text()
    above = page.access_warning.mapTo(page, page.access_warning.rect().topLeft()).y()
    switch = page.enable_switch.mapTo(page, page.enable_switch.rect().topLeft()).y()
    assert above < switch, "read before the switch"
    page.enable_switch.setChecked(True)
    assert "Anyone on your network can watch" in page.access_warning.text()
    page.login_check.setChecked(True)
    assert not page.access_warning.isVisible()


def test_a_problem_is_shown_without_calling_the_recorder(qtbot, recorder, make_page) -> None:
    recorder.config["access"] = {"require_login": True, "username": "tv", "password": KEPT_SECRET}
    page = _open(qtbot, make_page(recorder))
    calls = len(recorder.calls)
    page.username_edit.setText("kitchen")
    page.save_button.click()
    assert "password again" in page.error_label.text()
    page.username_edit.setText("")
    page.save_button.click()
    assert "user name" in page.error_label.text()
    page.username_edit.setText("tv")
    page.host_edit.setText("rtsp://nvr")
    page.save_button.click()
    assert "advertised host" in page.error_label.text()
    assert len(recorder.calls) == calls


def test_status_reads_update_the_client_counts(qtbot, recorder, make_page) -> None:
    page = _open(qtbot, make_page(recorder))
    recorder.status = {
        "state": "running",
        "detail": None,
        "bind": "0.0.0.0:8554",
        "host": _LAN,
        "port": 8554,
        "total_clients": 3,
        "streams": [
            *_views({"stitched": 2}, encoder="VA-API"),
            {
                "path": "/cameras/front-door",
                "kind": "camera",
                "name": "Front Door",
                "camera_id": "cam-1",
                "clients": 1,
                "encoder": None,
            },
        ],
    }
    page._poll_status()
    qtbot.waitUntil(lambda: _row(page, "Stitched View").clients_label.text() == "2 clients")
    assert recorder.methods()[-1] == "restream.status"
    assert _row(page, "Front Door").clients_label.text() == "1 client"
    assert _row(page, "Yard").clients_label.text() == "no clients"
    assert _row(page, "Motion View").clients_label.text() == "no clients"
    assert page.clients_label.text() == "Players now: 3 clients"
    assert "Stitched View: VA-API" in page.encoder_label.text()
    assert page.status_label.text() == "Running on 0.0.0.0:8554 · 3 clients"


def test_status_reads_never_overlap(qtbot, recorder, make_page) -> None:
    page = _open(qtbot, make_page(recorder))
    recorder.hold = threading.Event()
    try:
        for _ in range(3):
            page._poll_status()
        qtbot.waitUntil(lambda: recorder.methods().count("restream.status") == 1)
        QTest.qWait(50)
        page._poll_status()
        assert recorder.methods().count("restream.status") == 1, "one read at a time"
        assert page.busy()
    finally:
        recorder.hold.set()
    qtbot.waitUntil(lambda: not page.busy())
    recorder.hold = None
    page._poll_status()
    qtbot.waitUntil(lambda: recorder.methods().count("restream.status") == 2)


def test_leaving_the_page_stops_the_status_reads(qtbot, recorder, make_page) -> None:
    page = _open(qtbot, make_page(recorder))
    assert page.polling()
    page.stop()
    assert not page.polling()
    calls = len(recorder.calls)
    page._poll_status()
    assert len(recorder.calls) == calls, "no read once the page is left"
    page.activate()
    assert page.polling()
    qtbot.waitUntil(lambda: not page.busy())
    page.hide()
    calls = len(recorder.calls)
    page._poll_status()
    assert len(recorder.calls) == calls, "no read while the page is hidden"
    page.shutdown()
    assert not page.polling()
    page.activate()
    assert not page.polling() and len(recorder.calls) == calls, "closed for good"


def test_shutdown_lets_go_of_a_running_read(qtbot, recorder, make_page) -> None:
    page = _open(qtbot, make_page(recorder))
    text = page.status_label.text()
    recorder.status = {**recorder.status, "state": "error", "detail": "Port 8554 is in use"}
    recorder.hold = threading.Event()
    page._poll_status()
    qtbot.waitUntil(lambda: recorder.methods().count("restream.status") == 1)
    page.shutdown()
    assert not page.busy()
    recorder.hold.set()
    qtbot.waitUntil(lambda: not restream_page._LIVE_WORKERS, timeout=6000)
    QTest.qWait(20)
    assert page.status_label.text() == text, "an answer after closing is not shown"


def test_a_viewer_sees_read_only_settings_and_can_copy(qtbot, recorder, make_page) -> None:
    page = _open(qtbot, make_page(recorder, admin=False))
    for widget in (
        page.enable_switch,
        page.host_edit,
        page.port_spin,
        page.login_check,
        page.username_edit,
        page.password_edit,
        page.resolution_combo,
        page.fps_spin,
        page.inactivity_spin,
        page.camera_list,
    ):
        assert not widget.isEnabled(), widget
    assert page.save_button.isHidden()
    assert not page.read_only_label.isHidden()
    row = _row(page, "Yard")
    assert row.copy_button.isEnabled()
    row.copy_button.click()
    assert QGuiApplication.clipboard().text() == f"rtsp://{_LAN}:8554/cameras/yard"
    page._on_save()
    assert "restream.update" not in recorder.methods()


def test_a_recorder_that_cannot_be_reached_is_reported_then_retried(
    qtbot, recorder, make_page
) -> None:
    recorder.fail["restream.get"] = BackendOfflineError("The recorder is not running")
    page = make_page(recorder)
    page.activate()
    qtbot.waitUntil(lambda: "not running" in page.error_label.text())
    assert page.status_label.text() == "Could not reach the recorder."
    assert not page.save_button.isEnabled()
    assert page.url_rows == []
    del recorder.fail["restream.get"]
    page._poll_status()  # the next tick reads the settings again
    qtbot.waitUntil(lambda: len(page.url_rows) == 6 and not page.busy())
    assert page.error_label.text() == ""
    assert page.save_button.isEnabled()


def test_a_refused_save_says_why_and_keeps_the_edits(qtbot, recorder, make_page) -> None:
    page = _open(qtbot, make_page(recorder))
    recorder.fail["restream.update"] = IpcError(-32602, "Port 9554 is reserved")
    page.port_spin.setValue(9554)
    page.save_button.click()
    qtbot.waitUntil(lambda: page.error_label.text().startswith("Not saved"))
    assert "Port 9554 is reserved" in page.error_label.text()
    assert page.port_spin.value() == 9554, "the edits stay to correct them"
    assert page.save_button.isEnabled()


def test_another_account_signing_in_forgets_what_was_shown(qtbot, recorder, make_page) -> None:
    recorder.config["access"] = {"require_login": True, "username": "tv", "password": KEPT_SECRET}
    page = _open(qtbot, make_page(recorder))
    page.stop()
    page.apply_role()
    assert page.url_rows == [] and page.camera_list.count() == 0
    assert page.username_edit.text() == "" and page.password_edit.text() == ""
    assert not page.save_button.isEnabled()
    calls = len(recorder.calls)
    QTest.qWait(20)
    assert len(recorder.calls) == calls, "read again only when the page opens"
    _open(qtbot, page)
    assert page.username_edit.text() == "tv"


def test_a_failed_status_read_is_shown_and_cleared_by_the_next(qtbot, recorder, make_page) -> None:
    page = _open(qtbot, make_page(recorder))
    recorder.fail["restream.status"] = IpcError(-32603, "busy")
    page._poll_status()
    qtbot.waitUntil(lambda: "restreaming status" in page.error_label.text())
    assert not page.busy()
    del recorder.fail["restream.status"]
    page._poll_status()
    qtbot.waitUntil(lambda: page.error_label.text() == "" and not page.busy())


# -- the window ------------------------------------------------------------


class _WindowClient:
    _endpoint = "unix:/nonexistent/test-restreaming.sock"
    calls: ClassVar[list[tuple[str, object]]] = []
    recorder: ClassVar[FakeRecorder] = FakeRecorder()

    def __init__(self, endpoint: str | None = None) -> None:
        pass

    def is_online(self) -> bool:
        return True

    def call(self, method, params=None, timeout=None, **_kwargs):
        _WindowClient.calls.append((method, params))
        if method.startswith("restream."):
            return _WindowClient.recorder(method, params or {}, timeout or 5.0)
        if method == "config.get":
            return {
                "version": 3,
                "site_name": "Test Site",
                "wall": {"rows": 2, "cols": 2, "auto_fit": True, "page_interval_sec": 0},
                "ui": {"theme": "dark", "fullscreen": False},
            }
        if method == "camera.list":
            return []
        if method == "floor_plans.list":
            return {"plans": []}
        if method == "camera.status_all":
            return {}
        return {"ok": True}


def _restream_calls() -> list[str]:
    return [method for method, _ in _WindowClient.calls if method.startswith("restream.")]


@pytest.fixture
def win(monkeypatch, qtbot) -> Iterator[Any]:
    from neurowatch.main import MainWindow

    _WindowClient.calls = []
    _WindowClient.recorder = FakeRecorder()
    monkeypatch.setattr("neurowatch.main.SyncIpcClient", _WindowClient)
    monkeypatch.setattr("neurowatch.widgets.restream_page.SyncIpcClient", _WindowClient)
    monkeypatch.setattr("neurowatch.dialogs.floor_plan_dialog.SyncIpcClient", _WindowClient)
    monkeypatch.setattr("neurowatch.ipc.frame_reader.SHM_PREFIX", "/nonexistent/nw-test-")
    window = MainWindow()
    qtbot.addWidget(window)
    yield window
    window.close()
    window.deleteLater()
    QApplication.sendPostedEvents(None, QEvent.Type.DeferredDelete)
    qtbot.waitUntil(lambda: not restream_page._LIVE_WORKERS, timeout=6000)


def test_the_menu_entry_shows_the_page_and_leaving_it_stops_it(win, qtbot, monkeypatch) -> None:
    page = win._restream_page
    assert win._content_stack.indexOf(page) == 6
    QTest.qWait(50)
    assert _restream_calls() == [], "the window asks nothing about restreaming at start"
    assert not page.polling()
    stops: list[bool] = []
    stop = page.stop

    def counted_stop() -> None:
        stops.append(True)
        stop()

    monkeypatch.setattr(page, "stop", counted_stop)

    menu = win._title_bar._build_file_menu()
    next(a for a in menu.actions() if a.text() == "Restreaming").trigger()
    menu.deleteLater()
    assert win._content_stack.currentWidget() is page
    assert win._toolbar.isHidden()
    assert page.polling(), "status reads run while the page is open"
    qtbot.waitUntil(lambda: len(page.url_rows) == 6 and not page.busy())
    assert _restream_calls() == ["restream.get"]
    assert stops == [], "opening the page does not stop it"

    win._title_bar.show_tab("live")
    assert stops == [True], "leaving the page stops it"
    assert not page.polling()
    assert win._content_stack.currentIndex() == 0

    win._title_bar.show_tab("restreaming")
    assert page.polling()
    win._title_bar.show_tab("floorplans")
    assert not page.polling() and len(stops) == 2
    qtbot.waitUntil(lambda: not page.busy() and not win._floor_plans_view.busy())

    win.shutdown()
    page.activate()
    assert not page.polling(), "the window closed the page for good"


def test_cameras_that_do_not_fit_the_combined_views_are_counted(qtbot, recorder, make_page) -> None:
    page = _open(qtbot, make_page(recorder))
    assert not page.left_out_label.isVisible()
    recorder.status = {**recorder.status, "cameras_left_out": 4}
    page._poll_status()
    qtbot.waitUntil(lambda: page.left_out_label.isVisible())
    assert "4 cameras are not shown" in page.left_out_label.text()


def test_an_address_that_cannot_be_played_says_why(qtbot, recorder, make_page) -> None:
    class Unavailable(FakeRecorder):
        def __call__(self, method, params, timeout):
            reply = super().__call__(method, params, timeout)
            if method == "restream.get":
                reply["urls"]["cameras"][1]["main_unavailable"] = "Not available: not recorded"
            return reply

    page = _open(qtbot, make_page(Unavailable()))
    row = _row(page, "Yard")
    assert row.hint_label.text() == "Not available: not recorded"
    assert not row.copy_button.isEnabled() and not row.url_edit.isEnabled()
    assert _row(page, "Front Door").copy_button.isEnabled()


class ManyCameras(FakeRecorder):
    def __call__(self, method, params, timeout):
        reply = super().__call__(method, params, timeout)
        if method != "restream.status":
            base = f"rtsp://{_LAN}:8554/cameras"
            reply["urls"]["cameras"] = [
                {
                    "camera_id": f"cam-{i}",
                    "name": f"Camera {i:03}",
                    "slug": f"camera-{i:03}",
                    "main": f"{base}/camera-{i:03}",
                    "sub": f"{base}/camera-{i:03}/sub",
                }
                for i in range(256)
            ]
        return reply


def test_hundreds_of_cameras_are_paged_and_found_by_name(qtbot, make_page) -> None:
    page = make_page(ManyCameras())
    page.activate()
    qtbot.waitUntil(lambda: len(page.url_rows) == 33 and not page.busy())
    assert len(page.url_rows) == 3 + 2 * 15, "the views, and one page of cameras"
    assert page.page_label.text() == "Cameras 1 to 15 of 256"
    assert not page.previous_button.isEnabled()
    page.next_button.click()
    assert page.url_rows[3].name == "Camera 015"
    page.url_search.setText("camera 200")
    qtbot.waitUntil(lambda: len(page.url_rows) == 5, timeout=3000)
    assert [row.name for row in page.url_rows[3:]] == ["Camera 200", "Camera 200 (sub stream)"]
    assert not page.next_button.isEnabled()
    page.url_search.setText("nothing like it")
    qtbot.waitUntil(lambda: len(page.url_rows) == 3, timeout=3000)
    assert "No camera" in page.page_label.text()


def test_many_cameras_are_ticked_together(qtbot, make_page) -> None:
    page = make_page(ManyCameras())
    page.activate()
    qtbot.waitUntil(lambda: len(page.url_rows) == 33 and not page.busy())
    assert page.picked_label.text() == "256 of 256 ticked"
    page.untick_button.click()
    page.pick_search.setText("camera 01")
    page.tick_button.click()
    assert page.picked_label.text() == "10 of 256 ticked"
    assert len(page.settings().excluded_cameras) == 246, "cameras the search hides keep theirs"


def test_a_few_cameras_need_no_search_or_pages(qtbot, recorder, make_page) -> None:
    page = _open(qtbot, make_page(recorder))
    for widget in (page.url_search, page._pager, page._pick_tools):
        assert widget.isHidden()


def test_changes_not_saved_are_said_until_saved(qtbot, recorder, make_page) -> None:
    page = _open(qtbot, make_page(recorder))
    assert page.unsaved_label.isHidden()
    assert page.urls_off_label.isVisible(), "the addresses do not work while it is off"
    assert not _row(page, "Yard").url_edit.isEnabled()
    page.enable_switch.click()
    assert page.unsaved_label.isVisible()
    page.enable_switch.click()
    assert page.unsaved_label.isHidden(), "put back: nothing to save"
    page.enable_switch.click()
    page.save_button.click()
    qtbot.waitUntil(lambda: page.unsaved_label.isHidden(), timeout=3000)
    assert page.urls_off_label.isHidden()
    assert _row(page, "Yard").url_edit.isEnabled()


def test_the_video_format_is_chosen_from_what_this_computer_encodes(
    qtbot, recorder, make_page
) -> None:
    page = _open(qtbot, make_page(recorder))
    combo = page.format_combo
    assert combo.currentData() == "auto"
    usable = [combo.model().item(i).isEnabled() for i in range(combo.count())]
    assert usable == [True, True, False, True], "no H.265 encoder here"
    assert "no encoder for H.265" in page.format_hint.text()
    combo.setCurrentIndex(combo.findData("vp8"))
    assert page.unsaved_label.isVisible() and "CPU" in page.format_hint.text()
    page.save_button.click()
    qtbot.waitUntil(lambda: page.unsaved_label.isHidden(), timeout=3000)
    assert recorder.config["composite"]["codec"] == "vp8"


def test_an_older_recorder_has_no_video_format(qtbot, recorder, make_page) -> None:
    del recorder.config["composite"]["codec"]
    page = _open(qtbot, make_page(recorder))
    assert page.format_combo.isHidden() and page.format_hint.isHidden()
    assert "codec" not in page.settings().to_json()["composite"]


def test_a_view_nothing_can_encode_says_why(qtbot, recorder, make_page) -> None:
    recorder.status["streams"][0]["problem"] = "No H.265 hardware encoder works on this computer"
    page = _open(qtbot, make_page(recorder))
    assert page.view_problem_label.isVisible()
    assert page.view_problem_label.text().startswith("No H.265 hardware encoder")
