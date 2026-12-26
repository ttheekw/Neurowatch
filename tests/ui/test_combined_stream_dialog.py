"""The window that adds or changes a combined stream."""

from __future__ import annotations

from collections.abc import Callable
from typing import Any

import pytest
from PySide6.QtCore import Qt
from PySide6.QtGui import QGuiApplication
from PySide6.QtWidgets import QLineEdit

from neurowatch.dialogs import combined_stream_dialog
from neurowatch.dialogs.combined_stream_dialog import CombinedStreamDialog
from neurowatch.models.restream import KEPT_SECRET, CombinedStream, RestreamSettings

_CAMERAS = [("cam-1", "Front Door"), ("cam-2", "Yard"), ("cam-3", "Shop")]
_LOGIN = RestreamSettings(require_login=True, username="tv", password=KEPT_SECRET)
Open = Callable[..., CombinedStreamDialog]


class Recorder:
    def __init__(self) -> None:
        self.calls: list[tuple[str, dict[str, Any]]] = []
        self.failure: Exception | None = None

    def __call__(self, method: str, params: dict[str, Any], _timeout: float) -> dict[str, Any]:
        self.calls.append((method, params))
        if self.failure:
            raise self.failure
        return {"streams": []}


@pytest.fixture
def recorder() -> Recorder:
    return Recorder()


@pytest.fixture
def open_dialog(qtbot, recorder) -> Open:
    def make(**more: Any) -> CombinedStreamDialog:
        settings: dict[str, Any] = {
            "others": [],
            "cameras": _CAMERAS,
            "page": _LOGIN,
            "base": "rtsp://192.168.1.20:8554",
            "formats": ["auto", "h264", "vp8"],
        }
        dialog = CombinedStreamDialog(recorder, **(settings | more))
        qtbot.addWidget(dialog)
        dialog.show()
        return dialog

    return make


def test_a_new_stream_can_be_added_as_it_is(qtbot, recorder, open_dialog) -> None:
    dialog = open_dialog(
        others=[CombinedStream(id="s1", name="Stitched View", path="stitched-view")]
    )
    assert dialog.name_edit.text() == "Stitched View 2"
    assert dialog.base_label.text() == "rtsp://192.168.1.20:8554/views/"
    saved: list[object] = []
    dialog.saved.connect(saved.append)
    dialog.save_button.click()
    qtbot.waitUntil(lambda: bool(saved))
    method, params = recorder.calls[0]
    assert method == "restream.add_stream" and "id" not in params
    stream = params["stream"]
    assert (stream["path"], stream["kind"], stream["cameras"]) == (
        "stitched-view-2",
        "stitched",
        None,
    )
    assert stream["access"]["mode"] == "page", "the login under Access is the default"
    assert not dialog.isVisible()


def test_without_a_page_login_one_is_made_and_can_be_copied(open_dialog) -> None:
    dialog = open_dialog(page=RestreamSettings())
    stream = dialog.stream()
    assert (stream.login, stream.username) == ("own", "neurowatch")
    assert len(stream.password) >= 12
    assert dialog.password_edit.echoMode() == QLineEdit.EchoMode.Normal
    assert "cannot be shown again" in dialog.login_hint.text()
    dialog.copy_button.click()
    assert QGuiApplication.clipboard().text() == stream.password
    dialog.new_password_button.click()
    assert dialog.stream().password != stream.password
    assert open_dialog(page=RestreamSettings()).stream().password != stream.password


def test_a_made_password_is_never_lost_unseen(qtbot, recorder, open_dialog, monkeypatch) -> None:
    answers = [False, True]
    monkeypatch.setattr(combined_stream_dialog, "confirm_action", lambda *_a, **_k: answers.pop(0))
    dialog = open_dialog(page=RestreamSettings())
    dialog.save_button.click()
    assert recorder.calls == [] and dialog.isVisible(), "Go Back"
    dialog.save_button.click()
    qtbot.waitUntil(lambda: not dialog.isVisible())
    sent = recorder.calls[0][1]["stream"]["access"]["password"]
    assert QGuiApplication.clipboard().text() == sent
    # Copied before, or typed by the user: nothing to ask.
    for prepare in (
        lambda d: d.copy_button.click(),
        lambda d: d.password_edit.setText("s3cret"),
    ):
        dialog = open_dialog(page=RestreamSettings())
        prepare(dialog)
        dialog.save_button.click()
        qtbot.waitUntil(lambda d=dialog: not d.isVisible())


