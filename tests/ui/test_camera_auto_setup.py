"""Add Camera: live step-by-step progress, brand help (password hints,
cloud-only notices, next steps), turning a Reolink or EZVIZ camera's RTSP on
after a confirmation, a search result checked at RTSP addresses when ONVIF
does not answer, and the stream's audio and PTZ. A fake client stands in for
the backend."""

from __future__ import annotations

import base64
import re
from pathlib import Path

import pytest
from test_camera_detect import (
    CANDIDATE,
    ENDPOINT,
    FOUND,
    HOST,
    PASSWORD,
    PROFILES,
    RUNNING,
    FakeBackend,
    _dialog,
)

from neurowatch.dialogs import camera_dialog
from neurowatch.ipc.sync_client import IpcError
from neurowatch.models import camera_brands
from neurowatch.models.discovery import (
    AutoEnableOffer,
    DetectStatus,
    ProgressStep,
    SetupStatus,
    StreamChoice,
    audio_text,
    media_summary,
    onvif_failure_may_fall_back,
    setup_outcome_text,
)
from neurowatch.widgets.setup_progress import SetupProgress

REPO = Path(__file__).resolve().parents[2]

STEPS = [
    {"id": "reach", "label": "Reaching the camera", "status": "ok", "detail": "It answers"},
    {"id": "identify", "label": "Identifying the maker", "status": "ok", "detail": "Reolink"},
    {
        "id": "onvif",
        "label": "Asking over ONVIF",
        "status": "failed",
        "detail": "No answer on 80, 8000, 2020",
        "hint": "Turn ONVIF on in the camera's settings.",
    },
    {"id": "rtsp_ports", "label": "Looking for the RTSP port", "status": "running"},
    {"id": "rtsp_paths", "label": "Trying stream addresses", "status": "pending"},
]

NO_RTSP = {
    **RUNNING,
    "status": "done",
    "stage": "finished",
    "outcome": "no_rtsp_port",
    "message": "No RTSP port answered (tried 554, 8554). Its RTSP may be turned off.",
    "open_ports": [],
    "brand_id": "reolink",
    "steps": [
        *STEPS[:3],
        {
            "id": "rtsp_ports",
            "label": "Looking for the RTSP port",
            "status": "failed",
            "detail": "None of 554, 8554 answered",
        },
        {"id": "rtsp_paths", "label": "Trying stream addresses", "status": "skipped"},
    ],
    "auto_enable": {
        "brand": "reolink",
        "label": "Reolink",
        "confirmed": True,
        "how": "its sign-in page",
    },
}

SETUP_RUNNING = {
    "setup_id": "u1",
    "status": "running",
    "brand": "reolink",
    "label": "Reolink",
    "message": "Signing in…",
    "steps": [
        {"id": "connect", "label": "Connecting", "status": "ok", "detail": "HTTPS"},
        {"id": "sign_in", "label": "Signing in", "status": "running"},
    ],
    "outcome": None,
    "rtsp_ready": False,
    "rtsp_port": None,
    "sign_ins_unaccepted": 0,
}

SETUP_DONE = {
    **SETUP_RUNNING,
    "status": "done",
    "outcome": "enabled",
    "message": "RTSP and ONVIF are on. Loading the streams…",
    "steps": [
        {"id": s, "label": s.title(), "status": "ok"}
        for s in ("connect", "sign_in", "read", "enable", "wait")
    ],
    "rtsp_ready": True,
    "rtsp_port": 554,
}

AUDIO_FOUND = {
    **FOUND,
    "candidate": {**FOUND["candidate"], "ptz_supported": True},
    "streams": [
        {**FOUND["streams"][0], "audio_codec": "AAC", "audio_sample_rate": 16000},
        FOUND["streams"][1],
    ],
}


@pytest.fixture
def backend(monkeypatch: pytest.MonkeyPatch) -> FakeBackend:
    fake = FakeBackend({})
    monkeypatch.setattr(camera_dialog, "SyncIpcClient", fake.client)
    for worker in (camera_dialog._DetectWorker, camera_dialog._SetupWorker):
        monkeypatch.setattr(worker, "start", lambda self: self.run())
        monkeypatch.setattr(worker, "msleep", lambda self, ms: None)
    monkeypatch.setattr(camera_dialog._StreamsWorker, "start", lambda self: self.run())
    return fake


