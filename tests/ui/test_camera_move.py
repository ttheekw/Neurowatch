"""A camera found again after its IP address changed: the suggestion banner
(Update Address, Dismiss), "Find Camera" on an offline camera, and the
"Auto-follow IP address changes" choice in the camera dialog."""

from __future__ import annotations

import threading
from typing import Any

import pytest

from neurowatch.ipc.sync_client import IpcError
from neurowatch.models import alerts, event_sources, events
from neurowatch.models.camera import CameraConfig
from neurowatch.models.camera_move import (
    AUTO_FOLLOW_TEXT,
    FIND_ACTION_TEXT,
    METHOD_APPLY,
    METHOD_DISMISS,
    METHOD_FIND,
    AppliedMove,
    FindResult,
    MoveList,
    MoveSuggestion,
    can_find,
    find_summary,
    network_ipv4,
)
from neurowatch.models.discovery import Candidate
from neurowatch.widgets import event_icons
from neurowatch.widgets.camera_move_notice import CameraMoveController, CameraMoveNotice

LOBBY = {
    "camera_id": "cam-lobby",
    "camera_name": "Lobby",
    "old_ip": "192.168.1.20",
    "new_ip": "192.168.1.80",
    "matched_by": "serial_and_mac",
    "detected_at": 1_000,
}
GATE = {
    "camera_id": "cam-gate",
    "camera_name": "Gate",
    "old_ip": "192.168.1.21",
    "new_ip": "192.168.1.81",
    "matched_by": "mac",
    "detected_at": 2_000,
}


def _list(*pending: dict[str, Any], revision: int = 0, moved: list | None = None) -> dict:
    return {"pending": list(pending), "moved": moved or [], "revision": revision}


# ---------------------------------------------------------------------------
# The wire types
# ---------------------------------------------------------------------------


def test_a_suggestion_reads_as_the_recorder_asks_it() -> None:
    suggestion = MoveSuggestion.from_dict(LOBBY)
    assert suggestion is not None
    assert suggestion.prompt() == "Camera 'Lobby' moved to 192.168.1.80. Update address?"
    assert suggestion.key == ("cam-lobby", "192.168.1.80")
    assert "serial number and MAC address" in suggestion.detail()
    assert "192.168.1.20" in suggestion.detail()


def test_malformed_suggestions_are_left_out() -> None:
    moves = MoveList.from_dict(
        _list(
            LOBBY,
            {**GATE, "new_ip": "not-an-address"},
            {**GATE, "camera_id": ""},
            "junk",  # type: ignore[arg-type]
            revision=4,
        )
    )
    assert [s.camera_id for s in moves.pending] == ["cam-lobby"]
    assert moves.revision == 4
    assert MoveList.from_dict(None) == MoveList()
    assert MoveList.from_dict({"pending": 3, "revision": -1}) == MoveList()


def test_moves_made_describe_themselves_like_the_event() -> None:
    by_hand = AppliedMove.from_dict({**LOBBY, "automatic": False, "at": 5})
    automatic = AppliedMove.from_dict({**LOBBY, "automatic": True, "at": 5})
    assert by_hand is not None and automatic is not None
    assert by_hand.describe() == "Camera 'Lobby' moved from 192.168.1.20 to 192.168.1.80"
    assert automatic.describe() == "Camera 'Lobby' moved to 192.168.1.80 (updated automatically)"


@pytest.mark.parametrize(
    ("status", "kind"),
    [
        ("found", "info"),
        ("updated", "success"),
        ("ambiguous", "warning"),
        ("auth_refused", "warning"),
        ("not_found", "info"),
        ("no_identity", "info"),
        ("unverified", "warning"),
    ],
)
def test_every_find_outcome_is_understood(status: str, kind: str) -> None:
    result = FindResult.from_dict({"status": status, "camera_id": "c1", "message": ""})
    assert result is not None
    assert result.kind == kind
    assert find_summary(result, "Lobby")  # a sentence even without the recorder's
    assert FindResult.from_dict({"status": "exploded", "camera_id": "c1"}) is None


