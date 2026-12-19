"""Add Camera: a typed address finds its streams over ONVIF, else over the
usual RTSP stream addresses (``camera.discovery.detect``). A fake client
stands in for the backend."""

from __future__ import annotations

import pytest

from neurowatch.models.discovery import DetectStatus, detect_outcome_text

PASSWORD = "S3cr3t-pw!"

RUNNING = {
    "detect_id": "d1",
    "status": "running",
    "stage": "paths",
    "done": 3,
    "total": 26,
    "message": "Trying the usual Hikvision stream addresses on port 554 (4 of 26)…",
    "outcome": None,
    "method": None,
    "brand": None,
    "open_ports": [554],
    "onvif_device_url": None,
    "candidate": None,
    "streams": [],
    "main_stream_id": None,
    "sub_stream_id": None,
}

FOUND = {
    **RUNNING,
    "status": "done",
    "stage": "finished",
    "done": 3,
    "message": "Found over RTSP (Hikvision addresses on port 554).",
    "outcome": "found",
    "method": "rtsp",
    "brand": "Hikvision",
    "candidate": {
        "candidate_id": "c9",
        "address": "192.168.1.64",
        "state": "ready",
        "manufacturer": "Hikvision",
        "found_by": ["rtsp"],
    },
    "streams": [
        {
            "stream_id": "s1",
            "name": "Main stream (Hikvision address)",
            "width": 2560,
            "height": 1440,
            "encoding": "H265",
            "source": "rtsp:hikvision:/Streaming/Channels/101",
            "url": "rtsp://192.168.1.64:554/Streaming/Channels/101",
        },
        {
            "stream_id": "s2",
            "name": "Sub stream (Hikvision address)",
            "width": 640,
            "height": 360,
            "encoding": "H264",
            "source": "rtsp:hikvision:/Streaming/Channels/102",
            "url": "rtsp://192.168.1.64:554/Streaming/Channels/102",
        },
    ],
    "main_stream_id": "s1",
    "sub_stream_id": "s2",
}


def test_a_status_is_read_from_the_backend_and_tolerates_odd_fields() -> None:
    status = DetectStatus.from_dict(FOUND)
    assert not status.running
    assert (status.outcome, status.method, status.brand) == ("found", "rtsp", "Hikvision")
    assert status.open_ports == (554,)
    assert status.candidate is not None and status.candidate.candidate_id == "c9"
    assert [s.label for s in status.streams] == [
        "Main stream (Hikvision address) · 2560×1440 · H265",
        "Sub stream (Hikvision address) · 640×360 · H264",
    ]
    assert status.url_of("s2") == "rtsp://192.168.1.64:554/Streaming/Channels/102"
    assert status.url_of("nope") is None
    running = DetectStatus.from_dict(RUNNING)
    assert running.running and (running.done, running.total) == (3, 26)
    odd = DetectStatus.from_dict(
        {"status": "done", "open_ports": ["x", True, 554], "streams": "no", "done": True}
    )
    assert odd.open_ports == (554,) and odd.streams == () and odd.done == 0


@pytest.mark.parametrize(
    ("outcome", "tone", "words"),
    [
        ("credentials_rejected", "error", "Backend words"),
        ("sign_in_unconfirmed", "error", "Backend words"),
        ("credentials_needed", "warning", "username and password"),
        ("password_text_needed", "warning", "Allow sending the password unencrypted"),
        ("unsupported_sign_in", "error", "Stream URLs"),
        ("no_stream_found", "warning", "Backend words"),
        ("unreachable", "error", "did not answer"),
        ("timed_out", "warning", "too long"),
        ("cancelled", "muted", "Stopped."),
        ("something_new", "error", "Backend words"),
    ],
)
def test_each_outcome_has_a_plain_message(outcome: str, tone: str, words: str) -> None:
    status = DetectStatus.from_dict(
        {**RUNNING, "status": "done", "outcome": outcome, "message": "Backend words"}
    )
    got_tone, text = detect_outcome_text(status)
    assert got_tone == tone
    assert words in text
    assert PASSWORD not in text