def test_the_name_and_address_follow_until_typed(qtbot, open_dialog) -> None:
    dialog = open_dialog()
    dialog.kind.set_value("smart")
    assert (dialog.name_edit.text(), dialog.path_edit.text()) == ("Smart View", "smart-view")
    dialog.name_edit.clear()
    qtbot.keyClicks(dialog.name_edit, "Shop Floor")
    dialog.kind.set_value("motion")
    assert (dialog.name_edit.text(), dialog.path_edit.text()) == ("Shop Floor", "shop-floor")
    dialog.path_edit.clear()
    qtbot.keyClicks(dialog.path_edit, "tv")
    qtbot.keyClicks(dialog.name_edit, " 2")
    assert dialog.stream().path == "tv"


def test_cameras_are_chosen(open_dialog) -> None:
    dialog = open_dialog()
    assert not dialog.picker.isVisible()
    dialog.which.set_value(False)
    assert dialog.picker.isVisible() and dialog.cameras_hint.text() == "3 of 3 ticked."
    dialog.untick_button.click()
    dialog.save_button.click()
    assert "at least one camera" in dialog.error_label.text()
    dialog.camera_list.item(1).setCheckState(Qt.CheckState.Checked)
    assert dialog.stream().cameras == ["cam-2"]


def test_many_cameras_are_searched_and_those_without_room_counted(open_dialog) -> None:
    dialog = open_dialog(cameras=[(f"cam-{i}", f"Camera {i:03}") for i in range(256)])
    assert "last 220" in dialog.cameras_hint.text()
    dialog.which.set_value(False)
    dialog._show_cameras()
    assert dialog.cameras_hint.text() == "0 of 256 ticked.", "picking 4 starts from none"
    dialog.search.setText("camera 01")
    dialog.tick_button.click()
    assert dialog.cameras_hint.text() == "10 of 256 ticked."
    assert dialog.search.isVisible() and not open_dialog().search.isVisible()
    # What was picked, without looking through all of them.
    dialog.search.clear()
    dialog.ticked_only.setChecked(True)
    shown = [item.text() for item in dialog._items() if not item.isHidden()]
    assert shown == [f"Camera {i:03}" for i in range(10, 20)]
    dialog.ticked_only.setChecked(False)
    assert not any(item.isHidden() for item in dialog._items())
    assert open_dialog().ticked_only.isHidden(), "a few cameras need no such button"


def test_editing_keeps_what_is_not_shown(qtbot, recorder, open_dialog) -> None:
    before = CombinedStream(
        id="s1",
        name="Shop",
        kind="smart",
        path="shop",
        login="own",
        username="tv",
        password=KEPT_SECRET,
        cameras=["cam-3", "cam-held"],
        fps=15,
        codec="h265",
    )
    dialog = open_dialog(stream=before, others=[before])
    assert dialog.stream() == before, "opening it changes nothing"
    assert dialog.password_edit.echoMode() == QLineEdit.EchoMode.Password
    assert not dialog.copy_button.isEnabled(), "the saved password is not known"
    dialog.kind.set_value("motion")
    assert dialog.name_edit.text() == "Shop" and dialog.path_edit.text() == "shop"
    dialog.username_edit.setText("kitchen")
    dialog.save_button.click()
    assert "password again" in dialog.error_label.text() and recorder.calls == []
    dialog.password_edit.setText("s3cret")
    dialog.save_button.click()
    qtbot.waitUntil(lambda: not dialog.isVisible())
    method, params = recorder.calls[0]
    assert method == "restream.update_stream" and params["id"] == "s1"
    assert params["stream"]["cameras"] == ["cam-3", "cam-held"]


def test_an_open_stream_is_warned_about(open_dialog) -> None:
    dialog = open_dialog()
    assert "under Access" in dialog.login_hint.text()
    dialog.login.set_value("none")
    assert "anyone on your network" in dialog.login_hint.text()
    assert not dialog.own_login.isVisible()
    dialog.login.set_value("own")
    assert dialog.stream().username == "neurowatch" and dialog.stream().password
    open_page = open_dialog(page=RestreamSettings())
    open_page.login.set_value("page")
    assert "anyone on your network" in open_page.login_hint.text()


def test_only_formats_this_computer_encodes_can_be_chosen(open_dialog) -> None:
    dialog = open_dialog()
    combo = dialog.format_combo
    assert [combo.model().item(i).isEnabled() for i in range(4)] == [True, True, False, True]
    dialog.advanced.set_open(True)
    assert "no encoder for H.265" in dialog.format_hint.text()
    assert not dialog.inactivity_spin.isVisible(), "Stitched View has no activity"
    dialog.kind.set_value("motion")
    assert dialog.inactivity_spin.isVisible()


def test_a_refused_stream_says_why_and_stays(qtbot, recorder, open_dialog) -> None:
    recorder.failure = RuntimeError("Another combined stream already uses it")
    dialog = open_dialog()
    dialog.save_button.click()
    qtbot.waitUntil(lambda: dialog.error_label.isVisible())
    assert "already uses it" in dialog.error_label.text()
    assert dialog.isVisible() and dialog.save_button.isEnabled()