def test_the_recorders_find_message_is_shown_as_sent() -> None:
    result = FindResult.from_dict(
        {
            "status": "found",
            "camera_id": "c1",
            "message": "Found at 10.0.0.9.",
            "new_ip": "10.0.0.9",
            "matched_by": "serial",
        }
    )
    assert result is not None and result.suggests and not result.moved
    assert find_summary(result, "Lobby") == "Found at 10.0.0.9."


@pytest.mark.parametrize(
    ("url", "ip"),
    [
        ("rtsp://admin:pw@192.168.1.20:554/Streaming/101", "192.168.1.20"),
        ("rtsps://10.0.0.5/main", "10.0.0.5"),
        ("http://10.0.0.6/snapshot", "10.0.0.6"),
        ("rtsp://camera.local/main", ""),
        ("rtsp://[fe80::1]/main", ""),
        ("v4l2:///dev/video0", ""),
        ("", ""),
    ],
)
def test_only_cameras_at_an_ipv4_address_can_be_found(url: str, ip: str) -> None:
    assert network_ipv4(url) == ip
    assert can_find(url, "offline") is bool(ip)


def test_a_streaming_camera_offers_no_search() -> None:
    url = "rtsp://192.168.1.20/main"
    assert not can_find(url, "streaming")
    assert not can_find(url, "connecting")
    for state in ("offline", "reconnecting", "unauthorized", "certificate_changed", "error"):
        assert can_find(url, state)


def test_camera_moved_is_listed_with_every_event_kind() -> None:
    kind = "camera_moved"
    assert events.EVENT_LABELS[kind] == "Camera address changed"
    assert kind in events.EVENT_COLORS
    assert kind in events.SYSTEM_KINDS
    assert kind not in events.PLAYBACK_KINDS
    assert kind not in events.END_LABELS  # an instant: its end is no news
    assert alerts.KIND_LABELS[kind] == "Camera address changed"
    groups = {k: g for k, _n, g in event_sources._FALLBACK_KINDS}
    assert groups[kind] == event_sources.GROUP_RECORDER
    assert kind in event_icons._GLYPHS


# ---------------------------------------------------------------------------
# The camera model
# ---------------------------------------------------------------------------


def test_auto_follow_is_off_by_default_and_always_sent() -> None:
    cam = CameraConfig.from_dict({"id": "c1", "url": "rtsp://10.0.0.5/main"})
    assert cam.auto_follow_ip is False
    assert cam.to_dict()["auto_follow_ip"] is False
    cam.auto_follow_ip = True
    assert CameraConfig.from_dict(cam.to_dict()).auto_follow_ip is True
    # Only a real true turns it on.
    assert CameraConfig.from_dict({"id": "c1", "auto_follow_ip": "yes"}).auto_follow_ip is False


def test_the_hardware_identity_is_kept_clean_and_left_out_when_empty() -> None:
    cam = CameraConfig.from_dict(
        {
            "id": "c1",
            "hardware": {"serial": " SN-1234 ", "mac": "aa:bb:cc:dd:ee:ff", "model": 7},
        }
    )
    assert cam.hardware == {"serial": "SN-1234", "mac": "aa:bb:cc:dd:ee:ff"}
    assert cam.to_dict()["hardware"] == cam.hardware
    plain = CameraConfig.from_dict({"id": "c2", "hardware": {"serial": "  "}})
    assert plain.hardware is None
    assert "hardware" not in plain.to_dict()


# ---------------------------------------------------------------------------
# The banner
# ---------------------------------------------------------------------------


def _suggestions(*raw: dict[str, Any]) -> list[MoveSuggestion]:
    return [s for s in (MoveSuggestion.from_dict(r) for r in raw) if s is not None]


