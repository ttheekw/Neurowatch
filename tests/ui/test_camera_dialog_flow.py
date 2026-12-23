"""The camera dialog's Camera tab: streams found over ONVIF or entered as
URLs, saved by the chosen method whichever tab is showing, and an edit that
changes nothing keeps the camera working."""

from __future__ import annotations

import base64

from neurowatch.dialogs.camera_dialog import (
    AddEditCameraDialog,
    _split_credentials,
    _url_host_port,
)
from neurowatch.models.camera import CameraConfig
from neurowatch.models.camera_credentials import HIDDEN_VALUE_NOT_SAVED, has_hidden_address

SECRET_B64 = base64.b64encode(b"secret").decode()


def test_new_camera_with_a_hidden_value_stays_open_for_correction(qtbot):
    dlg = AddEditCameraDialog()
    qtbot.addWidget(dlg)
    dlg._show_camera_tab("urls")
    dlg._a_url.setText("rtsp://cam/main?channel=1;token=REDACTED")
    dlg._on_accept()
    assert dlg.result() != dlg.DialogCode.Accepted
    assert dlg._status_label.text() == HIDDEN_VALUE_NOT_SAVED
    dlg._a_url.setText("rtsp://cam/main?channel=1;token=typed")
    dlg._on_accept()
    assert dlg.result() == dlg.DialogCode.Accepted


def test_hidden_addresses_are_allowed_on_edit_and_local_paths_are_unchanged(qtbot):
    url = "rtsp://cam/main?channel=1;token=REDACTED"
    dlg = AddEditCameraDialog(camera=CameraConfig(url=url, has_password=True))
    qtbot.addWidget(dlg)
    dlg._on_accept()
    assert dlg.result() == dlg.DialogCode.Accepted
    assert dlg.get_config().url == url
    for local in (
        "/srv/clip?token=REDACTED",
        "file://localhost/clip?token=REDACTED",
        r"mfvideo:\\?\usb#token=REDACTED;auth=REDACTED",
        "rtsp://cam/main?bypass=REDACTED;token=typed",
    ):
        assert not has_hidden_address({"url": local})
    for field in ("device_url", "events_url", "ptz_url"):
        assert has_hidden_address({"onvif": {field: "http://cam/#x=1;API%2DKEY=REDACTED"}})
    assert has_hidden_address({"streams": [{"url": url}]})
    assert has_hidden_address({"sub_url": url})


STREAMS = {
    "streams": [
        {
            "stream_id": "s1",
            "name": "Main",
            "width": 1920,
            "height": 1080,
            "url": "rtsp://10.0.0.5/main",
        },
        {
            "stream_id": "s2",
            "name": "Sub",
            "width": 640,
            "height": 360,
            "url": "rtsp://10.0.0.5/sub",
        },
        {
            "stream_id": "s3",
            "name": "Third",
            "width": 1280,
            "height": 720,
            "url": "rtsp://10.0.0.5/third",
        },
    ],
    "main_stream_id": "s1",
    "sub_stream_id": "s2",
}


def _searched_camera() -> CameraConfig:
    """As a network search adds it and the recorder lists it: the username,
    and only whether a password is saved (never the password)."""
    return CameraConfig.from_dict(
        {
            "id": "c1",
            "name": "Gate",
            "url": "rtsp://10.0.0.5/main",
            "sub_url": "rtsp://10.0.0.5/sub",
            "username": "admin",
            "has_password": True,
            "streams": [
                {
                    "id": "1",
                    "url": "rtsp://10.0.0.5/main",
                    "name": "Main",
                    "width": 1920,
                    "height": 1080,
                },
                {
                    "id": "2",
                    "url": "rtsp://10.0.0.5/sub",
                    "name": "Sub",
                    "width": 640,
                    "height": 360,
                },
            ],
            "discovery": {"endpoint_reference": "urn:uuid:gate", "source": "p1"},
            "onvif": {"device_url": "http://10.0.0.5:8080/onvif/device_service"},
        }
    )


