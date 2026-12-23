"""The camera dialog's Detection tab: the camera's plugins and their settings."""

from __future__ import annotations

import copy
import gc
from collections.abc import Iterator
from typing import Any

import pytest
from PySide6.QtWidgets import QDialog

from neurowatch.dialogs.plugin_dialogs import BindingDialog
from neurowatch.ipc.sync_client import IpcError
from neurowatch.models.camera import CameraConfig
from neurowatch.models.plugins import PluginBinding
from neurowatch.utils import dialogs
from neurowatch.widgets import camera_plugins
from neurowatch.widgets.camera_plugins import CameraPlugins, saved_with

SCHEMA = {
    "properties": {"sensitivity": {"type": "integer", "minimum": 1, "maximum": 10, "default": 5}}
}


class FakeRecorder:
    def __init__(self) -> None:
        self.config: dict[str, Any] = {
            "servers": [
                {"id": "motion", "address": "a"},
                {"id": "detect", "address": "b"},
                {"id": "gone", "address": "c"},
                {"id": "hosted.anpr", "address": "d", "managed": {"label": "Plates"}},
            ],
            "bindings": [
                {"server": "motion", "camera_id": "c1", "config": {"sensitivity": 7, "x": 1}},
                {"server": "detect", "camera_id": "c2", "config": {"sensitivity": 3}},
            ],
        }
        self.calls: list[str] = []
        self.error: Exception | None = None

    def __call__(self, method: str, params: dict[str, Any]) -> Any:
        self.calls.append(method)
        if self.error is not None:
            raise self.error
        if method == "camera.list":
            return [{"id": "c1", "name": "Gate"}, {"id": "c2", "name": "Yard"}]
        if method == "plugins.get":
            return copy.deepcopy(self.config)
        if method == "plugins.set":
            self.config = copy.deepcopy(params)
            return params
        running = {"state": "active", "plugin": {"state": "running", "fps": 5.0}}
        return {
            "plugins": [
                {
                    "id": server,
                    "state": state,
                    "manifest": {"id": server, "name": name, "config_schema": SCHEMA},
                    "bindings": {"c1": running} if server == "motion" else {},
                }
                for server, name, state in (
                    ("motion", "Motion", "connected"),
                    ("detect", "<b>Detect</b>", "connected"),
                    ("gone", "Gone", "connecting"),
                    ("hosted.anpr", "Plates", "connected"),
                )
            ]
        }


@pytest.fixture
def recorder(qtbot, monkeypatch) -> Iterator[FakeRecorder]:
    # Jobs run in place: the tests look at what they leave.
    monkeypatch.setattr(camera_plugins.Job, "start", lambda job: job.run())
    yield FakeRecorder()
    # Closed dialogs are Qt's to delete; let go of their empty Python sides too,
    # so later tests that look for dialogs in the garbage find none of these.
    qtbot.waitUntil(lambda: dialogs.closed_count() == 0, timeout=2000)
    dialogs._closed.clear()
    gc.collect()


def _tab(qtbot, recorder: FakeRecorder, camera_id: str | None = "c1") -> CameraPlugins:
    widget = CameraPlugins(camera_id, "unix:/nonexistent/n.sock", rpc=recorder)
    qtbot.addWidget(widget)
    widget.refresh()
    return widget


def test_the_cameras_plugins_first_then_the_connected_ones_it_could_use(qtbot, recorder) -> None:
    tab = _tab(qtbot, recorder)
    assert list(tab.rows) == ["motion", "detect"], "not a disconnected or a hosted one"
    assert tab.rows["motion"].status.text().startswith("Running · 5 pictures a second")
    assert tab.rows["motion"].button.text() == "Settings…"
    assert tab.rows["detect"].button.text() == "Use on This Camera…"
    button = tab.rows["motion"].button
    tab.refresh()
    assert tab.rows["motion"].button is button, "a poll rebuilds nothing"


def test_enter_in_the_camera_form_never_presses_a_row(qtbot, recorder) -> None:
    assert not any(row.button.autoDefault() for row in _tab(qtbot, recorder).rows.values())