def test_the_banner_asks_about_the_oldest_suggestion_and_hides_when_none(qtbot) -> None:
    notice = CameraMoveNotice()
    qtbot.addWidget(notice)
    assert notice.isHidden()
    notice.set_pending(_suggestions(GATE, LOBBY))
    assert not notice.isHidden()
    assert notice.text() == "Camera 'Lobby' moved to 192.168.1.80. Update address?"
    assert notice._more.text() == "+1 more"
    assert notice.update_button.text() == "Update Address"
    assert notice.dismiss_button.text() == "Dismiss"
    notice.set_pending([])
    assert notice.isHidden()
    assert notice.shown is None


def test_the_banner_buttons_answer_the_suggestion_shown(qtbot) -> None:
    notice = CameraMoveNotice()
    qtbot.addWidget(notice)
    notice.set_pending(_suggestions(LOBBY))
    with qtbot.waitSignal(notice.apply_requested, timeout=500) as applied:
        notice.update_button.click()
    assert applied.args == ["cam-lobby", "192.168.1.80"]
    with qtbot.waitSignal(notice.dismiss_requested, timeout=500) as dismissed:
        notice.dismiss_button.click()
    assert dismissed.args == ["cam-lobby", "192.168.1.80"]
    notice.set_busy(True)
    assert not notice.update_button.isEnabled()
    assert not notice.dismiss_button.isEnabled()


def test_the_banner_says_a_search_runs_while_nothing_waits(qtbot) -> None:
    notice = CameraMoveNotice()
    qtbot.addWidget(notice)
    notice.set_searching(["Lobby"])
    assert not notice.isHidden()
    assert notice.text() == "Searching the network for 'Lobby'…"
    assert notice.update_button.isHidden()
    notice.set_pending(_suggestions(GATE))
    assert notice.text().startswith("Camera 'Gate' moved")
    assert not notice.update_button.isHidden()
    notice.set_pending([])
    assert notice.text() == "Searching the network for 'Lobby'…"
    notice.set_searching([])
    assert notice.isHidden()


# ---------------------------------------------------------------------------
# The controller: answers and searches on workers
# ---------------------------------------------------------------------------


class _Recorder:
    """Answers relocate calls as scripted, from the worker's thread."""

    def __init__(self) -> None:
        self.calls: list[tuple[str, dict[str, Any], float]] = []
        self.answers: dict[str, Any] = {}
        self.lock = threading.Lock()

    def __call__(self, method: str, body: dict[str, Any], timeout: float) -> Any:
        with self.lock:
            self.calls.append((method, dict(body), timeout))
        answer = self.answers.get(method)
        if isinstance(answer, Exception):
            raise answer
        return answer


class _Rig:
    def __init__(self, qtbot) -> None:
        self.qtbot = qtbot
        self.notice = CameraMoveNotice()
        qtbot.addWidget(self.notice)
        self.recorder = _Recorder()
        self.reloads = 0
        self.messages: list[tuple[str, str, str]] = []
        # Owned by a widget, as the window owns it in the app: the rig and its
        # callbacks refer to each other, so Python frees this rig only in a
        # cyclic collection, and that may run on the next test's worker
        # thread. An unparented controller would be destroyed there, off the
        # GUI thread (a segfault while the worker emitted `done`). Parented,
        # it goes with the banner when qtbot deletes it, on the GUI thread.
        self.controller = CameraMoveController(
            self.notice,
            reload=self._reload,
            parent=self.notice,
            call=self.recorder,
            notify=lambda _parent, title, text, kind: self.messages.append((title, text, kind)),
        )

    def _reload(self) -> None:
        self.reloads += 1

    def wait_idle(self) -> None:
        self.qtbot.waitUntil(
            lambda: self.controller._answer is None and not self.controller._finds, timeout=3000
        )


@pytest.fixture
def rig(qtbot):
    made = _Rig(qtbot)
    yield made
    made.controller.shutdown()


