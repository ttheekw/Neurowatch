"""An rtsps:// camera's certificate in the camera dialog: the pin the recorder
trusted on first use, a changed certificate to accept, a reset, and the skip
option (off by default, and only for rtsps://)."""

from __future__ import annotations

import pytest

from neurowatch.dialogs import camera_dialog
from neurowatch.dialogs.camera_dialog import AddEditCameraDialog
from neurowatch.models.camera import CameraConfig
from neurowatch.models.certificate import (
    NOT_PINNED_TEXT,
    SKIP_CHECK_DETAIL,
    SKIP_CHECK_TEXT,
    CertificateState,
    format_fingerprint,
    is_rtsps,
)

FIRST = ":".join(["AB"] * 32)
SECOND = ":".join(["CD"] * 32)


class FakeRecorder:
    """The recorder's ``camera.certificate.*`` for one camera."""

    def __init__(self, pinned: str | None = FIRST, rejected: str | None = None) -> None:
        self.pinned = pinned
        self.rejected = rejected
        self.calls: list[tuple[str, dict]] = []

    def status(self) -> dict:
        return {"pinned_sha256": self.pinned, "rejected_sha256": self.rejected, "skip_check": False}

    def client(self, endpoint: str | None = None) -> FakeRecorder:
        return self

    def call(self, method: str, params: dict | None = None) -> dict:
        params = params or {}
        self.calls.append((method, params))
        if method == "camera.certificate.reset":
            self.pinned, self.rejected = None, None
        elif method == "camera.certificate.accept":
            assert params["sha256"] == self.rejected
            self.pinned, self.rejected = self.rejected, None
        return self.status()


@pytest.fixture
def recorder(monkeypatch, _no_camera_settings_network) -> FakeRecorder:
    """The dialog's own worker and IPC client, talking to a fake recorder."""
    fake = FakeRecorder()
    monkeypatch.setattr(camera_dialog, "_RpcWorker", _no_camera_settings_network)
    monkeypatch.setattr(camera_dialog, "SyncIpcClient", fake.client)
    return fake


def _camera(url: str = "rtsps://10.0.0.7:322/main", tls: dict | None = None) -> CameraConfig:
    return CameraConfig.from_dict(
        {"id": "cam-tls", "name": "Gate", "url": url, "tls": tls or {}, "username": "admin"}
    )


def _settled(qtbot, dlg: AddEditCameraDialog) -> None:
    qtbot.waitUntil(lambda: dlg._cert_worker is None, timeout=5000)


def test_fingerprints_are_shown_as_colon_separated_hex_in_two_lines():
    plain = "ab" * 32
    shown = format_fingerprint(plain)
    assert shown == ":".join(["AB"] * 16) + ":\n" + ":".join(["AB"] * 16)
    assert format_fingerprint(FIRST) == shown
    assert format_fingerprint("not a fingerprint") == "not a fingerprint"
    assert is_rtsps(" RTSPS://cam/1") and not is_rtsps("rtsp://cam/1")


def test_the_recorders_answer_says_what_is_pinned_and_what_was_refused():
    assert CertificateState.from_reply(BrokenPipeError()) is None
    state = CertificateState.from_reply({"pinned_sha256": None, "rejected_sha256": None})
    assert state is not None
    assert state.pinned_text() == NOT_PINNED_TEXT
    assert state.changed_text() == ""
    state = CertificateState.from_reply({"pinned_sha256": FIRST, "rejected_sha256": SECOND})
    assert state is not None
    assert format_fingerprint(FIRST) in state.pinned_text()
    assert format_fingerprint(SECOND) in state.changed_text()
    assert "intercepting the connection" in state.changed_text()


