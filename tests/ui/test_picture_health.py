"""Camera picture health: the reply model, the panel, its window, where it
opens from (tile and camera list menus) and its settings card."""

from __future__ import annotations

import base64
import threading
from typing import Any

import pytest
from PySide6.QtCore import QBuffer, QByteArray, QIODevice
from PySide6.QtGui import QColor, QImage

from neurowatch import theme
from neurowatch.ipc import auth
from neurowatch.ipc.sync_client import IpcError
from neurowatch.models import picture_health as model
from neurowatch.models.camera import CameraConfig
from neurowatch.widgets import picture_health_panel


def _jpeg(color: str = "#336699") -> bytes:
    image = QImage(64, 36, QImage.Format.Format_RGB32)
    image.fill(QColor(color))
    data = QByteArray()
    buffer = QBuffer(data)
    buffer.open(QIODevice.OpenModeFlag.WriteOnly)
    assert image.save(buffer, "JPEG")
    buffer.close()
    return bytes(data.data())


def _b64(data: bytes) -> str:
    return base64.b64encode(data).decode("ascii")


def _entry(status: str = "ok", **fields: Any) -> dict:
    entry: dict[str, Any] = {
        "status": status,
        "enabled": True,
        "reason": "",
        "findings": [],
        "hint": None,
        "last_checked_ms": 1_700_000_000_000,
        "reference_captured_ms": 1_699_000_000_000,
        "zones_may_not_line_up": False,
    }
    entry.update(fields)
    return entry


MOVED = {
    "kind": "moved",
    "title": "Camera may have been moved",
    "detail": "The view has shifted compared with the reference picture.",
    "since_ms": 1_700_000_000_000,
    "event_id": 42,
}


# ---------------------------------------------------------------------------
# Model
# ---------------------------------------------------------------------------


def test_a_full_reply_is_read() -> None:
    jpeg = _jpeg()
    health = model.from_reply(
        _entry(
            "warning",
            findings=[MOVED],
            hint={"kind": "glare", "text": "Possible spider web", "motion_last_hour": 3},
            zones_may_not_line_up=True,
            reference_jpeg=_b64(jpeg),
            current_jpeg=_b64(jpeg),
        )
    )
    assert health is not None
    assert health.status == "warning" and health.enabled
    assert health.findings == (
        model.Finding(
            "moved",
            "Camera may have been moved",
            MOVED["detail"],
            since_ms=1_700_000_000_000,
            event_id=42,
        ),
    )
    assert health.hint == model.Hint("glare", "Possible spider web", None, 3)
    assert health.zones_may_not_line_up
    assert health.reference_jpeg == jpeg and health.current_jpeg == jpeg
    assert model.headline(health) == "Warning — camera may have been moved"


def test_a_partial_or_broken_reply_falls_back_to_defaults() -> None:
    health = model.from_reply(
        {
            "status": "ok",
            "enabled": "yes",
            "findings": [{"kind": "moved"}, "x", MOVED],
            "hint": {"kind": "glare"},
            "last_checked_ms": True,
            "zones_may_not_line_up": "true",
            "reference_jpeg": 7,
        }
    )
    assert health is not None
    assert health.enabled, "a non-bool enabled keeps the default"
    assert [f.kind for f in health.findings] == ["moved"]
    assert health.hint is None
    assert health.last_checked_ms is None
    assert not health.zones_may_not_line_up
    assert health.reference_jpeg is None
    assert model.headline(health) == "The picture looks as expected"


@pytest.mark.parametrize("reply", [None, [], "ok", {}, {"status": "broken"}, {"status": 3}])
def test_garbage_is_no_camera(reply: object) -> None:
    assert model.from_reply(reply) is None


def test_a_camera_is_found_in_a_status_reply() -> None:
    reply = {"cameras": {"c1": _entry("no_reference")}}
    assert model.camera_from_status(reply, "c1") == model.CameraPictureHealth(
        status="no_reference",
        last_checked_ms=1_700_000_000_000,
        reference_captured_ms=1_699_000_000_000,
    )
    assert model.camera_from_status(reply, "c2") is None
    assert model.camera_from_status({"cameras": []}, "c1") is None
    assert model.camera_from_status(RuntimeError("offline"), "c1") is None


