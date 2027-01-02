"""The picked tile's controls: under the camera list, and over the video where
there is no list. Every transport is fake."""

from __future__ import annotations

from collections.abc import Iterator

import pytest
from PySide6.QtCore import QEvent, QObject, QPoint, Qt, Signal
from PySide6.QtWidgets import QApplication

from neurowatch.main import MainWindow
from neurowatch.models.camera import CameraConfig
from neurowatch.models.smart_tile import SmartTile
from neurowatch.widgets import camera_controls
from neurowatch.widgets.camera_controls import CameraControls, ControlsTarget
from neurowatch.widgets.cell_widget import AUDIO_AVAILABLE, AUDIO_NONE, AUDIO_ON

CAPS = {"pan_tilt": True, "zoom": True, "home": True, "presets": True}
FIXED = {"pan_tilt": False, "zoom": False, "home": False, "presets": False}
GATE = ControlsTarget("cam-0", "Gate")
YARD = ControlsTarget("cam-1", "Yard")


class Ptz(QObject):
    result = Signal(str, object)
    made: list[Ptz] = []

    def __init__(self, endpoint, camera_id, client_id):
        super().__init__()
        self.camera_id, self.calls, self.closed = camera_id, [], False
        Ptz.made.append(self)

    def start(self):
        pass

    def isRunning(self):
        return False

    def command(self, method, params=None):
        self.calls.append((method, params or {}))
        return True

    def move(self, *vector):
        self.calls.append(("move", vector))

    def halt(self, *, force=False):
        self.calls.append(("halt", {}))

    def shutdown(self):
        self.closed = True


class Talk(QObject):
    state = Signal(str, str)
    made: list[Talk] = []

    def __init__(self, endpoint, camera_id, client_id):
        super().__init__()
        self.camera_id, self.calls = camera_id, []
        Talk.made.append(self)

    def start(self):
        pass

    def isRunning(self):
        return False

    def press(self, source="microphone"):
        self.calls.append("press")

    def release(self):
        self.calls.append("release")

    def shutdown(self):
        self.calls.append("shutdown")


@pytest.fixture(autouse=True)
def workers(monkeypatch):
    Ptz.made, Talk.made = [], []
    monkeypatch.setattr(camera_controls, "PtzWorker", Ptz)
    monkeypatch.setattr(camera_controls, "TalkWorker", Talk)


@pytest.fixture
def box(qtbot) -> CameraControls:
    box = CameraControls(lambda: "unix:/offline")
    qtbot.addWidget(box)
    box.set_target(GATE)
    box.show()
    return box


def moves(worker: Ptz) -> list:
    """What was asked of the camera; not the recorder's memory of its speaker."""
    return [call for call in worker.calls if call[0] != "talk.probe"]


def answer(caps=CAPS, views=()) -> Ptz:
    worker = Ptz.made[-1]
    worker.result.emit("talk.probe", {"speaker": "yes"})
    worker.result.emit("ptz.capabilities", dict(caps))
    if caps.get("presets"):
        worker.result.emit("ptz.presets", list(views))
    return worker


def test_only_what_the_camera_can_do_is_shown(box):
    assert moves(Ptz.made[0]) == [("ptz.capabilities", {})]
    assert not box.pad.isVisible() and "Asking" in box.note.text()
    answer()
    assert box.pad.isVisible() and box.views.isVisible() and not box.note.isVisible()

    box.set_target(YARD)
    assert Ptz.made[0].closed and Ptz.made[1].camera_id == "cam-1"
    assert not box.pad.isVisible(), "the pad of the camera before is gone"
    answer(FIXED)
    assert not box.pad.isVisible() and not box.views.isVisible()
    assert not box.note.isVisible(), "a camera that stands still is no problem"
    assert box.talk.isVisible() and not box.sound.isVisible()


def test_an_answer_of_the_camera_picked_before_is_ignored(box):
    first = Ptz.made[0]
    box.set_target(YARD)
    first.result.emit("ptz.capabilities", dict(CAPS))
    assert not box.movable


def test_a_camera_that_did_not_answer_is_asked_when_picked_again(box):
    worker = Ptz.made[0]
    worker.result.emit("ptz.capabilities", RuntimeError("no answer from the camera"))
    assert box.note.isVisible() and "no answer" in box.note.toolTip()
    box.ask_again()
    assert moves(worker) == [("ptz.capabilities", {})] * 2
    answer()
    box.ask_again()
    assert [method for method, _ in worker.calls].count("ptz.capabilities") == 2