def test_update_address_applies_the_suggestion_and_reloads_once(rig) -> None:
    rig.controller.update(_list(LOBBY, revision=3))
    assert rig.notice.shown is not None
    rig.recorder.answers[METHOD_APPLY] = {**LOBBY, "automatic": False, "at": 9}

    rig.notice.update_button.click()
    assert not rig.notice.update_button.isEnabled()  # waits for the answer
    rig.wait_idle()

    assert rig.recorder.calls == [
        (METHOD_APPLY, {"camera_id": "cam-lobby", "new_ip": "192.168.1.80"}, 30.0)
    ]
    assert rig.reloads == 1
    assert rig.notice.isHidden()
    assert rig.messages == []
    # The poll then sees the move this desktop made: not reloaded again.
    rig.controller.update(_list(revision=4))
    assert rig.reloads == 1
    # A later move (another desktop, or an automatic one) is.
    rig.controller.update(_list(revision=5))
    assert rig.reloads == 2


def test_dismiss_hides_the_suggestion_without_changing_the_camera(rig) -> None:
    rig.controller.update(_list(LOBBY, GATE, revision=1))
    rig.recorder.answers[METHOD_DISMISS] = {"ok": True}
    rig.notice.dismiss_button.click()
    rig.wait_idle()
    assert rig.recorder.calls[0][:2] == (
        METHOD_DISMISS,
        {"camera_id": "cam-lobby", "new_ip": "192.168.1.80"},
    )
    assert rig.reloads == 0
    # The next suggestion is asked about.
    assert rig.notice.shown is not None and rig.notice.shown.camera_id == "cam-gate"


def test_a_refused_update_says_why_and_drops_the_suggestion(rig) -> None:
    rig.controller.update(_list(LOBBY))
    rig.recorder.answers[METHOD_APPLY] = IpcError(-32602, "The camera answers at its old address")
    rig.notice.update_button.click()
    rig.wait_idle()
    assert rig.messages == [("Update Address", "The camera answers at its old address", "error")]
    assert rig.reloads == 0
    assert rig.notice.isHidden()


def test_an_automatic_move_reloads_the_cameras_without_asking(rig) -> None:
    # A camera set to auto-follow moved by itself: no question, a reload.
    rig.controller.update(_list(revision=7))
    assert rig.reloads == 0  # the first answer only sets where it starts
    moved = {**LOBBY, "automatic": True, "at": 10}
    rig.controller.update(_list(revision=8, moved=[moved]))
    assert rig.reloads == 1
    assert rig.notice.isHidden()
    assert rig.controller.moves.moved[0].describe().endswith("(updated automatically)")
    # Nothing read this time: nothing changes.
    rig.controller.update(None)
    assert rig.reloads == 1


def test_find_camera_asks_in_the_banner_when_found(rig) -> None:
    rig.recorder.answers[METHOD_FIND] = {
        "status": "found",
        "camera_id": "cam-lobby",
        "message": "Camera 'Lobby' was found at 192.168.1.80.",
        "new_ip": "192.168.1.80",
        "matched_by": "serial",
    }
    assert rig.controller.find("cam-lobby", "Lobby")
    assert rig.controller.searching("cam-lobby")
    assert not rig.controller.find("cam-lobby", "Lobby")  # one search at a time
    rig.wait_idle()

    method, body, timeout = rig.recorder.calls[0]
    assert (method, body) == (METHOD_FIND, {"camera_id": "cam-lobby"})
    assert timeout > 30  # the search listens to the network
    assert rig.notice.text() == "Camera 'Lobby' moved to 192.168.1.80. Update address?"
    assert rig.messages == [
        ("Find Camera — Lobby", "Camera 'Lobby' was found at 192.168.1.80.", "info")
    ]
    assert rig.reloads == 0


def test_find_camera_for_an_auto_follow_camera_reloads(rig) -> None:
    rig.recorder.answers[METHOD_FIND] = {
        "status": "updated",
        "camera_id": "cam-lobby",
        "message": "",
        "new_ip": "192.168.1.80",
    }
    rig.controller.find("cam-lobby", "Lobby")
    rig.wait_idle()
    assert rig.reloads == 1
    assert rig.messages[0][2] == "success"
    assert rig.notice.isHidden()