def test_only_small_strict_jpeg_pictures_are_accepted() -> None:
    jpeg = _jpeg()
    assert model.decode_jpeg_b64(_b64(jpeg)) == jpeg
    assert model.decode_jpeg_b64("not base64!") is None
    assert model.decode_jpeg_b64(_b64(b"\x89PNG\r\n\x1a\n....")) is None, "wrong magic"
    assert model.decode_jpeg_b64(_b64(b"\xff\xd8")) is None, "too short"
    oversize = b"\xff\xd8" + bytes(model.MAX_JPEG_BYTES)
    assert model.decode_jpeg_b64(_b64(oversize)) is None
    assert model.decode_jpeg_b64("") is None
    assert model.decode_jpeg_b64(None) is None


def test_settings_are_read_and_clamped() -> None:
    settings = model.settings_from_reply(
        {
            "settings": {
                "enabled": False,
                "interval_minutes": 1,
                "sensitivity": "high",
                "auto_reference": False,
                "disabled_cameras": ["c1", 4],
            }
        }
    )
    assert settings == model.PictureCheckSettings(False, 5, "high", False, ("c1",))
    loose = model.settings_from_reply(
        {"settings": {"interval_minutes": 9_999, "sensitivity": "extreme"}}
    )
    assert loose == model.PictureCheckSettings(interval_minutes=240)
    assert model.settings_from_reply({"settings": "x"}) is None
    assert model.settings_from_reply(None) is None


def test_every_status_has_words_and_a_tone() -> None:
    for status in model.STATUSES:
        assert model.STATUS_TEXT[status]
        assert model.STATUS_TONE[status] in theme.STATUS_TONES
        assert model.headline(model.CameraPictureHealth(status=status))


# ---------------------------------------------------------------------------
# Panel
# ---------------------------------------------------------------------------


class FakeRecorder:
    """Answers the panel's calls in its worker thread, like a recorder."""

    def __init__(self) -> None:
        self.calls: list[tuple[str, dict]] = []
        self.entry: dict | None = _entry()
        self.settings: dict = {}
        self.error: Exception | None = None
        self.check_reply: dict = {"queued": True}
        self.gate: threading.Event | None = None
        self._lock = threading.Lock()

    def client(self, endpoint: str | None = None, **_kw: Any) -> FakeRecorder.Client:
        return FakeRecorder.Client(self)

    class Client:
        def __init__(self, recorder: FakeRecorder) -> None:
            self.recorder = recorder

        def call(self, method: str, params: dict) -> object:
            recorder = self.recorder
            if recorder.gate is not None:
                recorder.gate.wait(5)
            with recorder._lock:
                recorder.calls.append((method, dict(params)))
            if recorder.error is not None:
                raise recorder.error
            if method == "picture_health.check_now":
                return recorder.check_reply
            if method == "picture_health.status":
                cameras = {} if recorder.entry is None else {"c1": recorder.entry}
                return {"settings": recorder.settings, "cameras": cameras}
            return {"ok": True}

    def methods(self) -> list[str]:
        with self._lock:
            return [method for method, _ in self.calls]


@pytest.fixture
def recorder(monkeypatch, _no_picture_health_network) -> FakeRecorder:
    fake = FakeRecorder()
    monkeypatch.setattr(picture_health_panel, "_PictureHealthWorker", _no_picture_health_network)
    monkeypatch.setattr(picture_health_panel, "SyncIpcClient", fake.client)
    return fake


@pytest.fixture
def signed_in():
    """Signs in as a role for a test; signed out again afterwards."""

    def sign_in(role: str) -> None:
        auth.set_session("token", {"username": "u", "role": role, "cameras": []})

    yield sign_in
    auth.set_session(None)


