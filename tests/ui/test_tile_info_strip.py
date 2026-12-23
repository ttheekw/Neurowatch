"""The tile's bottom strip (clock | codec | rate) stays put: across page
changes it opens with the camera's last rate, and its box keeps its width."""

from __future__ import annotations

import pytest
from PySide6.QtCore import QObject, Signal
from PySide6.QtGui import QFontMetrics

from neurowatch.models.camera import CameraConfig
from neurowatch.widgets import cell_widget
from neurowatch.widgets.video_wall import VideoWallWidget

FRAME = (b"\0" * 12, 2, 2, "rgb")


class _Reader(QObject):
    frame_ready = Signal(str, bytes, int, int, str)

    def __init__(self, cam_id: str, max_emit_fps: float | None = None, parent=None) -> None:
        super().__init__(parent)

    def start(self) -> None: ...

    def stop(self) -> None: ...

    def set_max_emit_fps(self, max_emit_fps: float | None) -> None: ...


@pytest.fixture
def wall(monkeypatch, qtbot) -> VideoWallWidget:
    monkeypatch.setattr("neurowatch.widgets.video_wall.FrameReaderThread", _Reader)
    wall = VideoWallWidget()
    qtbot.addWidget(wall)
    wall._native_available = False
    wall.set_grid(1, 1)
    wall.set_cameras([CameraConfig(id=f"cam-{i}", name=str(i), url="/x.avi") for i in range(2)])
    rates = {"cam-0": 14.8, "cam-1": 7.5}
    monkeypatch.setattr(wall, "_update_fps", lambda cam_id: rates[cam_id])
    for page, cam_id in ((1, "cam-1"), (0, "cam-0")):
        wall.set_page(page)
        wall.set_cell_status(cam_id, "streaming")
        wall._render_frame(cam_id, FRAME)
    # From here on nothing is measured, as just after a page change.
    monkeypatch.setattr(wall, "_update_fps", lambda _cam_id: None)
    return wall


def test_a_page_shown_again_opens_with_each_cameras_own_last_rate(wall) -> None:
    wall.set_page(1)
    assert wall._cells[0]._fps == 7.5
    wall.set_page(0)
    assert wall._cells[0]._fps == 14.8


def test_a_hidden_camera_opening_its_stream_again_keeps_its_rate(wall) -> None:
    wall.set_cell_status("cam-1", "connecting")
    wall.set_page(1)
    assert wall._cells[0]._fps == 7.5


def test_a_camera_that_went_offline_shows_no_old_rate(wall) -> None:
    wall.set_cell_status("cam-1", "offline")
    wall.set_page(1)
    assert wall._cells[0]._fps is None


def test_a_removed_camera_leaves_no_rate_behind(wall) -> None:
    wall.set_cameras([CameraConfig(id="cam-0", name="0", url="/x.avi")])
    assert set(wall._shown_fps) == {"cam-0"}


def _width(wall: VideoWallWidget, info: str, room: int = 1000) -> int:
    return wall._cells[0]._render_info_strip(info, room, 1.0).width()


def test_the_strip_keeps_its_width_as_the_clock_and_the_rate_change(wall) -> None:
    widths = {
        _width(wall, f"{clock}  |  H264  |  {rate}")
        for clock in ("11:11:11", "20:48:06")
        for rate in ("-- fps", "7.5 fps", "11.1 fps", "24.8 fps")
    }
    assert len(widths) == 1
    metrics = QFontMetrics(cell_widget._overlay_fonts()["info"])
    assert widths.pop() >= metrics.horizontalAdvance("20:48:06  |  H264  |  24.8 fps")


def test_the_strip_never_outgrows_a_small_tile(wall) -> None:
    assert _width(wall, "20:48:06  |  H264  |  24.8 fps", 60) == 60


def _drawn(cell, monkeypatch) -> bool:
    drawn: list[bool] = []
    monkeypatch.setattr(cell, "_draw_bottom_info", lambda *_args: drawn.append(True))
    cell.grab()
    return bool(drawn)


def test_the_strip_can_be_hidden_and_stays_hidden_on_a_new_grid(wall, monkeypatch) -> None:
    assert _drawn(wall._cells[0], monkeypatch), "on by default"
    wall.set_tile_info_shown(False)
    assert not _drawn(wall._cells[0], monkeypatch)
    wall.set_grid(2, 2)
    assert not _drawn(wall._cells[0], monkeypatch), "new tiles follow the setting"
    wall.set_tile_info_shown(True)
    assert _drawn(wall._cells[0], monkeypatch)


def test_a_playback_tile_keeps_the_recordings_clock(wall, monkeypatch) -> None:
    wall.set_tile_info_shown(False)
    wall._cells[0].set_mode("playback")
    assert _drawn(wall._cells[0], monkeypatch)


def test_settings_switch_the_strip(qtbot, monkeypatch) -> None:
    from neurowatch.dialogs.settings_dialog import SettingsDialog

    monkeypatch.setattr(SettingsDialog, "_scan_drives", lambda self: None)
    monkeypatch.setattr(SettingsDialog, "_read_archive_status", lambda self: None)
    older = SettingsDialog({"ui": {}})
    qtbot.addWidget(older)
    assert older.get_config()["ui"]["show_tile_info"] is True
    off = SettingsDialog({"ui": {"show_tile_info": False}})
    qtbot.addWidget(off)
    assert off.get_config()["ui"]["show_tile_info"] is False
    off._show_tile_info.setChecked(True)
    assert off.get_config()["ui"]["show_tile_info"] is True