@pytest.mark.parametrize("status", ["not_found", "ambiguous", "auth_refused", "no_identity"])
def test_find_camera_that_ends_without_a_match_changes_nothing(rig, status: str) -> None:
    rig.recorder.answers[METHOD_FIND] = {"status": status, "camera_id": "cam-lobby", "message": ""}
    rig.controller.find("cam-lobby", "Lobby")
    rig.wait_idle()
    assert rig.reloads == 0
    assert rig.notice.isHidden()
    assert len(rig.messages) == 1 and "Lobby" in rig.messages[0][1]


def test_a_failed_find_says_why(rig) -> None:
    rig.recorder.answers[METHOD_FIND] = IpcError(-32602, "The camera is streaming")
    rig.controller.find("cam-lobby", "Lobby")
    rig.wait_idle()
    assert rig.messages == [("Find Camera — Lobby", "The camera is streaming", "error")]


# ---------------------------------------------------------------------------
# Where Find Camera is offered
# ---------------------------------------------------------------------------


def _labels(menu) -> list[str]:
    return [a.text() for a in menu.actions() if not a.isSeparator()]


def test_the_camera_list_offers_find_camera_for_an_offline_network_camera(qtbot) -> None:
    from neurowatch.widgets.camera_panel import CameraPanel

    panel = CameraPanel()
    qtbot.addWidget(panel)
    cam = CameraConfig(id="c1", name="Lobby", url="rtsp://192.168.1.20/main")
    panel.set_camera_status("c1", "offline")
    menu = panel._build_context_menu(cam)
    action = next(a for a in menu.actions() if a.text() == FIND_ACTION_TEXT)
    with qtbot.waitSignal(panel.find_requested, timeout=500) as blocker:
        action.trigger()
    assert blocker.args == ["c1"]

    panel.set_camera_status("c1", "streaming")
    assert FIND_ACTION_TEXT not in _labels(panel._build_context_menu(cam))
    usb = CameraConfig(id="c2", name="Desk", url="v4l2:///dev/video0")
    assert FIND_ACTION_TEXT not in _labels(panel._build_context_menu(usb))


def test_a_wall_tile_offers_find_camera_while_its_camera_is_offline(qtbot) -> None:
    from neurowatch.widgets.cell_widget import CellStatus, CellWidget

    cell = CellWidget()
    qtbot.addWidget(cell)
    cell.set_camera(CameraConfig(id="c1", name="Lobby", url="rtsp://192.168.1.20/main"))
    cell.set_status(CellStatus.OFFLINE)
    menu = cell._build_context_menu()
    action = next(a for a in menu.actions() if a.text() == FIND_ACTION_TEXT)
    with qtbot.waitSignal(cell.find_requested, timeout=500) as blocker:
        action.trigger()
    assert blocker.args == ["c1"]
    cell.set_status(CellStatus.STREAMING)
    assert FIND_ACTION_TEXT not in _labels(cell._build_context_menu())
    cell.set_status(CellStatus.OFFLINE)
    cell.set_mode("playback")
    assert FIND_ACTION_TEXT not in _labels(cell._build_context_menu())


def test_the_wall_passes_find_camera_on(qtbot) -> None:
    from neurowatch.widgets.video_wall import VideoWallWidget

    wall = VideoWallWidget()
    qtbot.addWidget(wall)
    wall.set_grid(1, 1)
    cell = wall._cells[0]
    with qtbot.waitSignal(wall.cell_find_requested, timeout=500) as blocker:
        cell.find_requested.emit("c1")
    assert blocker.args == ["c1"]


# ---------------------------------------------------------------------------
# The camera dialog
# ---------------------------------------------------------------------------


def test_the_auto_follow_choice_is_off_for_a_new_camera_and_saved(qtbot) -> None:
    from neurowatch.dialogs.camera_dialog import AddEditCameraDialog

    dlg = AddEditCameraDialog()
    qtbot.addWidget(dlg)
    assert dlg._auto_follow.text() == AUTO_FOLLOW_TEXT
    assert not dlg._auto_follow.isChecked()
    assert dlg.get_config().auto_follow_ip is False
    dlg._auto_follow.setChecked(True)
    assert dlg.get_config().auto_follow_ip is True


