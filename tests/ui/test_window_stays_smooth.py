"""Work on the window's thread comes in short turns.

Qt draws the video wall on the same thread that builds windows and lists.
Opening Settings built every page first and stopped the video for up to
0.7 s; a saved camera built the whole camera list again (0.5 s with 64
cameras), and Diagnostics restyled every card every 2 s. These tests check
how much is done at once, not how long it takes: times differ by machine.
"""

from __future__ import annotations

from pathlib import Path

from PySide6.QtWidgets import QApplication, QScrollArea, QWidget

import neurowatch
from neurowatch.dialogs.settings_dialog import SettingsDialog
from neurowatch.models.camera import CameraConfig
from neurowatch.widgets import camera_diagnostics
from neurowatch.widgets.camera_diagnostics import CameraDiagnostics
from neurowatch.widgets.camera_panel import CameraPanel

_CONFIG = {
    "site_name": "Shop",
    "recording": {"storage_path": "/srv/video", "disk_threshold_percent": 80},
    "ui": {"theme": "dark", "preview_fps": {"single": 11, "wall": 9, "dense": 3, "hidden": 1}},
    "exports": {"keep_days": 12},
    "debug": {"gst_log": "info", "extended": True},
}


def test_no_python_filter_sees_every_event_of_the_app() -> None:
    """One ran for each event of each widget, a third of the time a window
    took to open. (The resize cursor's is there only while it shows.)"""
    root = Path(neurowatch.__file__).parent
    found = {
        path.name
        for path in root.rglob("*.py")
        if "app.installEventFilter(" in path.read_text(encoding="utf-8")
    }
    assert found <= {"window_chrome.py"}


def test_settings_opens_with_only_the_page_shown(qtbot) -> None:
    dialog = SettingsDialog(_CONFIG)
    qtbot.addWidget(dialog)
    assert "_site_name" in dialog.__dict__
    assert {key for key, _ in dialog._to_build} >= {"wall", "recording", "archive", "debug"}
    # Turning to a page builds that one, and only that one.
    dialog._nav.setCurrentRow(list_index("wall"))
    assert "_fps_wall" in dialog.__dict__ and "_rec_storage" not in dialog.__dict__
    dialog.show()
    qtbot.waitUntil(lambda: not dialog._to_build, timeout=5000)
    assert not dialog._build_timer.isActive()
    assert dialog.get_config()["recording"]["storage_path"] == "/srv/video"


def list_index(key: str) -> int:
    from neurowatch.dialogs.settings_dialog import TABS

    return list(TABS).index(key)


def test_settings_saved_before_all_is_built_loses_nothing(qtbot) -> None:
    whole, quick = SettingsDialog(_CONFIG), SettingsDialog(_CONFIG)
    for dialog in (whole, quick):
        qtbot.addWidget(dialog)
    whole.build_all()
    assert quick._to_build
    quick.accept()
    assert quick.get_config() == whole.get_config()
    assert quick.get_config()["exports"]["keep_days"] == 12
    assert quick.get_config()["ui"]["preview_fps"]["single"] == 11


def test_settings_closed_early_builds_no_more(qtbot) -> None:
    dialog = SettingsDialog(_CONFIG)
    qtbot.addWidget(dialog)
    dialog.show()
    dialog.reject()
    left = len(dialog._to_build)
    qtbot.wait(120)
    assert left and len(dialog._to_build) == left


def test_a_recorder_answer_waits_for_its_page(qtbot) -> None:
    dialog = SettingsDialog(_CONFIG)
    qtbot.addWidget(dialog)
    dialog._on_decoder_status(RuntimeError("away"))
    assert dialog._to_build, "an answer does not build every page at once"
    dialog.build_all()
    assert "could not be read" in dialog._decoder_now.text()


def _cameras(*names: str) -> list[CameraConfig]:
    return [CameraConfig(id=name, name=name) for name in names]


def _order(panel: CameraPanel) -> list[str]:
    rows = panel._list
    return [rows.itemWidget(rows.item(i)).cam_id for i in range(rows.count())]


def test_the_camera_list_keeps_the_rows_that_stay(qtbot) -> None:
    panel = CameraPanel()
    qtbot.addWidget(panel)
    panel.set_cameras(_cameras("b", "c", "d"))
    before = dict(panel._item_widgets)
    panel.set_cameras(_cameras("b", "c", "d"))
    assert panel._item_widgets == before
    panel.set_cameras(_cameras("a", "b", "d"))
    assert _order(panel) == ["a", "b", "d"]
    assert panel._item_widgets["b"] is before["b"] and panel._item_widgets["d"] is before["d"]
    # A new name is shown, in its new place.
    panel.set_cameras([*_cameras("a", "b"), CameraConfig(id="d", name="A1")])
    assert _order(panel) == ["a", "d", "b"]


def test_a_search_hides_rows_and_a_new_camera_follows_it(qtbot) -> None:
    panel = CameraPanel()
    qtbot.addWidget(panel)
    panel.set_cameras(_cameras("gate", "yard"))
    row = panel._item_widgets["yard"]
    panel._on_search("gat")
    panel.set_cameras(_cameras("gate", "yard", "gate 2", "shop"))

    def shown() -> list[str]:
        return [c for i, c in enumerate(_order(panel)) if not panel._list.item(i).isHidden()]

    assert shown() == ["gate", "gate 2"]
    panel._on_search("")
    assert shown() == ["gate", "gate 2", "shop", "yard"]
    assert panel._item_widgets["yard"] is row


def _reading(count: int, bps: float) -> tuple[list, list, dict[str, str]]:
    ids = [f"c{i:02}" for i in range(count)]
    streams = [
        {"camera_id": c, "stream": "main", "state": "streaming", "video_bps": bps} for c in ids
    ]
    return [{"camera_id": c, "state": "streaming"} for c in ids], streams, {c: c for c in ids}


def test_diagnostics_fills_a_few_cards_at_a_time_and_restyles_none(qtbot, monkeypatch) -> None:
    area = QScrollArea()
    qtbot.addWidget(area)
    view = CameraDiagnostics()
    area.setWidget(view)
    area.show()
    view.update_snapshot(*_reading(24, 1e6))
    assert sorted(view.cards) == [f"c{i:02}" for i in range(6)], "the top ones first"
    # A reading that comes meanwhile does not start over at the top.
    view.update_snapshot(*_reading(24, 2e6))
    assert len(view.cards) == 12
    qtbot.waitUntil(lambda: not view._waiting, timeout=5000)
    assert view._order == [f"c{i:02}" for i in range(24)]
    for card in view.cards.values():
        card.details_button.setChecked(True)
    texts = {card.stream_rows[0].boxes()[0][2] for card in view.cards.values()}
    assert len(texts) == 1, "every card has the newest reading"

    restyled: list[QWidget] = []
    real = camera_diagnostics._restyle
    monkeypatch.setattr(
        camera_diagnostics,
        "_restyle",
        lambda w, sheet: (restyled.append(w) if w.styleSheet() != sheet else None, real(w, sheet)),
    )
    view.update_snapshot(*_reading(24, 3e6))
    qtbot.waitUntil(lambda: not view._waiting, timeout=5000)
    assert not restyled
    # Hidden, it stops; shown again, it goes on.
    view.update_snapshot(*_reading(24, 4e6))
    area.hide()
    QApplication.processEvents()
    assert view._waiting and not view._fill_timer.isActive()
    area.show()
    qtbot.waitUntil(lambda: not view._waiting, timeout=5000)