def test_the_camera_model_keeps_certificate_trust_and_old_configs_have_none():
    old = CameraConfig.from_dict({"id": "c", "name": "Old", "url": "rtsps://cam/1"})
    assert old.tls == {}
    assert "tls" not in old.to_dict()
    cam = CameraConfig.from_dict(
        {"id": "c", "url": "rtsps://cam/1", "tls": {"pinned_sha256": FIRST}}
    )
    assert cam.to_dict()["tls"] == {"pinned_sha256": FIRST}


def test_skip_check_is_off_by_default_and_warns_about_impersonation(qtbot):
    dlg = AddEditCameraDialog()
    qtbot.addWidget(dlg)
    dlg._set_mode("urls")
    dlg._a_url.setText("rtsps://10.0.0.7/main")
    assert not dlg._cert_box.isHidden()
    assert not dlg._skip_check.isChecked()
    assert dlg._skip_check.text() == SKIP_CHECK_TEXT
    assert SKIP_CHECK_DETAIL.startswith("This exposes the stream to man-in-the-middle attacks")
    assert "impersonate the camera" in dlg._skip_check.toolTip()
    # A camera not added yet has nothing pinned, and nothing to reset.
    assert dlg._cert_label.text() == NOT_PINNED_TEXT
    assert dlg._cert_reset_btn.isHidden() and dlg._cert_accept_btn.isHidden()
    assert dlg.get_config().tls == {"skip_check": False}
    dlg._skip_check.setChecked(True)
    assert dlg.get_config().tls == {"skip_check": True}


def test_the_certificate_settings_are_hidden_and_off_for_plain_rtsp(qtbot):
    dlg = AddEditCameraDialog()
    qtbot.addWidget(dlg)
    dlg._set_mode("urls")
    dlg._a_url.setText("rtsps://10.0.0.7/main")
    dlg._skip_check.setChecked(True)
    dlg._a_url.setText("rtsp://10.0.0.7/main")
    assert dlg._cert_box.isHidden()
    assert not dlg._skip_check.isEnabled()
    assert dlg.get_config().tls == {"skip_check": False}


def test_an_edit_shows_the_pin_and_saves_the_skip_option_without_it(qtbot, recorder):
    dlg = AddEditCameraDialog(camera=_camera(tls={"pinned_sha256": FIRST}))
    qtbot.addWidget(dlg)
    _settled(qtbot, dlg)
    assert recorder.calls == [("camera.certificate.status", {"id": "cam-tls"})]
    assert format_fingerprint(FIRST) in dlg._cert_label.text()
    assert not dlg._cert_reset_btn.isHidden()
    assert dlg._cert_accept_btn.isHidden() and dlg._cert_changed.isHidden()
    out = dlg.get_config().to_dict()
    assert out["tls"] == {"skip_check": False}, "the pin is the recorder's, never sent"


def test_a_saved_skip_option_opens_ticked(qtbot, recorder):
    dlg = AddEditCameraDialog(camera=_camera(tls={"skip_check": True}))
    qtbot.addWidget(dlg)
    _settled(qtbot, dlg)
    assert dlg._skip_check.isChecked()


def test_reset_asks_first_then_clears_the_pin_through_the_recorder(qtbot, recorder, monkeypatch):
    answers = iter([False, True])
    monkeypatch.setattr(camera_dialog, "confirm_action", lambda *a, **k: next(answers))
    dlg = AddEditCameraDialog(camera=_camera(tls={"pinned_sha256": FIRST}))
    qtbot.addWidget(dlg)
    _settled(qtbot, dlg)

    dlg._cert_reset_btn.click()  # declined
    assert [c for c in recorder.calls if c[0] == "camera.certificate.reset"] == []
    dlg._cert_reset_btn.click()
    _settled(qtbot, dlg)
    assert recorder.calls[-1] == ("camera.certificate.reset", {"id": "cam-tls"})
    assert dlg._cert_label.text() == NOT_PINNED_TEXT
    assert dlg._cert_reset_btn.isHidden()
    assert dlg._cert_status.text() == "Saved. The camera connects again now."


