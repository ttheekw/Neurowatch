"""The window follows the recorder's time zone: at startup, when the config
file changes (the portal or ``neurowatch timezone set``), from the status
poll, and after Settings are saved; open views repaint without a restart."""

from __future__ import annotations

from collections.abc import Iterator
from typing import Any, ClassVar

import pytest
from PySide6.QtCore import QEvent
from PySide6.QtWidgets import QApplication

from neurowatch.main import MainWindow
from neurowatch.utils import recorder_time


def zone(name: str, source: str = "setting") -> dict[str, Any]:
    return {"name": name, "source": source, "utc_offset_minutes": 0, "abbreviation": ""}


class _FakeClient:
    _endpoint = "unix:/nonexistent/test-recorder-time.sock"
    effective: ClassVar[dict[str, Any]] = zone("Asia/Tokyo")

    def __init__(self, endpoint: str | None = None) -> None:
        pass

    def is_online(self) -> bool:
        return True

    def call(self, method: str, params: object = None) -> Any:
        if method == "system.status":
            return {"status": "running", "timezone_effective": _FakeClient.effective}
        if method == "config.get":
            return {
                "version": 4,
                "timezone": _FakeClient.effective["name"]
                if _FakeClient.effective["source"] == "setting"
                else "",
                "timezone_effective": _FakeClient.effective,
                "wall": {"rows": 2, "cols": 2, "auto_fit": True, "page_interval_sec": 0},
                "ui": {"theme": "dark", "fullscreen": False},
            }
        if method == "camera.list":
            return []
        if method == "camera.status_all":
            return {}
        return {"ok": True}


@pytest.fixture
def window(monkeypatch, qtbot) -> Iterator[MainWindow]:
    monkeypatch.setattr("neurowatch.main.SyncIpcClient", _FakeClient)
    monkeypatch.setattr("neurowatch.ipc.frame_reader.SHM_PREFIX", "/nonexistent/nw-test-")
    _FakeClient.effective = zone("Asia/Tokyo")
    shown = MainWindow()
    qtbot.addWidget(shown)
    yield shown
    shown.close()
    shown.shutdown()
    shown.deleteLater()
    QApplication.sendPostedEvents(None, QEvent.Type.DeferredDelete)


def test_startup_reload_and_status_poll_follow_the_recorder_zone(window, qtbot) -> None:
    assert recorder_time.zone_name() == "Asia/Tokyo"
    note = window._playback_view._zone_note
    assert "Asia/Tokyo" in note.text()

    # Set from the portal or the command line: the config file changes.
    _FakeClient.effective = zone("America/New_York")
    window._reload_config_after_change()  # in the background
    qtbot.waitUntil(lambda: recorder_time.zone_name() == "America/New_York")
    assert "America/New_York" in note.text(), "repainted at once"

    # Or seen first in the status poll.
    window._on_system_status({"status": "running", "timezone_effective": zone("Europe/Berlin")})
    assert "Europe/Berlin" in note.text()
    window._on_system_status(None)  # unreachable for a moment: unchanged
    window._on_system_status({"status": "running"})  # an older backend's poll: unchanged
    assert recorder_time.zone_name() == "Europe/Berlin"


def test_saved_settings_apply_the_zone_the_recorder_reports(window) -> None:
    window._on_settings_saved(
        {"timezone": "", "timezone_effective": zone("Australia/Lord_Howe", "system")}
    )
    assert recorder_time.zone_name() == "Australia/Lord_Howe"
    assert not recorder_time.is_override()
    assert "Australia/Lord_Howe" in window._playback_view._zone_note.text()


def test_a_closed_window_stops_listening(window) -> None:
    window.shutdown()
    assert window._on_recorder_zone_changed not in recorder_time._listeners