class Confirmations:
    """Stands in for the confirmation box: records each one, answers ``answer``."""

    def __init__(self) -> None:
        self.answer = True
        self.asked: list[dict] = []

    def __call__(self, parent: object, title: str, text: str, **kw: object) -> bool:
        self.asked.append({"title": title, "text": text, **kw})
        return self.answer


@pytest.fixture
def confirmations(monkeypatch: pytest.MonkeyPatch) -> Confirmations:
    confirm = Confirmations()
    monkeypatch.setattr(camera_dialog, "confirm_action", confirm)
    return confirm


def _methods(backend: FakeBackend) -> list[str]:
    return [m for m, _ in backend.calls]


# ---------------------------------------------------------------------------
# Brand registry
# ---------------------------------------------------------------------------


def test_every_maker_the_recorder_identifies_has_help() -> None:
    source = (REPO / "crates/nw-backend/src/discovery/setup/brands.rs").read_text()
    table = source.split("pub(crate) static BRANDS", 1)[1].split("];", 1)[0]
    ids = set(re.findall(r'id: "([a-z_]+)"', table)) | set(
        re.findall(r'brand\(\s*"([a-z_]+)"', table)
    )
    assert len(ids) >= 24
    missing = ids - set(camera_brands.BRANDS)
    assert not missing, missing
    auto = {g.brand_id for g in camera_brands.BRANDS.values() if g.auto_enable}
    assert auto == {"reolink", "ezviz"}


def test_password_hints_name_the_right_password() -> None:
    ezviz = camera_brands.guide("ezviz")
    assert ezviz is not None and ezviz.username == "admin"
    assert "verification code" in ezviz.summary and "not your EZVIZ account" in ezviz.summary
    assert "DP2C" in ezviz.notice
    tapo = camera_brands.guide("tapo")
    assert tapo is not None and "Camera Account" in tapo.summary
    assert "not your TP-Link ID" in tapo.summary and "C425" in tapo.notice
    imou = camera_brands.guide("imou")
    assert imou is not None and "safety code" in imou.summary
    reolink = camera_brands.guide("reolink")
    assert reolink is not None and "Argus" in reolink.notice and "Home Hub" in reolink.notice
    unifi = camera_brands.guide("ubiquiti")
    assert unifi is not None and any("rtsps://" in s and ":7441" in s for s in unifi.enable_steps)
    for cloud in ("kasa", "wyze", "xiaomi", "tuya", "ezviz_doorbell", "reolink_battery"):
        guide = camera_brands.guide(cloud)
        assert guide is not None and guide.tier == 3 and guide.notice, cloud


def test_a_maker_or_model_name_finds_its_guide() -> None:
    def found(name: str) -> str | None:
        guide = camera_brands.guide_for_name(name)
        return guide.brand_id if guide else None

    assert found("CS-C6N-A0-1C2WFR") == "ezviz"
    assert found("HIKVISION DS-2CD2143G2-I") == "hikvision"
    assert found("TP-Link VIGI C340") == "tplink_vigi"
    assert found("TP-Link Kasa KC410S") == "kasa"
    assert found("TP-LINK C200") == "tapo"
    assert found("Samsung Techwin") == "hanwha"
    assert found("") is None and found("Acme") is None
    ids = [i for i, _ in camera_brands.choices()]
    assert ids == list(camera_brands.BRANDS)


def test_next_steps_follow_the_outcome() -> None:
    ezviz = camera_brands.guide("ezviz")
    login = camera_brands.troubleshooting_for(ezviz, "credentials_rejected")
    assert "verification code" in login[0]
    no_port = camera_brands.troubleshooting_for(ezviz, "no_rtsp_port")
    assert any("Local Service Settings" in t for t in no_port)
    assert camera_brands.troubleshooting_for(camera_brands.guide("wyze"), "no_rtsp_port") == [
        camera_brands.BRANDS["wyze"].notice
    ]
    assert camera_brands.troubleshooting_for(None, "no_rtsp_port") == []


# ---------------------------------------------------------------------------
# Models
# ---------------------------------------------------------------------------