def test_sign_in_outcomes_use_the_recorders_count_and_fall_back_plainly() -> None:
    # The recorder knows where the password was refused and how often it
    # was sent (ONVIF and RTSP together): its words are shown as they are.
    words = (
        "The camera refused that username and password over ONVIF and over RTSP. "
        "NeuroWatch has sent it twice and stops there so the camera does not lock the account."
    )
    done = {**RUNNING, "status": "done", "stage": "finished"}
    rejected = DetectStatus.from_dict({**done, "outcome": "credentials_rejected", "message": words})
    assert detect_outcome_text(rejected) == ("error", words)
    bare = DetectStatus.from_dict({**done, "outcome": "credentials_rejected", "message": ""})
    tone, text = detect_outcome_text(bare)
    assert tone == "error" and "2 tries" not in text and "did not accept" in text
    silent = "The camera did not accept that username and password (it gave no clear answer)."
    unconfirmed = DetectStatus.from_dict(
        {**done, "outcome": "sign_in_unconfirmed", "message": silent}
    )
    assert detect_outcome_text(unconfirmed) == ("error", silent)
    no_stream = DetectStatus.from_dict({**done, "outcome": "no_stream_found", "message": ""})
    assert "port 554" in detect_outcome_text(no_stream)[1]


def test_the_status_reads_the_onvif_refusal_and_the_sign_in_count() -> None:
    status = DetectStatus.from_dict({**RUNNING, "onvif_rejected": True, "sign_ins_unaccepted": 2})
    assert status.onvif_rejected and status.sign_ins_unaccepted == 2
    odd = DetectStatus.from_dict({**RUNNING, "onvif_rejected": "yes", "sign_ins_unaccepted": True})
    assert not odd.onvif_rejected and odd.sign_ins_unaccepted == 0


def test_found_says_how_and_warns_when_already_added() -> None:
    assert detect_outcome_text(DetectStatus.from_dict(FOUND)) == (
        "success",
        "Found over RTSP (Hikvision addresses). Check the streams, then Add Camera.",
    )
    onvif = DetectStatus.from_dict({**FOUND, "method": "onvif"})
    assert detect_outcome_text(onvif)[1].startswith("Found over ONVIF.")
    added = DetectStatus.from_dict(
        {
            **FOUND,
            "candidate": {
                **FOUND["candidate"],  # type: ignore[dict-item]
                "state": "already_added",
                "matched_camera": {"name": "Gate"},
            },
        }
    )
    tone, text = detect_outcome_text(added)
    assert tone == "warning" and text.endswith("Added as Gate.")
    no_port = DetectStatus.from_dict(
        {**RUNNING, "status": "done", "outcome": "no_rtsp_port", "message": "tried 554, 8554"}
    )
    assert detect_outcome_text(no_port) == ("error", "tried 554, 8554")


# ---------------------------------------------------------------------------
# The dialog and its worker
# ---------------------------------------------------------------------------

import base64  # noqa: E402
import logging  # noqa: E402
from collections.abc import Callable  # noqa: E402

from PySide6.QtWidgets import QComboBox, QLabel  # noqa: E402

from neurowatch.dialogs import camera_dialog  # noqa: E402
from neurowatch.ipc.sync_client import IpcError  # noqa: E402
from neurowatch.models.camera import CameraConfig  # noqa: E402