def test_an_edited_camera_opens_with_its_auto_follow_choice(qtbot) -> None:
    from neurowatch.dialogs.camera_dialog import AddEditCameraDialog

    cam = CameraConfig(
        id="c1",
        name="Lobby",
        url="rtsp://192.168.1.20/main",
        auto_follow_ip=True,
        hardware={"serial": "SN-1234"},
    )
    dlg = AddEditCameraDialog(camera=cam)
    qtbot.addWidget(dlg)
    assert dlg._auto_follow.isChecked()
    dlg._auto_follow.setChecked(False)
    out = dlg.get_config()
    assert out.auto_follow_ip is False
    assert out.to_dict()["auto_follow_ip"] is False  # turning it off is sent
    # The recorder keeps its own identity on an edit: none is sent.
    assert out.hardware is None


def test_a_camera_added_from_a_search_keeps_its_serial_and_mac(qtbot) -> None:
    from neurowatch.dialogs.camera_dialog import AddEditCameraDialog

    dlg = AddEditCameraDialog()
    qtbot.addWidget(dlg)
    dlg._show_camera_tab("onvif")
    dlg._s_host.setText("192.168.1.20")
    dlg._on_discover_done(
        {
            "candidate": {
                "candidate_id": "x",
                "address": "192.168.1.20",
                "state": "new",
                "serial": "SN-1234",
                "mac": "aa:bb:cc:dd:ee:ff",
                "manufacturer": "Acme",
            },
            "streams": [
                {"stream_id": "s1", "name": "Main", "url": "rtsp://192.168.1.20/main"},
            ],
            "main_stream_id": "s1",
        }
    )
    assert isinstance(dlg._candidate, Candidate)
    cam = dlg.get_config()
    assert cam.hardware == {
        "serial": "SN-1234",
        "mac": "aa:bb:cc:dd:ee:ff",
        "manufacturer": "Acme",
    }
    assert cam.to_dict()["hardware"] == cam.hardware


# ---------------------------------------------------------------------------
# The window's poll
# ---------------------------------------------------------------------------


class _PollClient:
    def __init__(self, answer: object) -> None:
        self.answer = answer
        self.calls: list[str] = []

    def call(self, method: str, params: object = None, **_kw: object) -> object:
        self.calls.append(method)
        if isinstance(self.answer, Exception):
            raise self.answer
        return self.answer


def test_the_poll_reads_moves_for_administrators_only(qtbot, monkeypatch) -> None:
    from neurowatch import main

    worker = main._PollWorker("unused")
    got: list[object] = []
    worker.moves.connect(got.append)

    monkeypatch.setattr(main, "may", lambda role: role != "admin")
    viewer = _PollClient(_list(LOBBY))
    worker._poll_moves(viewer)  # type: ignore[arg-type]
    assert viewer.calls == [] and got == []

    monkeypatch.setattr(main, "may", lambda _role: True)
    admin = _PollClient(_list(LOBBY))
    worker._poll_moves(admin)  # type: ignore[arg-type]
    assert admin.calls == ["camera.relocate.list"]
    assert got == [_list(LOBBY)]


def test_the_poll_stops_asking_an_older_recorder(qtbot, monkeypatch) -> None:
    from neurowatch import main

    monkeypatch.setattr(main, "may", lambda _role: True)
    worker = main._PollWorker("unused")
    got: list[object] = []
    worker.moves.connect(got.append)
    older = _PollClient(IpcError(-32601, "Method not found"))
    worker._poll_moves(older)  # type: ignore[arg-type]
    worker._poll_moves(older)  # type: ignore[arg-type]
    assert older.calls == ["camera.relocate.list"]
    assert got == [None]
    # Any other failure is tried again next time.
    flaky = main._PollWorker("unused")
    busy = _PollClient(IpcError(-32000, "busy"))
    flaky._poll_moves(busy)  # type: ignore[arg-type]
    flaky._poll_moves(busy)  # type: ignore[arg-type]
    assert busy.calls == ["camera.relocate.list"] * 2