def test_steps_offers_and_setup_statuses_tolerate_odd_fields() -> None:
    status = DetectStatus.from_dict(NO_RTSP)
    assert [s.status for s in status.steps] == ["ok", "ok", "failed", "failed", "skipped"]
    assert status.steps[2].hint == "Turn ONVIF on in the camera's settings."
    assert status.brand_id == "reolink"
    assert status.auto_enable == AutoEnableOffer("reolink", "Reolink", True, "its sign-in page")
    odd = DetectStatus.from_dict(
        {
            "status": "done",
            "steps": [{"id": "x", "status": "exploded"}, "nope"],
            "auto_enable": {"brand": "acme"},
        }
    )
    assert odd.steps == (ProgressStep("x", "", "pending"),) and odd.auto_enable is None
    done = SetupStatus.from_dict(SETUP_DONE)
    assert not done.running and done.turned_on and done.rtsp_port == 554
    assert setup_outcome_text(done) == ("success", SETUP_DONE["message"])
    refused = SetupStatus.from_dict(
        {
            **SETUP_DONE,
            "outcome": "credentials_rejected",
            "message": "The camera refused that password.",
            "hint": "Use the 6-letter verification code.",
        }
    )
    assert not refused.turned_on
    assert setup_outcome_text(refused) == (
        "error",
        "The camera refused that password. Use the 6-letter verification code.",
    )
    assert setup_outcome_text(SetupStatus.from_dict({**SETUP_DONE, "outcome": "cancelled"})) == (
        "muted",
        "Stopped.",
    )


def test_audio_and_ptz_are_said_plainly() -> None:
    assert audio_text("AAC", 16000) == "AAC, 16 kHz"
    assert audio_text("G.711 u-law", 8000) == "G.711 u-law, 8 kHz"
    assert audio_text("AAC", 22050) == "AAC, 22.1 kHz"
    assert audio_text("Opus", None) == "Opus"
    assert audio_text(None, 8000) == "No audio"
    stream = StreamChoice.from_dict(AUDIO_FOUND["streams"][0])
    assert (stream.audio_codec, stream.audio_sample_rate) == ("AAC", 16000)
    assert media_summary(stream, True) == "Audio: AAC, 16 kHz · PTZ: Supported"
    assert media_summary(stream, None).endswith("PTZ: Unknown (the camera did not answer ONVIF)")


def test_a_refused_password_is_never_retried_at_rtsp_addresses() -> None:
    assert onvif_failure_may_fall_back("The camera did not answer ONVIF in time")
    assert not onvif_failure_may_fall_back("The camera refused that username and password.")
    assert not onvif_failure_may_fall_back("Not Authorized")


# ---------------------------------------------------------------------------
# The progress list
# ---------------------------------------------------------------------------


def test_the_progress_list_shows_each_step_and_reuses_its_rows(qtbot: object) -> None:
    widget = SetupProgress()
    qtbot.addWidget(widget)  # type: ignore[attr-defined]
    assert widget.steps() == () and widget.isHidden()
    steps = DetectStatus.from_dict({"status": "running", "steps": STEPS}).steps
    widget.set_steps(steps)
    assert widget.row_texts() == [
        "✓ Reaching the camera — It answers",
        "✓ Identifying the maker — Reolink",
        "✕ Asking over ONVIF — No answer on 80, 8000, 2020",
        "◌ Looking for the RTSP port…",
        "○ Trying stream addresses",
    ]
    assert widget.hints() == ["Turn ONVIF on in the camera's settings."]
    assert widget.current() == steps[3]
    rows = list(widget._rows)
    widget.set_steps(steps[:2])
    assert widget._rows == rows and len(widget.row_texts()) == 2
    assert widget._rows[0].mark.property("tone") == "success"
    assert not widget._rows[2].text.isVisibleTo(widget)
    widget.clear()
    assert widget.steps() == () and widget.current() is None


# ---------------------------------------------------------------------------
# The dialog
# ---------------------------------------------------------------------------