def test_the_camera_moves_only_while_a_button_is_held(box, qtbot):
    worker = answer()
    up = box.directions["Tilt up"]
    qtbot.mousePress(up, Qt.MouseButton.LeftButton)
    assert worker.calls[-1] == ("move", (0.0, 0.5, 0.0)) and box.engaged
    qtbot.mouseRelease(up, Qt.MouseButton.LeftButton)
    assert worker.calls[-1][0] == "halt" and not box.engaged


@pytest.mark.parametrize("leave", ["hide", "window", "other camera", "shutdown"])
def test_nothing_goes_on_when_the_box_is_left(box, qtbot, leave):
    worker = answer()
    qtbot.mousePress(box.zoom_in, Qt.MouseButton.LeftButton)
    qtbot.mouseClick(box.talk, Qt.MouseButton.LeftButton)  # a tap: it stays on
    talk = Talk.made[0]
    assert talk.calls == ["press"]
    if leave == "hide":
        box.hide()
    elif leave == "window":
        QApplication.sendEvent(box, QEvent(QEvent.Type.WindowDeactivate))
    elif leave == "other camera":
        box.set_target(YARD)
    else:
        box.shutdown()
    assert worker.calls[-1][0] == "halt"
    assert "release" in talk.calls and not box.engaged


def test_a_click_talks_until_the_next_and_holding_talks_while_held(box, qtbot, monkeypatch):
    qtbot.mouseClick(box.talk, Qt.MouseButton.LeftButton)
    talk = Talk.made[0]
    talk.state.emit("talking", "AAC")
    assert box.talk.text() == "Stop talking" and talk.calls == ["press"]
    qtbot.mouseClick(box.talk, Qt.MouseButton.LeftButton)
    assert talk.calls == ["press", "release"] and box.talk.text() == "Talk"

    monkeypatch.setattr(camera_controls, "HOLD_S", 0.0)
    qtbot.mouseClick(box.talk, Qt.MouseButton.LeftButton)
    assert talk.calls == ["press", "release"] * 2

    talk.state.emit("error", "the camera has no speaker")
    assert "no speaker" in box.note.text()


def test_saved_views_are_one_click(box):
    worker = answer(views=[{"token": "1", "name": "Door & path"}, {"token": "", "name": "bad"}])
    menu = box.views_menu()
    assert [a.text() for a in menu.actions() if a.text()] == ["Door && path", "Save or edit views…"]
    menu.actions()[0].trigger()
    assert worker.calls[-1] == ("ptz.goto_preset", {"token": "1"})
    asked = []
    box.views_requested.connect(asked.append)
    menu.actions()[-1].trigger()
    assert asked == ["cam-0"]


def test_opening_the_saved_views_shows_what_was_saved_elsewhere(box, monkeypatch):
    worker = answer(views=[{"token": "1", "name": "Door"}])
    seen = []

    def names(menu):
        return [a.text() for a in menu.actions() if a.text()][:-1]

    class Menu(camera_controls.QMenu):
        def exec(self, *_):
            shown(self)

    def shown(menu):
        seen.append(names(menu))
        assert worker.calls[-1] == ("ptz.presets", {}), "the camera is asked again"
        worker.result.emit(
            "ptz.presets", [{"token": "1", "name": "Door"}, {"token": "2", "name": "Gate"}]
        )
        seen.append(names(menu))
        menu.actions()[1].trigger()

    monkeypatch.setattr(camera_controls, "themed_menu", Menu)
    box._open_views()
    assert seen == [["Door"], ["Door", "Gate"]]
    assert worker.calls[-1] == ("ptz.goto_preset", {"token": "2"})
    worker.result.emit("ptz.presets", [])  # late: no menu is open any more
    assert names(box.views_menu()) == []