def test_a_changed_certificate_is_shown_and_accepted_through_the_recorder(
    qtbot, recorder, monkeypatch
):
    recorder.rejected = SECOND
    asked: list[str] = []

    def confirm(*args, **kwargs):
        asked.append(kwargs["informative_text"])
        return True

    monkeypatch.setattr(camera_dialog, "confirm_action", confirm)
    dlg = AddEditCameraDialog(camera=_camera(tls={"pinned_sha256": FIRST}))
    qtbot.addWidget(dlg)
    _settled(qtbot, dlg)
    assert not dlg._cert_changed.isHidden()
    assert format_fingerprint(SECOND) in dlg._cert_changed.text()
    assert not dlg._cert_accept_btn.isHidden()

    dlg._cert_accept_btn.click()
    _settled(qtbot, dlg)
    assert format_fingerprint(SECOND) in asked[0]
    assert recorder.calls[-1] == (
        "camera.certificate.accept",
        {"id": "cam-tls", "sha256": SECOND},
    )
    assert format_fingerprint(SECOND) in dlg._cert_label.text()
    assert dlg._cert_changed.isHidden() and dlg._cert_accept_btn.isHidden()


def test_a_failed_change_says_so_and_keeps_what_was_shown(qtbot, recorder, monkeypatch):
    from neurowatch.ipc.sync_client import IpcError

    monkeypatch.setattr(camera_dialog, "confirm_action", lambda *a, **k: True)
    dlg = AddEditCameraDialog(camera=_camera(tls={"pinned_sha256": FIRST}))
    qtbot.addWidget(dlg)
    _settled(qtbot, dlg)

    def refuse(method: str, params: dict | None = None) -> dict:
        raise IpcError(-32602, "Camera not found")

    monkeypatch.setattr(recorder, "call", refuse)
    dlg._cert_reset_btn.click()
    _settled(qtbot, dlg)
    assert dlg._cert_status.text() == "The certificate was not changed: Camera not found"
    assert format_fingerprint(FIRST) in dlg._cert_label.text()


def test_a_connection_test_shows_a_certificate_change_it_ran_into(qtbot, recorder):
    dlg = AddEditCameraDialog(camera=_camera(tls={"pinned_sha256": FIRST}))
    qtbot.addWidget(dlg)
    _settled(qtbot, dlg)
    assert dlg._cert_accept_btn.isHidden()
    # The test connects, and the recorder refuses the camera's new certificate.
    recorder.rejected = SECOND
    dlg._on_test_result({"ok": False, "error": "The camera's certificate changed"})
    _settled(qtbot, dlg)
    assert not dlg._cert_accept_btn.isHidden()
    assert format_fingerprint(SECOND) in dlg._cert_changed.text()


def test_plain_rtsp_cameras_do_not_ask_the_recorder_about_certificates(qtbot, recorder):
    dlg = AddEditCameraDialog(camera=_camera(url="rtsp://10.0.0.7/main"))
    qtbot.addWidget(dlg)
    assert dlg._cert_worker is None
    dlg._on_test_result({"ok": False, "error": "Nothing answered at that address."})
    assert dlg._cert_worker is None
    assert recorder.calls == []
    assert dlg._cert_box.isHidden()


def test_a_camera_refused_for_a_changed_certificate_is_shown_as_such(qtbot):
    from neurowatch.widgets.camera_panel import _CameraItem
    from neurowatch.widgets.cell_widget import CellWidget

    camera = CameraConfig(id="door", name="Door", url="rtsps://door")
    item = _CameraItem(camera)
    qtbot.addWidget(item)
    item.set_status("certificate_changed")
    assert item._badge.text() == "Certificate changed"
    assert "#ef4444" in item._dot.styleSheet()

    cell = CellWidget()
    qtbot.addWidget(cell)
    cell.set_camera(camera)
    cell.set_status("certificate_changed")
    assert cell._badge()[0] == "CERTIFICATE CHANGED"
