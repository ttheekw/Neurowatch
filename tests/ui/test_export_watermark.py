"""The export and snapshot watermark: its settings, a camera's choice, and the export window."""

from __future__ import annotations

from PySide6.QtWidgets import QLabel

from neurowatch.dialogs import export_video_dialog
from neurowatch.dialogs.settings_dialog import SettingsDialog
from neurowatch.models import watermark
from neurowatch.models.camera import CameraConfig
from neurowatch.models.watermark import WatermarkSettings

ON = {"enabled": True, "position": "bottom-left", "opacity": 60}
DEFAULT = {"enabled": False, "position": "top-right", "opacity": 80}


def _camera(**extra) -> CameraConfig:
    return CameraConfig.from_dict({"id": "cam", "name": "Gate", "url": "rtsp://x/a", **extra})


def test_the_recorder_setting_reads_tolerantly_and_round_trips() -> None:
    assert WatermarkSettings.from_config({}) == WatermarkSettings()
    assert WatermarkSettings.from_config({"exports": {"keep_days": 3}}) == WatermarkSettings()
    assert not watermark.has_setting({"exports": {"keep_days": 3}})
    config = {"exports": {"watermark": ON}}
    assert watermark.has_setting(config)
    assert WatermarkSettings.from_config(config).to_json() == ON
    odd = {"exports": {"watermark": {"enabled": "yes", "position": "middle", "opacity": 500}}}
    assert WatermarkSettings.from_config(odd) == WatermarkSettings(enabled=False, opacity=100)
    low = {"exports": {"watermark": {"opacity": True}}}
    assert WatermarkSettings.from_config(low).opacity == watermark.DEFAULT_OPACITY


def test_a_camera_follows_the_recorder_unless_it_chooses() -> None:
    assert watermark.watermarked("inherit", True)
    assert not watermark.watermarked("inherit", False)
    assert watermark.watermarked("on", False)
    assert not watermark.watermarked("off", True)
    assert watermark.camera_mode("sometimes") == "inherit"
    assert watermark.camera_mode(None) == "inherit"
    assert watermark.camera_mode_label("inherit", True) == "Recorder setting (now on)"
    assert watermark.camera_mode_label("off", True) == "Never"


def test_the_camera_model_keeps_the_choice_and_always_sends_it() -> None:
    assert _camera().watermark == "inherit"
    assert _camera(watermark="on").watermark == "on"
    assert _camera(watermark="bogus").watermark == "inherit"
    # Sent even when it is "inherit": choosing the recorder's setting again
    # must reach a recorder that keeps a missing field as it was.
    assert _camera().to_dict()["watermark"] == "inherit"
    assert _camera(watermark="off").to_dict()["watermark"] == "off"


def test_the_camera_dialog_offers_the_three_choices_and_keeps_the_saved_one(qtbot) -> None:
    import neurowatch.dialogs.camera_dialog as module

    dialog = module.AddEditCameraDialog(camera=_camera(watermark="off"), watermark_default=True)
    qtbot.addWidget(dialog)
    combo = dialog._watermark_combo
    assert [combo.itemData(i) for i in range(combo.count())] == ["inherit", "on", "off"]
    assert combo.itemText(0) == "Recorder setting (now on)"
    assert combo.currentData() == "off"
    assert dialog.get_config().watermark == "off"
    combo.setCurrentIndex(combo.findData("inherit"))
    assert dialog.get_config().watermark == "inherit"
    tabs = [dialog._tabs.tabText(i) for i in range(dialog._tabs.count())]
    assert dialog._tabs.widget(tabs.index("Recording")).isAncestorOf(combo)
    fresh = module.AddEditCameraDialog()
    qtbot.addWidget(fresh)
    assert fresh._watermark_combo.currentData() == "inherit"
    assert fresh._watermark_combo.itemText(0) == "Recorder setting (now off)"


def _settings(qtbot, monkeypatch, config: dict) -> SettingsDialog:
    monkeypatch.setattr(SettingsDialog, "_scan_drives", lambda self: None)
    monkeypatch.setattr(SettingsDialog, "_read_archive_status", lambda self: None)
    dlg = SettingsDialog(config)
    qtbot.addWidget(dlg)
    return dlg


def test_settings_show_and_send_the_recorders_watermark(qtbot, monkeypatch) -> None:
    dlg = _settings(qtbot, monkeypatch, {"exports": {"keep_days": 0, "watermark": DEFAULT}})
    assert dlg._stack.widget(2).isAncestorOf(dlg._watermark_on)
    assert not dlg._watermark_on.isChecked()
    assert dlg._watermark_position.currentData() == "top-right"
    assert dlg._watermark_opacity.value() == 80
    assert dlg.get_config()["exports"]["watermark"] == DEFAULT
    dlg._watermark_on.setChecked(True)
    dlg._watermark_position.setCurrentIndex(dlg._watermark_position.findData("bottom-left"))
    dlg._watermark_opacity.setValue(60)
    assert dlg.get_config()["exports"] == {"keep_days": 0, "watermark": ON}
    assert (dlg._watermark_opacity.minimum(), dlg._watermark_opacity.maximum()) == (10, 100)
    texts = " ".join(label.text() for label in dlg.findChildren(QLabel))
    assert "can be cropped or blurred out" in texts
    assert "live view is not watermarked" in texts


def test_an_older_recorder_is_sent_no_watermark_setting(qtbot, monkeypatch) -> None:
    dlg = _settings(qtbot, monkeypatch, {"exports": {"keep_days": 14}})
    assert not dlg._watermark_on.isEnabled()
    dlg._watermark_on.setChecked(True)
    assert dlg.get_config()["exports"] == {"keep_days": 14}


class _Reader:
    def __init__(self, *args, **kwargs) -> None:
        pass


def test_the_export_window_says_when_the_chosen_cameras_clips_are_watermarked(
    qtbot, monkeypatch
) -> None:
    monkeypatch.setattr(export_video_dialog, "FrameReaderThread", _Reader)
    cameras = [
        CameraConfig(id="cam-a", name="Gate", url="rtsp://x/a"),
        CameraConfig(id="cam-b", name="Yard", url="rtsp://x/b", watermark="off"),
        CameraConfig(id="cam-c", name="Door", url="rtsp://x/c", watermark="on"),
    ]
    on = export_video_dialog.ExportVideoDialog(
        cameras, "unix:/run/nw-test.sock", camera_id="cam-a", watermark_default=True
    )
    qtbot.addWidget(on)
    assert on.will_be_watermarked()
    assert not on.watermark_note.isHidden()
    assert "your user name" in on.watermark_note.text()
    on.camera_combo.setCurrentIndex(on.camera_combo.findData("cam-b"))
    assert not on.will_be_watermarked()
    assert on.watermark_note.isHidden()
    off = export_video_dialog.ExportVideoDialog(cameras, "unix:/run/nw-test.sock")
    qtbot.addWidget(off)
    assert not off.will_be_watermarked() and off.watermark_note.isHidden()
    off.camera_combo.setCurrentIndex(off.camera_combo.findData("cam-c"))
    assert off.will_be_watermarked() and not off.watermark_note.isHidden()
    for dialog in (on, off):
        dialog.shutdown()
