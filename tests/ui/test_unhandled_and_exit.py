"""Errors that once went unseen: a recorded drawing's tile, a reader left
running at exit, and errors in Qt slots missing from the log."""

from __future__ import annotations

import logging
import subprocess
import sys
import time
from pathlib import Path
from types import SimpleNamespace

import pytest

from neurowatch.models.analytics import Drawing
from neurowatch.models.drawing_history import DrawingWindow

ROOT = Path(__file__).resolve().parents[2]


def test_a_tile_shows_recorded_drawings_until_playback_takes_them_off(qtbot) -> None:
    from neurowatch.widgets.cell_widget import CellWidget

    record = {
        "id": 1,
        "camera_id": "c1",
        "plugin": "p",
        "layer": "l",
        "time_us": 1_000_000,
        "ttl_ms": 500,
        "on_wall": True,
        "items": [{"type": "box", "rect": [0.1, 0.1, 0.2, 0.2], "label": "Car"}],
    }
    window = DrawingWindow(("c1",), 0, 9000, {"c1": [record]})
    cell = CellWidget()
    qtbot.addWidget(cell)
    cell.set_drawings(window.at("c1", 1100))
    assert cell.drawings
    assert not cell._drawings_expiry.isActive(), "nothing to wait for"
    cell.set_drawings(window.at("c1", 1600))
    assert not cell.drawings

    # Beside a live drawing, only the live one runs out by the clock.
    live = Drawing("c1", "p", "live", ({"type": "box"},), time.monotonic() + 0.05)
    recorded = window.at("c1", 1100)
    cell.set_drawings([*recorded, live])
    qtbot.waitUntil(lambda: cell.drawings == recorded, timeout=1000)


_LEAVE_THE_LIVE_PICTURE = """
import sys
sys.path.insert(0, "tests/ui")
from PySide6.QtTest import QTest
from PySide6.QtWidgets import QApplication
from neurowatch.models.camera import CameraConfig
from neurowatch.utils import threads
from neurowatch.widgets.plugins_view import PluginsView
from test_plugins import FakeRecorder

app = QApplication([])
recorder = FakeRecorder()
recorder.config = {
    "servers": [{"id": "motion", "address": "unix:/tmp/m.sock", "enabled": True}],
    "bindings": [{"server": "motion", "camera_id": "c1", "config": {}}],
}
view = PluginsView(None, rpc=recorder)
view.show()
view.set_cameras([CameraConfig(id="c1", name="Door")])
view.activate()
QTest.qWait(300)
view._select(("motion", "c1"))
QTest.qWait(200)
assert view.live_wall._readers, "the live picture has a reader"
view.stop()
view.activate()
QTest.qWait(200)
assert view.live_wall._readers, "it is still there when the tab is shown again"
view.shutdown()
assert not view.live_wall._readers
QTest.qWait(200)
print("alive", threads.alive_count())
"""


def test_closing_after_the_plugins_live_picture_leaves_no_thread_running() -> None:
    """A thread alive at exit aborts the app ("QThread: Destroyed while
    thread is still running"): every close after a look at that picture did."""
    done = subprocess.run(
        [sys.executable, "-c", _LEAVE_THE_LIVE_PICTURE],
        cwd=ROOT,
        capture_output=True,
        text=True,
        timeout=60,
        check=False,
    )
    assert done.returncode == 0, done.stderr[-2000:]
    assert "alive 0" in done.stdout


def test_the_window_shuts_the_plugins_page_down_when_it_closes(monkeypatch) -> None:
    from neurowatch.main import MainWindow

    class ReachedError(Exception):
        pass

    def shutdown() -> None:
        raise ReachedError

    idle = SimpleNamespace(
        requestInterruption=lambda: None, wait=lambda: None, isRunning=lambda: False
    )
    window = SimpleNamespace(
        _shutting_down=False,
        _on_recorder_zone_changed=lambda: None,
        _alarm_view=SimpleNamespace(shutdown=lambda: None),
        _windows_save_timer=SimpleNamespace(isActive=lambda: False),
        _windows_save_pending=False,
        findChildren=lambda _kind: [],
        _shutdown_callbacks=[],
        _camera_moves=SimpleNamespace(shutdown=lambda: None),
        _reload_worker=None,
        _poll_worker=idle,
        _event_feed=idle,
        _alert_feed=idle,
        _analytics_feed=idle,
        _plugins_view=SimpleNamespace(shutdown=shutdown),
    )
    with pytest.raises(ReachedError):
        MainWindow.shutdown(window)  # type: ignore[arg-type]


def test_an_error_in_a_qt_slot_reaches_the_log(qapp, monkeypatch, caplog) -> None:
    from PySide6.QtCore import QEventLoop, QTimer

    from neurowatch.main import _log_unhandled_errors

    interrupted: list[type[BaseException]] = []
    monkeypatch.setattr(sys, "excepthook", lambda kind, *_: interrupted.append(kind))
    _log_unhandled_errors()

    def slot() -> None:
        raise OverflowError("cannot convert float infinity to integer")

    loop = QEventLoop()
    QTimer.singleShot(0, slot)
    QTimer.singleShot(50, loop.quit)
    with caplog.at_level(logging.ERROR):
        loop.exec()
    assert "Unhandled error" in caplog.text
    assert "OverflowError" in caplog.text
    sys.excepthook(KeyboardInterrupt, KeyboardInterrupt(), None)
    assert interrupted == [KeyboardInterrupt], "Ctrl+C is not an error"