ENDPOINT = "unix:/tmp/neurowatch-test.sock"
HOST = "192.168.1.64"
CANDIDATE = {
    "candidate_id": "c1",
    "address": HOST,
    "state": "credentials_needed",
    "manufacturer": "HIKVISION",
    "model": "DS-2CD2143G2-I",
    "endpoint_reference": "urn:uuid:cam",
}
PROFILES = {
    "candidate": {**CANDIDATE, "state": "ready"},
    "streams": [
        {
            "stream_id": "s2",
            "name": "subStream",
            "width": 640,
            "height": 360,
            "source": "Profile_102",
            "url": "rtsp://192.168.1.64:554/Streaming/Channels/102",
        },
        {
            "stream_id": "s1",
            "name": "mainStream",
            "width": 2560,
            "height": 1440,
            "source": "Profile_101",
            "url": "rtsp://192.168.1.64:554/Streaming/Channels/101",
        },
    ],
    "main_stream_id": "s1",
    "sub_stream_id": "s2",
}


class FakeBackend:
    """Answers per method (the last answer repeats); ``hooks`` run before a
    method answers, to act mid-check (e.g. press Stop)."""

    def __init__(self, answers: dict[str, list[object]]) -> None:
        self.answers = answers
        self.calls: list[tuple[str, dict]] = []
        self.hooks: dict[str, Callable[[], None]] = {}

    def client(self, endpoint: str | None = None) -> FakeBackend.Client:
        assert endpoint == ENDPOINT
        return FakeBackend.Client(self)

    class Client:
        def __init__(self, backend: FakeBackend) -> None:
            self.backend = backend

        def call(self, method: str, params: dict | None = None, **_kw: object) -> object:
            self.backend.calls.append((method, dict(params or {})))
            hook = self.backend.hooks.pop(method, None)
            if hook is not None:
                hook()
            queue = self.backend.answers.get(method, [])
            answer = queue.pop(0) if len(queue) > 1 else queue[0]
            if isinstance(answer, Exception):
                raise answer
            return answer


@pytest.fixture
def backend(monkeypatch: pytest.MonkeyPatch) -> FakeBackend:
    fake = FakeBackend({})
    monkeypatch.setattr(camera_dialog, "SyncIpcClient", fake.client)
    # Workers run in the test's thread, without waiting between polls.
    monkeypatch.setattr(camera_dialog._DetectWorker, "start", lambda self: self.run())
    monkeypatch.setattr(camera_dialog._DetectWorker, "msleep", lambda self, ms: None)
    monkeypatch.setattr(camera_dialog._StreamsWorker, "start", lambda self: self.run())
    return fake


def _dialog(qtbot: object) -> camera_dialog.AddEditCameraDialog:
    dlg = camera_dialog.AddEditCameraDialog(ipc_endpoint=ENDPOINT)
    qtbot.addWidget(dlg)  # type: ignore[attr-defined]
    dlg._show_camera_tab("onvif")
    dlg._s_host.setText(HOST)
    dlg._user.setText("admin")
    dlg._pass.setText(PASSWORD)
    return dlg


def _found(**changes: object) -> dict:
    return {**FOUND, **changes}


def test_a_typed_address_is_detected_and_its_streams_fill_the_lists(
    qtbot: object, backend: FakeBackend
) -> None:
    backend.answers = {
        "camera.discovery.detect": [RUNNING],
        "camera.discovery.detect_status": [RUNNING, FOUND],
    }
    dlg = _dialog(qtbot)
    dlg._s_port.setValue(554)
    dlg._discover_btn.click()
    assert [c[0] for c in backend.calls] == [
        "camera.discovery.detect",
        "camera.discovery.detect_status",
        "camera.discovery.detect_status",
    ]
    assert backend.calls[0][1] == {
        "address": HOST,
        "port": 554,
        "username": "admin",
        "password_b64": base64.b64encode(PASSWORD.encode()).decode(),
    }
    assert dlg._s_main_combo.currentText() == "Main stream (Hikvision address) · 2560×1440 · H265"
    assert dlg._s_sub_combo.currentText() == "Sub stream (Hikvision address) · 640×360 · H264"
    assert dlg._s_main_url.text() == "rtsp://192.168.1.64:554/Streaming/Channels/101"
    assert dlg._s_sub_url.text() == "rtsp://192.168.1.64:554/Streaming/Channels/102"
    assert dlg._discover_status.property("tone") == "success"
    assert "Found over RTSP (Hikvision addresses)" in dlg._discover_status.text()
    assert dlg._discover_btn.text() == "Load Streams" and dlg._discover_btn.isEnabled()
    assert dlg._detect_worker is None
    # Picking another stream shows its address.
    dlg._s_sub_combo.setCurrentIndex(0)  # same as main
    assert not dlg._s_sub_url.isVisibleTo(dlg)