def test_saving_an_edit_unchanged_keeps_the_camera_working(qtbot):
    cam = _searched_camera()
    dlg = AddEditCameraDialog(camera=cam)
    qtbot.addWidget(dlg)
    # It opens on its saved streams, without asking the camera again.
    assert dlg._tabs.currentWidget() is dlg._camera_tab
    assert dlg._mode() == "onvif"
    assert dlg._s_main_combo.currentText().startswith("Main")
    assert dlg._s_sub_combo.currentText().startswith("Sub")
    assert dlg._s_port.value() == 8080
    assert dlg._pass.text() == ""  # never shown
    assert "Saved" in dlg._pass.placeholderText()

    dlg._on_accept()
    assert dlg.result() == dlg.DialogCode.Accepted
    out = dlg.get_config()
    assert out.url == cam.url
    assert out.sub_url == cam.sub_url
    # Left out of the update: the recorder keeps the saved password.
    assert out.password_b64 == ""
    assert "password_b64" not in out.to_dict()
    assert "has_password" not in out.to_dict()
    assert out.username == "admin"
    assert out.discovery == cam.discovery
    assert [s.url for s in out.streams] == [s.url for s in cam.streams]


def test_an_edit_can_pick_another_saved_stream_without_loading(qtbot):
    dlg = AddEditCameraDialog(camera=_searched_camera())
    qtbot.addWidget(dlg)
    dlg._s_sub_combo.setCurrentIndex(0)  # same as main
    assert dlg.get_config().sub_url == ""


def test_saving_from_another_tab_uses_the_streams_chosen(qtbot):
    dlg = AddEditCameraDialog()
    qtbot.addWidget(dlg)
    dlg._show_camera_tab("onvif")
    dlg._s_host.setText("10.0.0.5")
    dlg._user.setText("admin")
    dlg._pass.setText("secret")
    dlg._on_discover_done(STREAMS)
    dlg._tabs.setCurrentIndex(dlg._tabs.count() - 1)  # Motion

    dlg._on_accept()
    assert dlg.result() == dlg.DialogCode.Accepted
    cam = dlg.get_config()
    assert (cam.url, cam.sub_url) == ("rtsp://10.0.0.5/main", "rtsp://10.0.0.5/sub")
    assert cam.name == "10.0.0.5"
    assert cam.password_b64 == SECRET_B64


def test_without_streams_save_says_what_is_missing_on_the_camera_tab(qtbot):
    dlg = AddEditCameraDialog()
    qtbot.addWidget(dlg)
    dlg._show_camera_tab("onvif")
    dlg._tabs.setCurrentIndex(dlg._tabs.count() - 2)  # Recording

    dlg._on_accept()
    assert dlg.result() != dlg.DialogCode.Accepted
    assert dlg._tabs.currentWidget() is dlg._camera_tab
    assert dlg._discover_status.property("tone") == "warning"
    assert "Load the camera's streams" in dlg._discover_status.text()

    dlg._set_mode("urls")
    dlg._on_accept()
    assert dlg._status_label.property("tone") == "warning"
    assert "main stream URL" in dlg._status_label.text()


def test_reloading_streams_keeps_the_streams_chosen(qtbot):
    dlg = AddEditCameraDialog(camera=_searched_camera())
    qtbot.addWidget(dlg)
    dlg._s_main_combo.setCurrentIndex(1)  # Sub as main, for this test
    main, _ = dlg._chosen_streams()
    dlg._keep_choice = (main.url if main else None, None)
    dlg._on_discover_done(STREAMS)
    assert dlg.get_config().url == "rtsp://10.0.0.5/sub"
    assert len(dlg._discovered) == 3


def test_a_failed_reload_leaves_the_saved_streams(qtbot):
    dlg = AddEditCameraDialog(camera=_searched_camera())
    qtbot.addWidget(dlg)
    dlg._keep_choice = ("rtsp://10.0.0.5/main", "rtsp://10.0.0.5/sub")
    dlg._on_discover_done(RuntimeError("timed out"))
    assert dlg._discover_status.property("tone") == "error"
    assert dlg.get_config().url == "rtsp://10.0.0.5/main"