def _panel(qtbot, recorder: FakeRecorder) -> picture_health_panel.PictureHealthPanel:
    panel = picture_health_panel.PictureHealthPanel("unix:/tmp/nw-test.sock", "c1")
    qtbot.addWidget(panel)
    panel.show()  # reads the status once shown
    qtbot.waitUntil(lambda: recorder.calls != [] and panel._worker is None)
    return panel


def _read(qtbot, panel, recorder: FakeRecorder) -> None:
    before = len(recorder.calls)
    panel.refresh()
    qtbot.waitUntil(lambda: len(recorder.calls) > before and panel._worker is None)


def test_the_panel_shows_a_healthy_camera(qtbot, recorder) -> None:
    jpeg = _jpeg()
    recorder.entry = _entry(reference_jpeg=_b64(jpeg), current_jpeg=_b64(_jpeg("#996633")))
    panel = _panel(qtbot, recorder)
    assert recorder.calls[0] == ("picture_health.status", {"camera_id": "c1", "pictures": True})
    assert panel.status_label.text() == "The picture looks as expected"
    assert panel.status_label.property("tone") == "success"
    assert panel.finding_labels == []
    assert not panel.callout.isVisibleTo(panel)
    assert not panel.hint_label.isVisibleTo(panel)
    for preview in (panel.reference_preview, panel.current_preview):
        assert preview.text() == "" and not preview.pixmap().isNull()
    assert "Last checked:" in panel.times_label.text()
    assert panel.check_button.isEnabled()
    panel.stop()


def test_the_panel_shows_a_warning_with_its_callout_and_hint(qtbot, recorder) -> None:
    recorder.entry = _entry(
        "warning",
        findings=[MOVED],
        zones_may_not_line_up=True,
        hint={"kind": "glare", "text": model.HINT_TITLE + ".", "motion_last_hour": 12},
    )
    panel = _panel(qtbot, recorder)
    assert panel.status_label.text() == "Warning — camera may have been moved"
    assert panel.status_label.property("tone") == "warning"
    assert [label.text() for label in panel.finding_labels] == [
        f"{MOVED['title']}. {MOVED['detail']}"
    ]
    assert panel.callout.isVisibleTo(panel)
    assert panel.callout_label.text() == model.ZONES_CALLOUT
    assert panel.hint_label.isVisibleTo(panel)
    assert panel.hint_label.text() == model.HINT_TITLE + "."
    for preview in (panel.reference_preview, panel.current_preview):
        assert preview.text() == picture_health_panel.NO_PICTURE

    recorder.entry = _entry("ok")  # cleared: callout, hint and findings go
    _read(qtbot, panel, recorder)
    assert panel.finding_labels == []
    assert not panel.callout.isVisibleTo(panel)
    assert not panel.hint_label.isVisibleTo(panel)
    panel.stop()


def test_the_panel_shows_no_reference_and_disabled(qtbot, recorder) -> None:
    recorder.entry = _entry("no_reference", reference_captured_ms=None)
    panel = _panel(qtbot, recorder)
    assert panel.status_label.text() == "No reference picture yet"
    assert "Reference from: never" in panel.times_label.text()

    recorder.entry = _entry("disabled", enabled=False, reason="Picture checks are off.")
    _read(qtbot, panel, recorder)
    assert panel.status_label.text() == "Not checked"
    assert panel.status_label.property("tone") == "muted"
    assert panel.reason_label.isVisibleTo(panel)
    assert not panel.auto_check.isChecked()
    assert not panel.check_button.isEnabled()
    panel.stop()


