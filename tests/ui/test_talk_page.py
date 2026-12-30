"""Edit camera → Talk: every request is fake."""

from __future__ import annotations

import pytest
from PySide6.QtCore import QObject, Signal

from neurowatch.dialogs import talk_page
from neurowatch.dialogs.talk_page import TalkPage


class Call(QObject):
    done = Signal(str, object)
    made: list[Call] = []

    def __init__(self, endpoint, method, params):
        super().__init__()
        self.method, self.params = method, params
        Call.made.append(self)

    def start(self):
        pass

    def isRunning(self):
        return False

    def answer(self, value):
        self.done.emit(self.method, value)


class Talk(QObject):
    state = Signal(str, str)
    made: list[Talk] = []

    def __init__(self, endpoint, camera_id, client_id):
        super().__init__()
        self.calls = []
        Talk.made.append(self)

    def start(self):
        pass

    def isRunning(self):
        return False

    def press(self, source="microphone"):
        self.calls.append(source)

    def release(self):
        self.calls.append("release")

    def shutdown(self):
        self.calls.append("shutdown")


@pytest.fixture
def page(qtbot, monkeypatch):
    Call.made, Talk.made = [], []
    monkeypatch.setattr(talk_page, "_Call", Call)
    monkeypatch.setattr(talk_page, "TalkWorker", Talk)
    page = TalkPage(None, "gate")
    qtbot.addWidget(page)
    page.show()
    return page


KNOWN = {"speaker": "yes", "format": "automatic", "way": "automatic", "codec": "AAC"}


def test_it_shows_what_the_recorder_knows_without_asking_the_camera(page):
    assert [(c.method, c.params) for c in Call.made] == [
        ("talk.probe", {"camera_id": "gate", "known": True})
    ]
    assert not page.format.isEnabled()
    Call.made[-1].answer(KNOWN)
    assert "has a speaker" in page.speaker.text()
    assert page.format.currentText() == "Automatic (AAC)"
    page.hide()
    page.show()
    assert len(Call.made) == 1


def test_a_chosen_format_is_kept_at_once_and_a_failure_puts_it_back(page):
    Call.made[-1].answer(KNOWN)
    page.format.setCurrentIndex(1)
    page.format.activated.emit(1)
    assert Call.made[-1].method == "talk.choose"
    assert Call.made[-1].params == {
        "camera_id": "gate",
        "format": "pcmu",
        "way": "automatic",
    }
    Call.made[-1].answer(RuntimeError("disk full"))
    assert page.format.currentData() == "automatic"
    assert "disk full" in page.status.text()
    page.format.setCurrentIndex(3)
    page.format.activated.emit(3)
    Call.made[-1].answer({"speaker": "yes", "format": "aac", "codec": None})
    assert page.format.currentData() == "aac"
    assert page.format.itemText(0) == "Automatic"
    assert page.status.text() == "Saved."
    # The connection is kept with it; choosing the same again asks nothing.
    page.way.setCurrentIndex(1)
    page.way.activated.emit(1)
    assert Call.made[-1].params == {"camera_id": "gate", "format": "aac", "way": "video"}
    Call.made[-1].answer({"speaker": "yes", "format": "aac", "way": "video", "codec": None})
    assert page.way.currentText() == "Together with video"
    asked = len(Call.made)
    page.way.activated.emit(1)
    assert len(Call.made) == asked


def test_every_format_the_recorder_sends_can_be_chosen(page):
    choices = [page.format.itemData(i) for i in range(page.format.count())]
    assert choices == ["automatic", "pcmu", "pcma", "aac"]
    assert [page.way.itemData(i) for i in range(page.way.count())] == [
        "automatic",
        "video",
        "doorbell",
    ]


def test_a_format_the_camera_does_not_offer_is_said(page):
    Call.made[-1].answer({**KNOWN, "format": "pcma", "codec": None})
    page.test.click()
    Talk.made[-1].state.emit("talking", "AAC")
    assert page.status.text() == "This camera does not offer G.711 A-law: playing AAC instead."
    Talk.made[-1].state.emit("talking", "G.711 A-law")
    assert "Do you hear it?" in page.status.text()


def test_the_test_sound_plays_until_stopped_and_ends_by_itself(page, qtbot):
    Call.made[-1].answer(KNOWN)
    page.test.click()
    talk = Talk.made[-1]
    assert talk.calls == ["tone"]
    talk.state.emit("talking", "AAC")
    assert "AAC" in page.status.text() and page.test.text() == "Stop"
    page.test.click()
    assert talk.calls == ["tone", "release"]
    page._limit.setInterval(20)
    page.test.click()
    talk.state.emit("talking", "AAC")
    qtbot.waitUntil(lambda: talk.calls == ["tone", "release", "tone", "release"], timeout=2000)
    assert page.test.text() == "Play Test Sound"
    page.test.click()
    talk.state.emit("error", "the camera refused the sound")
    assert "refused" in page.status.text() and page.test.text() == "Play Test Sound"
    # Another format is chosen while it plays: the old one stops first.
    page.test.click()
    page.format.setCurrentIndex(1)
    page.format.activated.emit(1)
    assert talk.calls[-1] == "release"
    page.shutdown()
    assert talk.calls[-1] == "shutdown"


def test_asking_the_camera_says_what_it_answered(page):
    Call.made[-1].answer({"speaker": "unknown", "format": "automatic", "codec": None})
    assert "not asked" in page.speaker.text()
    page.check.click()
    assert Call.made[-1].params == {"camera_id": "gate"}
    Call.made[-1].answer(RuntimeError("this camera does not accept sound"))
    assert "does not accept sound" in page.speaker.text()
    page.check.click()
    Call.made[-1].answer({"codec": "G.711 µ-law"})
    assert "has a speaker" in page.speaker.text()
    assert page.format.itemText(0) == "Automatic (G.711 µ-law)"


def test_only_a_saved_network_camera_has_the_talk_tab(qtbot, monkeypatch):
    from neurowatch.dialogs.camera_dialog import AddEditCameraDialog
    from neurowatch.models.camera import CameraConfig

    monkeypatch.setattr(talk_page, "_Call", Call)
    for camera, there in (
        (None, False),
        (CameraConfig(id="usb", name="Desk", url="/dev/video0"), False),
        (CameraConfig(id="gate", name="Gate", url="rtsp://10.0.0.9/1"), True),
    ):
        dialog = AddEditCameraDialog(camera=camera, ipc_endpoint="unix:/nonexistent")
        qtbot.addWidget(dialog)
        tabs = [dialog._tabs.tabText(i) for i in range(dialog._tabs.count())]
        assert ("Talk" in tabs) is there, tabs
        dialog.reject()