def test_a_smartv_gets_play_and_stop_only(box, qtbot):
    asked = []
    box.play_requested.connect(lambda tile, on: asked.append((tile, on)))
    box.set_target(ControlsTarget("smart:1", "Lobby", smart=True))
    assert len(Ptz.made) == 1, "no camera is asked"
    assert box.play.isVisible() and not box.talk.isVisible() and not box.sound.isVisible()
    qtbot.mouseClick(box.play, Qt.MouseButton.LeftButton)
    box.set_target(ControlsTarget("smart:1", "Lobby", smart=True, play=True))
    assert box.play.text() == "Stop"
    qtbot.mouseClick(box.play, Qt.MouseButton.LeftButton)
    assert asked == [("smart:1", True), ("smart:1", False)]


def test_a_viewer_hears_but_neither_moves_nor_talks(qtbot, monkeypatch):
    monkeypatch.setattr(camera_controls, "may", lambda role: role == "viewer")
    box = CameraControls(lambda: "unix:/offline")
    qtbot.addWidget(box)
    box.set_target(GATE)
    box.show()
    box.set_sound(AUDIO_AVAILABLE)
    assert Ptz.made == []
    assert box.sound.isVisible() and not box.talk.isVisible() and not box.pad.isVisible()


def test_the_controls_follow_who_is_signed_in(box, monkeypatch):
    answer()
    monkeypatch.setattr(camera_controls, "may", lambda role: role == "viewer")
    box.set_target(GATE)
    assert Ptz.made[0].closed and not box.pad.isVisible() and not box.talk.isVisible()
    monkeypatch.setattr(camera_controls, "may", lambda role: True)
    box.set_target(GATE)
    answer()
    assert len(Ptz.made) == 2 and box.pad.isVisible()


# ----------------------------------------------------------------------
# In the main window
# ----------------------------------------------------------------------


class _FakeClient:
    def __init__(self, *_args, **_kwargs) -> None:
        self.endpoint = self._endpoint = "unix:/offline"

    def is_online(self) -> bool:
        return True

    def call(self, method: str, params=None, **_kwargs):
        if method == "camera.list":
            return []
        return {}


@pytest.fixture
def win(monkeypatch, qtbot) -> Iterator[MainWindow]:
    monkeypatch.setattr("neurowatch.main.SyncIpcClient", _FakeClient)
    monkeypatch.setattr("neurowatch.ipc.frame_reader.SHM_PREFIX", "/nonexistent/nw-test-")
    window = MainWindow()
    qtbot.addWidget(window)
    window._controls_overlay._timer.stop()  # the tests move the mouse
    window._cameras = [
        CameraConfig(id=f"cam-{i}", name=f"Cam {i}", url="rtsp://x") for i in range(18)
    ]
    window._refresh_all()
    yield window
    window.close()
    window.deleteLater()
    QApplication.sendPostedEvents(None, QEvent.Type.DeferredDelete)


def test_clicking_a_tile_opens_its_controls_and_changes_no_tile(win, qtbot):
    cells = list(win._wall._cells)
    assert not win._controls.isVisibleTo(win)
    win._wall.cell_single_click.emit("cam-2")
    assert win._controls.isVisibleTo(win) and win._controls.target.name == "Cam 2"
    assert win._camera_panel.isAncestorOf(win._controls)
    assert win._camera_panel.selected_id == "cam-2", "the list marks the same camera"
    assert win._toolbar._ptz_btn.isEnabled()
    assert list(win._wall._cells) == cells

    win._camera_panel.camera_selected.emit("cam-3")  # picked in the list
    assert win._controls.target.name == "Cam 3"
    win._controls.close_button.click()
    assert not win._controls.isVisibleTo(win)
    assert win._camera_panel.selected_id is None and not win._toolbar._ptz_btn.isEnabled()


def test_the_controls_follow_a_rename_and_go_with_the_camera(win):
    win._wall.cell_single_click.emit("cam-2")
    win._cameras[2].name = "Back door"
    win._refresh_all()
    assert win._controls.target.name == "Back door" and len(Ptz.made) == 1
    win._cameras = win._cameras[:2]
    win._refresh_all()
    assert not win._controls.isVisibleTo(win) and Ptz.made[0].closed


def test_sound_is_offered_on_a_camera_on_screen_that_has_some(win):
    win._wall.cell_single_click.emit("cam-2")
    assert win._controls._sound == AUDIO_NONE
    win._wall.set_camera_audio("cam-2", "AAC")
    win._sync_controls_sound(win._controls)
    assert win._controls._sound == AUDIO_AVAILABLE
    win._controls.sound.click()
    assert win._listening == "cam-2" and win._controls._sound == AUDIO_ON
    win._wall.set_page(1)
    win._sync_controls_sound(win._controls)
    assert win._controls._sound == AUDIO_NONE