def test_credentials_in_a_url_become_fields_and_leave_the_url(qtbot):
    cam = CameraConfig.from_dict(
        {"id": "c2", "name": "Old", "url": "rtsp://bob:p%40ss@10.0.0.9:554/live"}
    )
    dlg = AddEditCameraDialog(camera=cam)
    qtbot.addWidget(dlg)
    assert dlg._mode() == "urls"
    assert dlg._a_url.text() == "rtsp://10.0.0.9:554/live"
    assert (dlg._user.text(), dlg._pass.text()) == ("bob", "p@ss")
    out = dlg.get_config()
    assert out.url == "rtsp://10.0.0.9:554/live"
    assert out.username == "bob"
    assert base64.b64decode(out.password_b64).decode() == "p@ss"


def test_a_new_password_replaces_the_saved_one_and_no_username_means_none(qtbot):
    dlg = AddEditCameraDialog(camera=_searched_camera())
    qtbot.addWidget(dlg)
    dlg._pass.setText("changed")
    assert base64.b64decode(dlg.get_config().password_b64).decode() == "changed"
    dlg._pass.clear()
    dlg._user.clear()
    out = dlg.get_config()
    assert (out.username, out.password_b64) == ("", "")


def test_switching_to_urls_starts_from_the_streams_found(qtbot):
    dlg = AddEditCameraDialog()
    qtbot.addWidget(dlg)
    dlg._show_camera_tab("onvif")
    dlg._on_discover_done(STREAMS)
    dlg._set_mode("urls")
    assert dlg._a_url.text() == "rtsp://10.0.0.5/main"
    assert dlg._a_sub_url.text() == "rtsp://10.0.0.5/sub"
    assert dlg._a_more_streams.toPlainText() == "rtsp://10.0.0.5/third"
    dlg._set_mode("onvif")
    assert dlg._s_host.text() == "10.0.0.5"


def test_the_connection_test_names_the_saved_camera_instead_of_sending_its_password(qtbot):
    dlg = AddEditCameraDialog(camera=_searched_camera())
    qtbot.addWidget(dlg)
    url, user, password_b64 = dlg._effective_url_and_creds()
    assert (url, user, password_b64) == ("rtsp://10.0.0.5/main", "admin", "")
    assert dlg._saved_camera_id() == "c1"
    # A new password typed is sent instead, without the camera's id.
    dlg._pass.setText("changed")
    assert dlg._effective_url_and_creds()[2] == base64.b64encode(b"changed").decode()
    assert dlg._saved_camera_id() is None
    # A new camera has no saved login.
    added = AddEditCameraDialog()
    qtbot.addWidget(added)
    assert added._saved_camera_id() is None


def test_test_connection_on_a_saved_camera_sends_its_id_not_a_password(qtbot, monkeypatch):
    seen: list[tuple[str, dict]] = []

    class _FakeClient:
        def __init__(self, endpoint=None):
            pass

        def call(self, method, params=None, **_kw):
            seen.append((method, dict(params or {})))
            return {"ok": False, "error": "Camera did not answer"}

    monkeypatch.setattr("neurowatch.dialogs.camera_dialog.SyncIpcClient", _FakeClient)
    dlg = AddEditCameraDialog(camera=_searched_camera())
    qtbot.addWidget(dlg)
    dlg._on_test()
    qtbot.waitUntil(lambda: dlg._test_btn.isEnabled(), timeout=2000)
    dlg._pass.setText("changed")
    dlg._on_test()
    qtbot.waitUntil(lambda: dlg._test_btn.isEnabled(), timeout=2000)
    assert seen == [
        (
            "camera.test",
            {
                "url": "rtsp://10.0.0.5/main",
                "preview": True,
                "username": "admin",
                "camera_id": "c1",
            },
        ),
        (
            "camera.test",
            {
                "url": "rtsp://10.0.0.5/main",
                "preview": True,
                "username": "admin",
                "password_b64": base64.b64encode(b"changed").decode(),
                # Still named: hidden values in its address (``?token=REDACTED``)
                # are tested with the saved ones.
                "camera_id": "c1",
            },
        ),
    ]