def test_check_now_and_this_view_is_correct_ask_the_recorder(qtbot, recorder, monkeypatch) -> None:
    panel = _panel(qtbot, recorder)
    panel.check_button.click()
    qtbot.waitUntil(
        lambda: recorder.methods()[-2:] == ["picture_health.check_now", "picture_health.status"]
    )
    assert ("picture_health.check_now", {"camera_id": "c1"}) in recorder.calls

    asked: list[str] = []
    answers = [False, True]

    def fake_confirm(parent, title: str, text: str, **kw: Any) -> bool:
        asked.append(kw["confirm_text"])
        return answers.pop(0)

    monkeypatch.setattr(picture_health_panel, "confirm_action", fake_confirm)
    before = len(recorder.calls)
    panel.correct_button.click()  # declined: nothing is sent
    assert asked == ["This view is correct"] and len(recorder.calls) == before
    panel.correct_button.click()
    qtbot.waitUntil(lambda: "picture_health.set_reference" in recorder.methods())
    assert ("picture_health.set_reference", {"camera_id": "c1"}) in recorder.calls
    qtbot.waitUntil(lambda: panel._worker is None)

    panel.auto_check.setChecked(False)  # the camera's own switch
    qtbot.waitUntil(lambda: "picture_health.configure" in recorder.methods())
    assert ("picture_health.configure", {"camera_id": "c1", "camera_enabled": False}) in (
        recorder.calls
    )
    qtbot.waitUntil(lambda: panel._worker is None)
    panel.stop()


def test_a_refused_check_shows_its_reason(qtbot, recorder) -> None:
    recorder.check_reply = {"queued": False, "reason": "Checked less than 30 s ago."}
    panel = _panel(qtbot, recorder)
    panel.check_now()
    qtbot.waitUntil(lambda: recorder.methods()[-1:] == ["picture_health.status"])
    qtbot.waitUntil(lambda: panel._worker is None)
    assert panel.reason_label.text() == "Checked less than 30 s ago.", "kept after the re-read"
    assert panel.reason_label.isVisibleTo(panel)
    panel.stop()


def test_a_viewer_sees_no_buttons(qtbot, recorder, signed_in) -> None:
    signed_in("viewer")
    panel = _panel(qtbot, recorder)
    assert not panel.check_button.isVisibleTo(panel)
    assert not panel.correct_button.isVisibleTo(panel)
    assert not panel.auto_check.isVisibleTo(panel)
    panel.stop()


def test_an_operator_may_check_but_not_change_the_reference(qtbot, recorder, signed_in) -> None:
    signed_in("operator")
    panel = _panel(qtbot, recorder)
    assert panel.check_button.isVisibleTo(panel)
    assert not panel.correct_button.isVisibleTo(panel)
    assert not panel.auto_check.isVisibleTo(panel)
    panel.stop()


def test_errors_are_silent_and_keep_what_is_shown(qtbot, recorder) -> None:
    recorder.entry = _entry("warning", findings=[MOVED])
    panel = _panel(qtbot, recorder)
    shown = panel.status_label.text()
    recorder.error = IpcError(-32601, "Method not found")
    _read(qtbot, panel, recorder)
    assert panel.status_label.text() == shown
    assert panel.health() is not None and panel.health().status == "warning"
    panel.stop()


def test_a_recorder_without_picture_health_says_so_quietly(qtbot, recorder) -> None:
    recorder.error = IpcError(-32601, "Method not found")
    panel = picture_health_panel.PictureHealthPanel("unix:/tmp/nw-test.sock", "c1")
    qtbot.addWidget(panel)
    panel.show()
    qtbot.waitUntil(lambda: panel.status_label.text() == model.NOT_AVAILABLE)
    assert panel.status_label.property("tone") == "muted"
    assert panel.health() is None
    panel.stop()


def test_stop_lets_go_of_a_running_call(qtbot, recorder) -> None:
    recorder.gate = threading.Event()
    panel = picture_health_panel.PictureHealthPanel("unix:/tmp/nw-test.sock", "c1")
    qtbot.addWidget(panel)
    panel.show()
    worker = panel._worker
    assert worker is not None and worker.isRunning()
    finished: list[bool] = []
    worker.finished.connect(lambda: finished.append(True))
    panel.stop()
    assert panel._worker is None
    panel.refresh()  # stopped: nothing more is asked
    assert panel._worker is None
    recorder.gate.set()
    qtbot.waitUntil(lambda: finished == [True])
    assert panel.health() is None, "a late reply is not shown"