def test_the_default_port_is_not_sent(qtbot: object, backend: FakeBackend) -> None:
    # 80 is the box's default: the recorder tries it for ONVIF anyway, and an
    # RTSP request to a camera's web server is not wanted.
    backend.answers = {"camera.discovery.detect": [FOUND]}
    dlg = _dialog(qtbot)
    assert dlg._s_port.value() == 80
    dlg._on_discover()
    assert "port" not in backend.calls[0][1]
    dlg._s_port.setValue(8080)
    dlg._on_discover()
    assert backend.calls[-1][1]["port"] == 8080


def test_progress_messages_are_shown_while_detecting(qtbot: object) -> None:
    dlg = _dialog(qtbot)
    dlg._detect_worker = camera_dialog._DetectWorker(ENDPOINT, HOST, 80, "", "")
    dlg._on_detect_progress(RUNNING)
    assert dlg._discover_status.text() == RUNNING["message"]
    assert dlg._discover_status.property("tone") == "info"
    dlg._detect_worker = None


def test_stop_sends_cancel_and_says_stopped(qtbot: object, backend: FakeBackend) -> None:
    cancelled = {**RUNNING, "status": "done", "stage": "finished", "outcome": "cancelled"}
    backend.answers = {
        "camera.discovery.detect": [RUNNING],
        "camera.discovery.detect_status": [RUNNING, cancelled],
        "camera.discovery.detect_cancel": [{"cancelled": True}],
    }
    dlg = _dialog(qtbot)

    def press_stop() -> None:
        assert dlg._discover_btn.text() == "Stop"
        dlg._discover_btn.click()

    backend.hooks["camera.discovery.detect_status"] = press_stop
    dlg._on_discover()
    methods = [c[0] for c in backend.calls]
    assert "camera.discovery.detect_cancel" in methods
    assert backend.calls[methods.index("camera.discovery.detect_cancel")][1] == {"detect_id": "d1"}
    assert dlg._discover_status.text() == "Stopped."
    assert dlg._discover_status.property("tone") == "muted"
    assert dlg._discover_btn.text() == "Load Streams"