def test_a_smartv_tile_is_played_from_the_box(win, monkeypatch):
    played = []
    monkeypatch.setattr(win._smart_watch, "play", lambda stream, on: played.append((stream, on)))
    win._on_smart_tiles([SmartTile("s1", "Lobby", "k", cameras=4)], win._smart_watch.generation)
    win._wall.smart_clicked.emit("smart:s1")
    assert win._controls.target.smart and not win._toolbar._ptz_btn.isEnabled()
    win._controls.play.click()
    assert played == [("s1", True)] and win._controls.target.play


def test_without_the_camera_list_the_box_comes_with_the_mouse(win, qtbot):
    win.resize(1200, 800)
    win.show()
    overlay, box = win._controls_overlay, win._controls_overlay.controls
    now = [100.0]
    overlay._clock = lambda: now[0]
    win._wall.cell_single_click.emit("cam-2")
    middle = win._wall.mapToGlobal(win._wall.rect().center())

    overlay.tick(middle)
    overlay.tick(middle + QPoint(5, 0))
    assert box.isHidden(), "the camera list is there: its box is enough"

    win._set_compact(True)
    overlay._timer.stop()
    middle = win._wall.mapToGlobal(win._wall.rect().center())
    overlay.tick(middle)
    overlay.tick(middle + QPoint(5, 0))
    assert box.isHidden(), "nothing to show yet for this camera"
    answer()
    assert box.isVisible()
    assert win._wall.geometry().contains(box.geometry())

    now[0] += 3
    overlay.tick(middle + QPoint(5, 0))
    assert box.isHidden(), "the mouse rests"
    overlay.tick(middle)
    assert box.isVisible()
    over = box.mapToGlobal(box.rect().center())
    overlay.tick(over)
    now[0] += 60
    overlay.tick(over)
    assert box.isVisible(), "it stays under the mouse"

    win._wall.set_page(1)
    overlay.tick(over)
    assert box.isHidden(), "its tile is not on screen"
    win._on_expand_cell("cam-10")
    overlay._timer.stop()
    overlay.tick(middle + QPoint(9, 9))
    assert box.target.name == "Cam 10", "the camera shown alone"


def test_an_extra_window_has_its_own_box(win, qtbot):
    window = win._open_detached_window(1)
    window.wall.cell_single_click.emit("cam-10")
    assert win._controls.target.name == "Cam 10"
    boxes = window.findChildren(CameraControls)
    assert len(boxes) == 1 and boxes[0].isHidden()
    window.close()


def test_talk_is_offered_once_the_recorder_answered_unless_there_is_no_speaker(qtbot):
    box = CameraControls(lambda: None)
    qtbot.addWidget(box)
    box.set_target(GATE)
    # First, and from the recorder's memory: the camera is not asked.
    assert Ptz.made[-1].calls[0] == ("talk.probe", {"known": True})
    assert box.talk.isHidden(), "it never shows and then goes away"
    for answer, hidden in (
        (RuntimeError("Method not found"), False),
        ({"speaker": "unknown"}, False),
        ({"speaker": "yes", "codec": "AAC"}, False),
        ({"speaker": "no"}, True),
    ):
        Ptz.made[-1].result.emit("talk.probe", answer)
        assert box.talk.isHidden() is hidden, answer
        assert "Asking" in box.note.text()  # only whether it can move
    # The next camera starts afresh.
    box.set_target(YARD)
    assert box.talk.isHidden()
    Ptz.made[-1].result.emit("talk.probe", {"speaker": "yes"})
    assert not box.talk.isHidden()


def test_a_camera_that_refuses_talk_is_looked_up_again(qtbot):
    box = CameraControls(lambda: None)
    qtbot.addWidget(box)
    box.set_target(GATE)
    Ptz.made[-1].calls.clear()
    box.talk.pressed.emit()
    Talk.made[-1].state.emit("error", "this camera does not accept sound")
    assert Ptz.made[-1].calls == [("talk.probe", {"known": True})]
    Ptz.made[-1].result.emit("talk.probe", {"speaker": "no"})
    assert box.talk.isHidden()
    assert "does not accept sound" in box.note.text()
