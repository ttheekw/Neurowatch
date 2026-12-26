"""The window reads the cameras again after the recorder changed them (a
camera that moved, the config file) without holding up the wall."""

from __future__ import annotations

import threading
import time
from typing import Any

import pytest

from neurowatch import main as main_module
from neurowatch.main import MainWindow


class _Recorder:
    """The recorder's answers, shared by every client."""

    _endpoint = "unix:/nonexistent/test-background-reload.sock"

    def __init__(self) -> None:
        self.cameras: list[dict[str, Any]] = [_camera("a", "Gate")]
        self.delay = 0.0
        self.fail: Exception | None = None
        self.list_threads: list[int] = []

    def call(self, method: str, _params: Any = None, **_: Any) -> Any:
        if method == "config.get":
            return {
                "version": 1,
                "site_name": "Site",
                "wall": {"rows": 2, "cols": 2, "auto_fit": True, "page_interval_sec": 0},
                "ui": {"theme": "dark", "fullscreen": False},
                "debug": {"gst_log": "warning"},
            }
        if method == "camera.list":
            self.list_threads.append(threading.get_ident())
            cameras = list(self.cameras)
            if threading.current_thread() is not threading.main_thread():
                time.sleep(self.delay)
                if self.fail is not None:
                    raise self.fail
            return cameras
        if method == "camera.status_all":
            return {}
        return {"ok": True}


def _camera(cam_id: str, name: str, **more: Any) -> dict[str, Any]:
    return {"id": cam_id, "name": name, "url": "rtsp://192.0.2.10/live", **more}


@pytest.fixture
def recorder(monkeypatch) -> _Recorder:
    recorder = _Recorder()

    class _Client:
        _endpoint = recorder._endpoint
        endpoint = recorder._endpoint

        def __init__(self, *_a: Any, **_k: Any) -> None:
            pass

        def is_online(self) -> bool:
            return True

        def call(self, *a: Any, **k: Any) -> Any:
            return recorder.call(*a, **k)

    monkeypatch.setattr(main_module, "SyncIpcClient", _Client)
    monkeypatch.setattr("neurowatch.ipc.frame_reader.SHM_PREFIX", "/nonexistent/nw-test-bg-")
    return recorder


@pytest.fixture
def window(qtbot, recorder):
    win = MainWindow()
    qtbot.addWidget(win)
    recorder.list_threads.clear()
    yield win
    win.close()


def _names(win: MainWindow) -> list[str]:
    return [camera.name for camera in win._cameras]


def test_a_change_on_the_recorder_is_read_off_the_main_thread(qtbot, window, recorder) -> None:
    recorder.delay = 0.3
    recorder.cameras = [_camera("a", "Gate"), _camera("b", "Yard")]
    started = time.monotonic()
    window._reload_config_after_change()
    assert time.monotonic() - started < 0.2, "the window waited for the recorder"
    qtbot.waitUntil(lambda: _names(window) == ["Gate", "Yard"], timeout=5000)
    assert threading.get_ident() not in recorder.list_threads


def test_nothing_is_redrawn_when_the_recorder_saved_only_its_own_details(
    qtbot, window, recorder, monkeypatch
) -> None:
    redrawn: list[bool] = []
    monkeypatch.setattr(window, "_refresh_all", lambda *a, **k: redrawn.append(True))
    recorder.cameras = [_camera("a", "Gate", hardware={"mac": "bc:ba:c2:01:02:03"})]
    window._reload_in_background()
    qtbot.waitUntil(lambda: window._reload_worker is None, timeout=5000)
    assert redrawn == []
    assert window._cameras[0].hardware


def test_an_older_list_never_replaces_what_changed_meanwhile(qtbot, window, recorder) -> None:
    recorder.delay = 0.2
    window._reload_in_background()  # reads the list without the new camera
    qtbot.waitUntil(lambda: bool(recorder.list_threads), timeout=5000)
    recorder.cameras = [_camera("a", "Gate"), _camera("b", "Yard")]
    window._cameras.append(type(window._cameras[0]).from_dict(_camera("b", "Yard")))
    qtbot.waitUntil(
        lambda: window._reload_worker is None and len(recorder.list_threads) == 2, timeout=5000
    )
    assert _names(window) == ["Gate", "Yard"]


def test_a_failed_reload_is_tried_again_without_a_message(qtbot, window, recorder) -> None:
    recorder.fail = RuntimeError("gone")
    window._reload_in_background()
    qtbot.waitUntil(lambda: window._reload_worker is None, timeout=5000)
    assert window._config_reload_timer.isActive()
    recorder.fail = None
    recorder.cameras = [_camera("a", "Front gate")]
    window._reload_config_after_change()
    qtbot.waitUntil(lambda: _names(window) == ["Front gate"], timeout=5000)