def test_the_offline_fixture_keeps_the_panel_quiet(qtbot) -> None:
    panel = picture_health_panel.PictureHealthPanel("unix:/tmp/nw-test.sock", "c1")
    qtbot.addWidget(panel)
    panel.show()
    qtbot.waitUntil(lambda: panel.status_label.text() == model.NOT_AVAILABLE)
    panel.stop()


# ---------------------------------------------------------------------------
# Window
# ---------------------------------------------------------------------------


def test_the_window_is_themed_and_closes_cleanly(qtbot) -> None:
    from neurowatch.dialogs.picture_health_dialog import PictureHealthDialog

    dialog = PictureHealthDialog("unix:/tmp/nw-test.sock", "c1", "Gate")
    qtbot.addWidget(dialog)
    assert dialog.property("nwThemed") is True
    assert dialog.styleSheet() == theme.dialog_stylesheet()
    assert dialog.accessibleName() == "Picture Health · Gate"
    assert not dialog.isModal()
    offenders = [
        f"{type(w).__name__}:{w.objectName()}"
        for w in dialog.findChildren(picture_health_panel.QWidget)
        if "#" in w.styleSheet()
    ]
    assert offenders == []
    dialog.show()
    with qtbot.waitSignal(dialog.closed, timeout=1000):
        dialog.close()
    assert dialog.panel._stopped


def test_the_callout_is_styled_by_the_theme() -> None:
    assert "QFrame#pictureHealthCallout" in theme.dialog_stylesheet()


# ---------------------------------------------------------------------------
# Where it opens from
# ---------------------------------------------------------------------------


def _camera() -> CameraConfig:
    return CameraConfig(id="cam", name="Gate", url="rtsp://offline/fixture")


def test_a_live_tile_menu_opens_picture_health(qtbot) -> None:
    from neurowatch.widgets.cell_widget import CellWidget

    cell = CellWidget()
    qtbot.addWidget(cell)
    cell.set_camera(_camera())
    menu = cell._build_context_menu()
    labels = [a.text() for a in menu.actions() if not a.isSeparator()]
    assert labels.index("PTZ Controls…") < labels.index("Picture Health…")
    assert labels.index("Picture Health…") < labels.index("Add Bookmark…")
    [action] = [a for a in menu.actions() if a.text() == "Picture Health…"]
    with qtbot.waitSignal(cell.picture_health_requested) as requested:
        action.trigger()
    assert requested.args == ["cam"]
    menu.deleteLater()


def test_a_viewer_can_open_picture_health_from_a_tile(qtbot, signed_in) -> None:
    from neurowatch.widgets.cell_widget import CellWidget

    signed_in("viewer")
    cell = CellWidget()
    qtbot.addWidget(cell)
    cell.set_camera(_camera())
    menu = cell._build_context_menu()
    labels = [a.text() for a in menu.actions() if not a.isSeparator()]
    assert "Picture Health…" in labels
    assert "PTZ Controls…" not in labels and "Add Bookmark…" not in labels
    menu.deleteLater()


def test_the_wall_relays_a_tile_request(qtbot, monkeypatch) -> None:
    from neurowatch.widgets import video_wall

    class Reader:
        def __init__(self, *_a: Any, **_k: Any) -> None:
            self.frame_ready = type("S", (), {"connect": lambda *_: None})()

        def start(self) -> None: ...
        def stop(self) -> None: ...
        def set_max_emit_fps(self, _fps: float) -> None: ...

    monkeypatch.setattr(video_wall, "FrameReaderThread", Reader)
    wall = video_wall.VideoWallWidget()
    qtbot.addWidget(wall)
    wall._native_available = False
    wall.set_grid(1, 1)
    wall.set_cameras([_camera()])
    with qtbot.waitSignal(wall.cell_picture_health_requested) as requested:
        wall._cells[0].picture_health_requested.emit("cam")
    assert requested.args == ["cam"]