def test_steps_are_shown_live_while_a_camera_is_checked(
    qtbot: object, backend: FakeBackend
) -> None:
    seen: list[list[str]] = []
    dlg = _dialog(qtbot)
    running = {**RUNNING, "steps": STEPS, "brand_id": "reolink"}
    backend.answers = {
        "camera.discovery.detect": [running],
        "camera.discovery.detect_status": [running, {**FOUND, "steps": STEPS[:2]}],
    }
    backend.hooks["camera.discovery.detect_status"] = lambda: seen.append(
        dlg._setup_progress.row_texts()
    )
    dlg._on_discover()
    assert seen and seen[0][3] == "◌ Looking for the RTSP port…"
    assert dlg._setup_progress.row_texts() == [
        "✓ Reaching the camera — It answers",
        "✓ Identifying the maker — Reolink",
    ]
    # The identified maker's password hint appears by itself.
    assert dlg._brand_hint.text().startswith("Identified as Reolink.")
    assert "not your Reolink cloud account" in dlg._brand_hint.text()


def test_no_rtsp_port_on_a_reolink_offers_to_turn_it_on_after_confirming(
    qtbot: object, backend: FakeBackend, confirmations: Confirmations
) -> None:
    backend.answers = {
        "camera.discovery.detect": [NO_RTSP],
        "camera.setup.start": [SETUP_RUNNING],
        "camera.setup.status": [SETUP_DONE],
    }
    dlg = _dialog(qtbot)
    dlg._on_discover()
    assert dlg._discover_status.property("tone") == "error"
    assert dlg._auto_enable_row.isVisibleTo(dlg)
    assert dlg._auto_enable_btn.text() == "Enable RTSP/ONVIF on this Reolink camera"
    assert "Server Settings" in dlg._next_steps.text()

    # Declined: nothing is sent to the camera.
    confirmations.answer = False
    dlg._auto_enable_btn.click()
    assert "camera.setup.start" not in _methods(backend)
    asked = confirmations.asked[0]
    assert asked["text"] == (
        f"This will sign in to your Reolink camera at {HOST} and turn on its local RTSP and "
        "ONVIF ports. Other camera settings will not be changed."
    )
    assert asked["confirm_text"] == "Turn On"

    # Confirmed: the setup runs in the background, then Load Streams again.
    confirmations.answer = True
    backend.answers["camera.discovery.detect"] = [AUDIO_FOUND]
    dlg._auto_enable_btn.click()
    methods = _methods(backend)
    start = backend.calls[methods.index("camera.setup.start")][1]
    assert start == {
        "address": HOST,
        "brand": "reolink",
        "confirmed": True,
        "username": "admin",
        "password_b64": base64.b64encode(PASSWORD.encode()).decode(),
    }
    assert methods[methods.index("camera.setup.start") :] == [
        "camera.setup.start",
        "camera.setup.status",
        "camera.discovery.detect",
    ]
    status_params = backend.calls[methods.index("camera.setup.status")][1]
    assert status_params == {"setup_id": "u1"}
    assert dlg._setup_worker is None and dlg._discover_btn.isEnabled()
    assert not dlg._auto_enable_row.isVisibleTo(dlg)
    assert dlg._s_main_combo.isEnabled() and "Found over RTSP" in dlg._discover_status.text()


def test_a_refused_setup_says_which_password_to_use(
    qtbot: object, backend: FakeBackend, confirmations: Confirmations
) -> None:
    ezviz_no_rtsp = {
        **NO_RTSP,
        "brand_id": "ezviz",
        "auto_enable": {"brand": "ezviz", "label": "EZVIZ", "confirmed": False},
    }
    refused = {
        **SETUP_DONE,
        "brand": "ezviz",
        "label": "EZVIZ",
        "outcome": "credentials_rejected",
        "message": "The camera refused that password at its local sign-in.",
        "hint": "Use the user name admin and the 6-letter verification code on the label.",
        "steps": [
            {"id": "connect", "label": "Connecting", "status": "ok"},
            {
                "id": "sign_in",
                "label": "Signing in",
                "status": "failed",
                "hint": "Use the verification code.",
            },
        ],
    }
    backend.answers = {
        "camera.discovery.detect": [ezviz_no_rtsp],
        "camera.setup.start": [refused],
    }
    dlg = _dialog(qtbot)
    dlg._on_discover()
    assert dlg._auto_enable_btn.text() == "Enable RTSP on this EZVIZ camera"
    dlg._auto_enable_btn.click()
    assert "(port 8000)" in confirmations.asked[0]["text"]
    assert backend.calls[-1][1]["brand"] == "ezviz"
    assert "camera.discovery.detect" not in _methods(backend)[1:]
    assert dlg._discover_status.property("tone") == "error"
    assert "verification code" in dlg._discover_status.text()
    assert dlg._setup_progress.hints() == ["Use the verification code."]
    assert "verification code" in dlg._next_steps.text()
    # The offer stays for another try.
    assert dlg._auto_enable_row.isVisibleTo(dlg)
    assert dlg._auto_enable_btn.text() == "Enable RTSP on this EZVIZ camera"