def test_no_plugins_and_none_connected_read_differently(qtbot, recorder) -> None:
    recorder.config["bindings"] = []
    recorder.config["servers"] = [{"id": "gone", "address": "c"}]
    assert _tab(qtbot, recorder).note.text() == camera_plugins.NONE_CONNECTED_TEXT
    recorder.config["servers"] = []
    assert _tab(qtbot, recorder).note.text() == camera_plugins.NO_PLUGINS_TEXT


def test_a_new_camera_asks_nothing(qtbot, recorder) -> None:
    tab = _tab(qtbot, recorder, None)
    assert not recorder.calls and tab.note.text() == camera_plugins.NEW_CAMERA_TEXT


def test_an_error_is_text_and_a_refusal_says_nothing(qtbot, recorder) -> None:
    recorder.error = OSError("down")
    tab = _tab(qtbot, recorder)
    assert "could not be read" in tab.note.text()
    recorder.error = IpcError(camera_plugins.NOT_ALLOWED, "administrators only")
    tab.refresh()
    assert tab.note.text() == "" and not tab.rows


def test_saving_changes_only_this_cameras_entry(qtbot, recorder, monkeypatch) -> None:
    tab = _tab(qtbot, recorder)
    # Someone else changes another camera after the tab was read.
    recorder.config["bindings"][1]["config"]["sensitivity"] = 9

    def edit(dialog: Any) -> int:
        dialog.editor._inputs["sensitivity"].setValue(2)
        return QDialog.DialogCode.Accepted

    monkeypatch.setattr(BindingDialog, "exec", edit)
    tab.rows["motion"].button.click()
    saved = {(b["server"], b["camera_id"]): b["config"] for b in recorder.config["bindings"]}
    assert saved == {
        ("motion", "c1"): {"sensitivity": 2, "x": 1},
        ("detect", "c2"): {"sensitivity": 9},
    }
    assert [s["id"] for s in recorder.config["servers"]] == [
        "motion",
        "detect",
        "gone",
        "hosted.anpr",
    ]
    tab.rows["detect"].button.click()
    assert recorder.config["bindings"][-1]["camera_id"] == "c1"
    assert tab.rows["detect"].button.text() == "Settings…"


def test_cancelling_and_a_failed_save_change_nothing(qtbot, recorder, monkeypatch) -> None:
    tab = _tab(qtbot, recorder)
    monkeypatch.setattr(BindingDialog, "exec", lambda _d: QDialog.DialogCode.Rejected)
    before = copy.deepcopy(recorder.config)
    tab.rows["motion"].button.click()
    assert recorder.config == before

    def lose(_dialog: Any) -> int:
        recorder.error = OSError("down")
        return QDialog.DialogCode.Accepted

    monkeypatch.setattr(BindingDialog, "exec", lose)
    tab.rows["motion"].button.click()
    assert recorder.config == before and tab.note.text() == "Not saved: down"
    assert tab.rows["motion"].button.isEnabled(), "it can be tried again"


def test_a_plugin_removed_meanwhile_is_not_brought_back(recorder) -> None:
    recorder.config["servers"] = []
    with pytest.raises(RuntimeError):
        saved_with(recorder, PluginBinding("motion", "c1"))
    assert "plugins.set" not in recorder.calls


def test_closing_the_dialog_during_a_request(qtbot, monkeypatch) -> None:
    import threading

    from neurowatch.dialogs.camera_dialog import AddEditCameraDialog

    held = threading.Event()

    def slow(_rpc: Any) -> Any:
        held.wait(5)
        raise OSError("late")

    monkeypatch.setattr(camera_plugins, "load", slow)
    camera = CameraConfig(id="c1", name="Gate", url="rtsp://10.0.0.5/s")
    dialog = AddEditCameraDialog(camera=camera, ipc_endpoint="unix:/nonexistent/n.sock")
    qtbot.addWidget(dialog)
    dialog._load_motion_status()
    job = dialog._plugins._job
    assert job is not None and job.isRunning()
    dialog._stop_background_work()
    assert dialog._plugins._job is None
    held.set()
    qtbot.wait(100)
    assert "could not" not in dialog._plugins.note.text()