def test_the_camera_list_menu_opens_picture_health(qtbot) -> None:
    from neurowatch.widgets.camera_panel import CameraPanel

    panel = CameraPanel()
    qtbot.addWidget(panel)
    menu = panel._build_context_menu(_camera())
    [action] = [a for a in menu.actions() if a.text() == "Picture Health…"]
    with qtbot.waitSignal(panel.picture_health_requested) as requested:
        action.trigger()
    assert requested.args == ["cam"]


# ---------------------------------------------------------------------------
# Settings → General → Camera picture checks
# ---------------------------------------------------------------------------


def _settings(qtbot, recorder: FakeRecorder, reply_settings: dict):
    from neurowatch.dialogs.settings_dialog import SettingsDialog

    recorder.settings = reply_settings
    dialog = SettingsDialog({}, ipc_endpoint="unix:/tmp/nw-test.sock")
    qtbot.addWidget(dialog)
    return dialog


def test_the_settings_card_reads_and_saves_picture_checks(qtbot, recorder) -> None:
    dialog = _settings(
        qtbot, recorder, {"enabled": True, "interval_minutes": 45, "sensitivity": "low"}
    )
    qtbot.waitUntil(lambda: dialog.picture_checks() is not None)
    assert ("picture_health.status", {}) in recorder.calls
    assert dialog._picture_enabled.isChecked() and dialog._picture_enabled.isEnabled()
    assert dialog._picture_interval.value() == 45
    assert dialog._picture_sensitivity.currentData() == "low"

    dialog.accept()  # unchanged: nothing is sent
    qtbot.wait(50)
    assert "picture_health.configure" not in recorder.methods()

    dialog = _settings(qtbot, recorder, {"enabled": True, "interval_minutes": 45})
    qtbot.waitUntil(lambda: dialog.picture_checks() is not None)
    dialog._picture_interval.setValue(60)
    dialog._picture_sensitivity.setCurrentIndex(dialog._picture_sensitivity.findData("high"))
    dialog.accept()
    qtbot.waitUntil(lambda: "picture_health.configure" in recorder.methods())
    assert (
        "picture_health.configure",
        {"enabled": True, "interval_minutes": 60, "sensitivity": "high"},
    ) in recorder.calls


def test_the_settings_card_is_quiet_without_an_answer(qtbot) -> None:
    from neurowatch.dialogs.settings_dialog import SettingsDialog

    dialog = SettingsDialog({}, ipc_endpoint="unix:/tmp/nw-test.sock")
    qtbot.addWidget(dialog)
    qtbot.waitUntil(lambda: dialog._picture_worker is None)
    assert dialog.picture_checks() is None
    assert not dialog._picture_enabled.isEnabled()
    assert dialog._picture_note.text() == "The recorder did not report its picture checks."
    dialog.accept()  # nothing read: nothing is sent, no error


def test_the_settings_card_is_hidden_without_a_recorder(qtbot) -> None:
    from neurowatch.dialogs.settings_dialog import SettingsDialog

    dialog = SettingsDialog({})
    qtbot.addWidget(dialog)
    assert dialog._picture_card.isHidden()
    assert dialog._picture_worker is None


def test_one_cameras_switch_waits_for_the_checks_to_be_on(qtbot, recorder) -> None:
    """Off for every camera: the camera's own switch would change nothing."""
    settings = model.settings_from_reply({"settings": {}})
    assert settings is not None and not settings.enabled, "off until turned on"
    recorder.entry = _entry("disabled", enabled=False, reason="Picture checks are off")
    recorder.settings = {"enabled": False}
    panel = _panel(qtbot, recorder)
    qtbot.waitUntil(lambda: panel.reason_label.text() == "Picture checks are off")
    assert not panel.auto_check.isEnabled()
    recorder.settings = {"enabled": True}
    panel.refresh()
    qtbot.waitUntil(panel.auto_check.isEnabled)