def test_the_worker_cancels_when_stopped_and_gives_up_waiting(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    fake = FakeBackend(
        {
            "camera.discovery.detect": [RUNNING],
            "camera.discovery.detect_status": [RUNNING],
            "camera.discovery.detect_cancel": [IpcError(-32602, "That camera check has expired.")],
        }
    )
    monkeypatch.setattr(camera_dialog, "SyncIpcClient", fake.client)
    monkeypatch.setattr(camera_dialog._DetectWorker, "msleep", lambda self, ms: None)
    worker = camera_dialog._DetectWorker(ENDPOINT, HOST, 80, "admin", PASSWORD)
    worker.stop()
    done: list[object] = []
    worker.done.connect(done.append)
    worker.run()
    methods = [c[0] for c in fake.calls]
    assert methods.count("camera.discovery.detect_cancel") == 1
    # The backend never said done: the worker stops waiting after a few polls.
    assert methods.count("camera.discovery.detect_status") == worker.STOP_POLLS
    assert done and isinstance(done[0], dict)


def test_closing_the_dialog_cancels_detection(
    qtbot: object, monkeypatch: pytest.MonkeyPatch
) -> None:
    retired: list[object] = []
    monkeypatch.setattr(camera_dialog, "retire", retired.append)
    monkeypatch.setattr(camera_dialog._DetectWorker, "start", lambda self: None)
    dlg = _dialog(qtbot)
    dlg._on_discover()
    worker = dlg._detect_worker
    assert worker is not None and dlg._discover_btn.text() == "Stop"
    dlg.reject()
    assert worker._stopping
    assert worker in retired
    assert dlg._detect_worker is None


def test_a_rejected_password_is_said_plainly(qtbot: object, backend: FakeBackend) -> None:
    words = (
        "The camera refused that username and password over ONVIF. NeuroWatch sent it once. "
        "Check the username and password. No RTSP port answered either."
    )
    rejected = {
        **RUNNING,
        "status": "done",
        "stage": "finished",
        "outcome": "credentials_rejected",
        "message": words,
        "onvif_rejected": True,
    }
    backend.answers = {
        "camera.discovery.detect": [RUNNING],
        "camera.discovery.detect_status": [rejected],
    }
    dlg = _dialog(qtbot)
    dlg._on_discover()
    assert dlg._discover_status.property("tone") == "error"
    assert dlg._discover_status.text() == words
    assert not dlg._s_main_combo.isEnabled()


def test_nothing_is_added_until_add_camera(qtbot: object, backend: FakeBackend) -> None:
    backend.answers = {"camera.discovery.detect": [FOUND]}
    dlg = _dialog(qtbot)
    dlg._name.setText("Gate")
    dlg._on_discover()
    assert all(not m.startswith("camera.add") for m, _ in backend.calls)
    assert all(m != "camera.discovery.add" for m, _ in backend.calls)
    assert dlg.result() != dlg.DialogCode.Accepted
    cam = dlg.get_config()
    assert cam.url == "rtsp://192.168.1.64:554/Streaming/Channels/101"
    assert cam.sub_url == "rtsp://192.168.1.64:554/Streaming/Channels/102"
    assert cam.username == "admin"
    assert base64.b64decode(cam.password_b64).decode() == PASSWORD
    assert all(PASSWORD not in s.url and "@" not in s.url for s in cam.streams)
    assert [s.url for s in cam.streams] == [cam.url, cam.sub_url]


def test_an_rtsp_result_does_not_turn_the_rtsp_port_into_an_onvif_address(
    qtbot: object, backend: FakeBackend
) -> None:
    backend.answers = {"camera.discovery.detect": [FOUND]}
    dlg = _dialog(qtbot)
    dlg._s_port.setValue(554)
    dlg._on_discover()
    assert dlg.get_config().onvif is None
    # With the unencrypted password allowed, its ONVIF service is assumed on port 80.
    dlg._allow_password_text.setChecked(True)
    assert dlg.get_config().onvif == {
        "device_url": "http://192.168.1.64/onvif/device_service",
        "allow_password_text": True,
    }


def test_onvif_is_not_set_up_when_it_refused_the_password(
    qtbot: object, backend: FakeBackend
) -> None:
    # Found over RTSP after ONVIF refused the password: no ONVIF endpoint,
    # not even the assumed one for the unencrypted password.
    backend.answers = {"camera.discovery.detect": [_found(onvif_rejected=True)]}
    dlg = _dialog(qtbot)
    dlg._on_discover()
    assert dlg.get_config().onvif is None
    dlg._allow_password_text.setChecked(True)
    assert dlg.get_config().onvif is None
    # A camera saved with ONVIF keeps it (the operator set it up).
    saved = {"device_url": "http://192.168.1.64/onvif/device_service"}
    dlg._onvif = saved
    dlg._allow_password_text.setChecked(False)
    assert dlg.get_config().onvif == saved


def test_an_onvif_result_keeps_the_device_url_that_answered(
    qtbot: object, backend: FakeBackend
) -> None:
    device_url = "http://192.168.1.64:8000/onvif/device_service"
    backend.answers = {
        "camera.discovery.detect": [
            _found(method="onvif", onvif_device_url=device_url, brand="HIKVISION")
        ]
    }
    dlg = _dialog(qtbot)
    dlg._s_port.setValue(8554)  # typed: an RTSP port
    dlg._on_discover()
    assert dlg.get_config().onvif == {"device_url": device_url}
    assert dlg._discover_status.text().startswith("Found over ONVIF.")
    # Another address typed afterwards is not this camera.
    dlg._s_host.setText("192.168.1.65")
    assert dlg.get_config().onvif == {"device_url": "http://192.168.1.65:8554/onvif/device_service"}


def _saved_camera_dialog(qtbot: object) -> camera_dialog.AddEditCameraDialog:
    """Editing a camera the recorder has a password saved for (never sent)."""
    camera = CameraConfig.from_dict(
        {
            "id": "cam-gate",
            "name": "Gate",
            "url": "rtsp://192.168.1.64:554/Streaming/Channels/101",
            "username": "admin",
            "has_password": True,
            "onvif": {"device_url": "http://192.168.1.64/onvif/device_service"},
        }
    )
    dlg = camera_dialog.AddEditCameraDialog(camera=camera, ipc_endpoint=ENDPOINT)
    qtbot.addWidget(dlg)  # type: ignore[attr-defined]
    dlg._show_camera_tab("onvif")
    dlg._s_host.setText(HOST)
    return dlg


def test_load_streams_on_a_saved_camera_names_it_instead_of_sending_a_password(
    qtbot: object, backend: FakeBackend
) -> None:
    backend.answers = {"camera.discovery.detect": [FOUND]}
    dlg = _saved_camera_dialog(qtbot)
    dlg._on_discover()
    assert backend.calls[0] == (
        "camera.discovery.detect",
        {"address": HOST, "username": "admin", "password_b64": "", "camera_id": "cam-gate"},
    )
    # Saved without a password: the recorder keeps its own.
    assert "password_b64" not in dlg.get_config().to_dict()
    # A password typed is sent instead of the camera's id.
    backend.calls.clear()
    dlg._pass.setText(PASSWORD)
    dlg._on_discover()
    assert backend.calls[0][1] == {
        "address": HOST,
        "username": "admin",
        "password_b64": base64.b64encode(PASSWORD.encode()).decode(),
    }


def test_an_older_recorder_reads_a_saved_cameras_streams_by_its_id(
    qtbot: object, backend: FakeBackend
) -> None:
    backend.answers = {
        "camera.discovery.detect": [IpcError(-32601, "Method not found")],
        "camera.discovery.lookup": [{"candidate": CANDIDATE}],
        "camera.discovery.profiles": [PROFILES],
    }
    dlg = _saved_camera_dialog(qtbot)
    dlg._on_discover()
    profiles = [params for method, params in backend.calls if method == "camera.discovery.profiles"]
    assert profiles == [
        {"candidate_id": "c1", "username": "admin", "password_b64": "", "camera_id": "cam-gate"}
    ]


def test_a_search_result_still_loads_streams_over_onvif(
    qtbot: object, backend: FakeBackend
) -> None:
    backend.answers = {"camera.discovery.profiles": [PROFILES]}
    dlg = camera_dialog.AddEditCameraDialog(ipc_endpoint=ENDPOINT)
    qtbot.addWidget(dlg)  # type: ignore[attr-defined]
    dlg._on_scan_done(
        {"scan_id": "s1", "status": "complete", "scope": "x", "candidates": [CANDIDATE]}
    )
    dlg._results_table.selectRow(0)
    dlg._use_selected()
    dlg._user.setText("admin")
    dlg._pass.setText(PASSWORD)
    dlg._on_discover()
    assert [m for m, _ in backend.calls] == ["camera.discovery.profiles"]
    assert backend.calls[0][1]["candidate_id"] == "c1"
    assert dlg._s_main_combo.currentText() == "mainStream · 2560×1440"


def test_an_older_recorder_falls_back_to_onvif_only(qtbot: object, backend: FakeBackend) -> None:
    backend.answers = {
        "camera.discovery.detect": [IpcError(-32601, "Method not found")],
        "camera.discovery.lookup": [{"candidate": CANDIDATE}],
        "camera.discovery.profiles": [PROFILES],
    }
    dlg = _dialog(qtbot)
    dlg._on_discover()
    assert [m for m, _ in backend.calls] == [
        "camera.discovery.detect",
        "camera.discovery.lookup",
        "camera.discovery.profiles",
    ]
    assert dlg._s_main_combo.currentText() == "mainStream · 2560×1440"


def test_the_password_never_appears_in_labels_logs_or_status_calls(
    qtbot: object, backend: FakeBackend, caplog: pytest.LogCaptureFixture
) -> None:
    caplog.set_level(logging.DEBUG)
    secret_b64 = base64.b64encode(PASSWORD.encode()).decode()
    backend.answers = {
        "camera.discovery.detect": [RUNNING],
        "camera.discovery.detect_status": [RUNNING, FOUND],
    }
    dlg = _dialog(qtbot)
    dlg._on_discover()
    # A failed check too.
    backend.answers = {
        "camera.discovery.detect": [RUNNING],
        "camera.discovery.detect_status": [
            {**RUNNING, "status": "done", "outcome": "credentials_rejected"}
        ],
    }
    dlg._on_discover()
    texts: list[str] = []
    for label in dlg.findChildren(QLabel):
        texts += [label.text(), label.toolTip()]
    for combo in dlg.findChildren(QComboBox):
        texts += [combo.itemText(i) for i in range(combo.count())]
        texts.append(combo.toolTip())
    texts += [record.getMessage() for record in caplog.records]
    for text in texts:
        assert PASSWORD not in text and secret_b64 not in text, text
    starts = [params for method, params in backend.calls if method == "camera.discovery.detect"]
    others = [params for method, params in backend.calls if method != "camera.discovery.detect"]
    assert all(params["password_b64"] == secret_b64 for params in starts)
    assert all(PASSWORD not in str(p) and secret_b64 not in str(p) for p in others)
    assert any("Camera detection started" in r.getMessage() for r in caplog.records)


def test_manual_stream_urls_are_unchanged(qtbot: object) -> None:
    dlg = camera_dialog.AddEditCameraDialog(ipc_endpoint=ENDPOINT)
    qtbot.addWidget(dlg)  # type: ignore[attr-defined]
    dlg._show_camera_tab("urls")
    dlg._name.setText("Door")
    dlg._a_url.setText(f"rtsp://admin:{PASSWORD}@10.0.0.9:554/stream1")
    dlg._a_sub_url.setText("rtsp://10.0.0.9:554/stream2")
    cam = dlg.get_config()
    assert (cam.url, cam.sub_url) == ("rtsp://10.0.0.9:554/stream1", "rtsp://10.0.0.9:554/stream2")
    assert cam.username == "admin"
    assert base64.b64decode(cam.password_b64).decode() == PASSWORD
    assert cam.onvif is None
    assert cam.streams == []  # main and sub only: their built-in options cover them


def test_a_refused_check_shows_the_recorders_words(qtbot: object, backend: FakeBackend) -> None:
    busy = "Another camera is being checked; wait for it to finish."
    backend.answers = {"camera.discovery.detect": [IpcError(-32602, busy)]}
    dlg = _dialog(qtbot)
    dlg._on_discover()
    assert dlg._discover_status.text() == busy
    assert dlg._discover_status.property("tone") == "error"
    assert dlg._discover_btn.text() == "Load Streams" and dlg._discover_btn.isEnabled()