def test_turning_rtsp_on_needs_a_username_first(
    qtbot: object, backend: FakeBackend, confirmations: Confirmations
) -> None:
    backend.answers = {"camera.discovery.detect": [NO_RTSP]}
    dlg = _dialog(qtbot)
    dlg._on_discover()
    dlg._user.setText("")
    dlg._auto_enable_btn.click()
    assert not confirmations.asked
    assert "camera.setup.start" not in _methods(backend)
    assert dlg._discover_status.property("tone") == "warning"
    assert "username and password first" in dlg._discover_status.text()


def test_a_maker_picked_by_hand_gives_its_hint_and_offer(
    qtbot: object, backend: FakeBackend
) -> None:
    plain = {**NO_RTSP, "brand_id": None, "auto_enable": None}
    backend.answers = {"camera.discovery.detect": [plain]}
    dlg = _dialog(qtbot)
    dlg._on_discover()
    assert not dlg._auto_enable_row.isVisibleTo(dlg) and not dlg._next_steps.text()
    dlg._brand_combo.setCurrentIndex(dlg._brand_combo.findData("ezviz"))
    assert "verification code" in dlg._brand_hint.text()
    assert not dlg._brand_hint.text().startswith("Identified")
    dlg._on_discover()
    assert dlg._auto_enable_btn.text() == "Enable RTSP on this EZVIZ camera"
    # A cloud-only maker is said up front, as a warning.
    dlg._brand_combo.setCurrentIndex(dlg._brand_combo.findData("wyze"))
    assert dlg._brand_hint.property("tone") == "warning"
    assert "no standard local RTSP" in dlg._brand_hint.text()
    dlg._brand_combo.setCurrentIndex(0)
    assert not dlg._brand_hint.isVisibleTo(dlg)


def test_stopping_a_setup_cancels_it_and_closing_retires_it(
    qtbot: object,
    backend: FakeBackend,
    monkeypatch: pytest.MonkeyPatch,
    confirmations: Confirmations,
) -> None:
    stopped = {**SETUP_RUNNING, "status": "done", "outcome": "cancelled", "message": ""}
    backend.answers = {
        "camera.discovery.detect": [NO_RTSP],
        "camera.setup.start": [SETUP_RUNNING],
        "camera.setup.status": [SETUP_RUNNING, stopped],
        "camera.setup.cancel": [{"cancelled": True}],
    }
    dlg = _dialog(qtbot)
    dlg._on_discover()

    def press_stop() -> None:
        assert dlg._auto_enable_btn.text() == "Stop" and not dlg._discover_btn.isEnabled()
        dlg._auto_enable_btn.click()

    backend.hooks["camera.setup.status"] = press_stop
    dlg._auto_enable_btn.click()
    methods = _methods(backend)
    assert backend.calls[methods.index("camera.setup.cancel")][1] == {"setup_id": "u1"}
    assert dlg._discover_status.text() == "Stopped."
    assert dlg._auto_enable_btn.text() == "Enable RTSP/ONVIF on this Reolink camera"

    retired: list[object] = []
    monkeypatch.setattr(camera_dialog, "retire", retired.append)
    monkeypatch.setattr(camera_dialog._SetupWorker, "start", lambda self: None)
    dlg._auto_enable_btn.click()
    worker = dlg._setup_worker
    assert worker is not None
    dlg.reject()
    assert worker._stopping and worker in retired and dlg._setup_worker is None