def test_an_at_sign_in_the_query_is_not_a_login():
    assert _split_credentials("http://cam?user=me@example.com&pass=x") == (
        "http://cam?user=me@example.com&pass=x",
        "",
        "",
    )
    assert _split_credentials("rtsp://u:p%40ss@cam:554/live?token=a@b#f@g") == (
        "rtsp://cam:554/live?token=a@b#f@g",
        "u",
        "p@ss",
    )
    assert _url_host_port("http://cam:8080?user=me@example.com") == ("cam", 8080)
    assert _url_host_port("rtsp://u:p@[fe80::1]:554#a@b") == ("fe80::1", 554)
    assert _url_host_port("/dev/video0") == ("", None)


def test_clearing_the_username_of_a_saved_camera_clears_its_password(qtbot):
    dlg = AddEditCameraDialog(camera=_searched_camera())
    qtbot.addWidget(dlg)
    dlg._user.clear()
    out = dlg.get_config().to_dict()
    assert out["username"] == ""
    assert "password_b64" not in out


def test_the_onvif_address_and_port_typed_are_saved_for_camera_events(qtbot):
    dlg = AddEditCameraDialog()
    qtbot.addWidget(dlg)
    dlg._show_camera_tab("onvif")
    dlg._s_host.setText("10.0.0.5")
    dlg._s_port.setValue(18680)
    dlg._on_discover_done(STREAMS)
    assert dlg.get_config().onvif == {"device_url": "http://10.0.0.5:18680/onvif/device_service"}

    # Editing keeps what the backend found; a camera that moved drops it.
    edited = AddEditCameraDialog(camera=_searched_camera())
    qtbot.addWidget(edited)
    assert edited.get_config().onvif == {"device_url": "http://10.0.0.5:8080/onvif/device_service"}
    edited._set_mode("urls")
    edited._a_url.setText("rtsp://10.0.0.99/main")
    assert edited.get_config().onvif is None


def test_the_password_text_choice_is_off_by_default_and_saved_with_the_onvif_service(qtbot):
    dlg = AddEditCameraDialog(camera=_searched_camera())
    qtbot.addWidget(dlg)
    box = dlg._allow_password_text
    assert "unencrypted" in box.text() and not box.isChecked()
    assert "allow_password_text" not in (dlg.get_config().onvif or {})

    box.setChecked(True)
    assert dlg.get_config().onvif == {
        "device_url": "http://10.0.0.5:8080/onvif/device_service",
        "allow_password_text": True,
    }


def test_the_password_text_tooltip_says_thumbnail_snapshots_follow_it(qtbot):
    dlg = AddEditCameraDialog(camera=_searched_camera())
    qtbot.addWidget(dlg)
    tip = dlg._allow_password_text.toolTip()
    # The warning stays, and the setting also covers the camera's own snapshot.
    assert "could read the password" in tip
    assert "Thumbnail snapshots follow this setting" in tip
    assert "JPEG snapshot" in tip and "plain HTTP" in tip


def test_a_saved_password_text_choice_shows_and_can_be_switched_off(qtbot):
    camera = _searched_camera()
    camera.onvif = {
        "device_url": "http://10.0.0.5:8080/onvif/device_service",
        "allow_password_text": True,
    }
    dlg = AddEditCameraDialog(camera=camera)
    qtbot.addWidget(dlg)
    assert dlg._allow_password_text.isChecked()
    assert dlg.get_config().onvif["allow_password_text"] is True
    dlg._allow_password_text.setChecked(False)
    # Spelled out as off: the backend keeps a setting a request leaves out.
    assert dlg.get_config().onvif["allow_password_text"] is False


def test_load_streams_passes_the_password_text_choice_to_the_backend(qtbot, monkeypatch):
    from neurowatch.dialogs import camera_dialog

    calls: list[tuple[str, dict]] = []

    class Client:
        def __init__(self, endpoint=None) -> None:
            pass

        def call(self, method, params=None):
            calls.append((method, params))
            return {}

    monkeypatch.setattr(camera_dialog, "SyncIpcClient", Client)
    worker = camera_dialog._StreamsWorker(None, "cand", "10.0.0.5", 80, "admin", "pw", True)
    worker.run()
    assert calls[0][1]["allow_password_text"] is True
    calls.clear()
    camera_dialog._StreamsWorker(None, "cand", "10.0.0.5", 80, "admin", "pw").run()
    assert "allow_password_text" not in calls[0][1]