def test_the_password_never_appears_in_setup_labels_or_status_calls(
    qtbot: object, backend: FakeBackend, confirmations: Confirmations
) -> None:
    backend.answers = {
        "camera.discovery.detect": [NO_RTSP],
        "camera.setup.start": [SETUP_RUNNING],
        "camera.setup.status": [SETUP_RUNNING, {**SETUP_DONE, "outcome": "enabled_not_ready"}],
    }
    dlg = _dialog(qtbot)
    dlg._on_discover()
    dlg._auto_enable_btn.click()
    encoded = base64.b64encode(PASSWORD.encode()).decode()
    for method, params in backend.calls:
        if method != "camera.setup.start" and method != "camera.discovery.detect":
            assert PASSWORD not in str(params) and encoded not in str(params)
    shown = " ".join(
        [dlg._discover_status.text(), dlg._next_steps.text(), *dlg._setup_progress.row_texts()]
    )
    assert PASSWORD not in shown
    # Changed but the port is not open yet: no automatic reload, a warning.
    assert dlg._discover_status.property("tone") == "warning"
    assert _methods(backend).count("camera.discovery.detect") == 1


def test_a_search_result_without_onvif_is_checked_at_rtsp_addresses(
    qtbot: object, backend: FakeBackend
) -> None:
    backend.answers = {
        "camera.discovery.profiles": [IpcError(-32602, "The camera did not answer ONVIF in time")],
        "camera.discovery.detect": [FOUND],
    }
    dlg = camera_dialog.AddEditCameraDialog(ipc_endpoint=ENDPOINT)
    qtbot.addWidget(dlg)  # type: ignore[attr-defined]
    dlg._on_scan_done(
        {"scan_id": "s1", "status": "complete", "scope": "x", "candidates": [CANDIDATE]}
    )
    dlg._results_table.selectRow(0)
    dlg._use_selected()
    # The search result names its maker: its password hint shows at once.
    assert "activated" in dlg._brand_hint.text()
    dlg._user.setText("admin")
    dlg._pass.setText(PASSWORD)
    dlg._on_discover()
    assert _methods(backend) == ["camera.discovery.profiles", "camera.discovery.detect"]
    assert backend.calls[1][1]["address"] == HOST
    assert "Found over RTSP" in dlg._discover_status.text()

    # A refused password is not sent again at the RTSP addresses.
    backend.calls.clear()
    backend.answers["camera.discovery.profiles"] = [
        IpcError(-32602, "The camera refused that username and password.")
    ]
    dlg._on_discover()
    assert _methods(backend) == ["camera.discovery.profiles"]
    assert dlg._discover_status.property("tone") == "error"


def test_the_main_streams_audio_and_ptz_are_shown(qtbot: object, backend: FakeBackend) -> None:
    backend.answers = {"camera.discovery.detect": [AUDIO_FOUND]}
    dlg = _dialog(qtbot)
    assert not dlg._media_info.isVisibleTo(dlg)
    dlg._on_discover()
    assert dlg._media_info.text() == "Audio: AAC, 16 kHz · PTZ: Supported"
    assert dlg._media_info.isVisibleTo(dlg)
    # Over ONVIF: the profile's audio, and PTZ from the same reply.
    profiles = {
        **PROFILES,
        "candidate": {**PROFILES["candidate"], "ptz_supported": False},
        "streams": [
            PROFILES["streams"][0],
            {**PROFILES["streams"][1], "audio_codec": "G.711 u-law", "audio_sample_rate": 8000},
        ],
    }
    backend.answers = {"camera.discovery.profiles": [profiles]}
    dlg._on_discover_done(profiles)
    assert dlg._media_info.text() == "Audio: G.711 u-law, 8 kHz · PTZ: Not supported"
    # Streams saved with a camera say nothing they do not know.
    dlg._show_stream_choices([], None, None)
    assert not dlg._media_info.isVisibleTo(dlg)


def test_the_make_picker_says_what_might_not_work() -> None:
    from neurowatch.models.camera_brands import choices

    labels = dict(choices())
    assert labels["wyze"] == "Wyze (might not be supported)"
    assert labels["eufy"] == "Eufy (turn on in its app first)"
    assert not any("cloud" in label.lower() for label in labels.values()), (
        "not to be taken for NeuroWatch Cloud"
    )
