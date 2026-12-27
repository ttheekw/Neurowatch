"""Windows show all of their text: nothing cut off, no sideways scrolling,
fields in line, arrows that can be seen. Each case was wrong on 2026-12-27."""

from __future__ import annotations

import re
from pathlib import Path

import pytest
from PySide6.QtCore import QPoint, QRectF, QSize
from PySide6.QtGui import QColor, QFont, QImage, QPainter
from PySide6.QtWidgets import QApplication, QFormLayout, QLabel, QLineEdit, QMainWindow, QScrollArea

from neurowatch import theme
from neurowatch.utils.forms import ShortLabel, align_labels, name_box, wrap_rows
from neurowatch.widgets.window_chrome import resize_window

ONE_LINE_RULE = (
    "Night motion\nMotion, Camera tampering, Plugin offline · Gate, Yard, Back door · "
    "22:00-06:00 daily · at most every 5 min · My phone, Office chat, This computer"
)

GB = 1024**3
FORECAST = {
    "available": True,
    "computed_at": 1_798_200_000_000,
    "summary": "Oldest footage: 3 Dec 2026 · about 21 days kept · at this rate about 25 days",
    "overall": {
        "state": "filling",
        "bytes_per_day": 40 * GB,
        "rate_estimated": False,
        "fills_in_days": 4.2,
        "projected_days": 25.3,
    },
    "cameras": [
        {
            "id": "cam-1",
            "name": "Front door",
            "oldest_text": "3 Dec 2026",
            "days_kept": 21.4,
            "bytes": 600 * GB,
            "bytes_per_day": 30 * GB,
            "share_percent": 75.0,
            "projected_days": 25.3,
            "state": "filling",
            "warning": None,
        },
        {
            "id": "cam-2",
            "name": "Garage",
            "oldest_text": "22 Dec 2026",
            "days_kept": 3.0,
            "bytes": 200 * GB,
            "bytes_per_day": 10 * GB,
            "rate_estimated": True,
            "share_percent": 25.0,
            "projected_days": 5.0,
            "quota_bytes": 50 * GB,
            "state": "filling",
            "warning": "Garage: you asked for 14 days; it currently keeps 3.",
        },
    ],
    "warnings": [
        "You asked for 30 days; you currently keep 21. Drive fills in about 4 days at this"
        " rate, and then about 25 days fit.",
        "Garage: you asked for 14 days; it currently keeps 3.",
    ],
    "causes": ["Garage started recording on 22 Dec 2026 and adds about 10 GB/day."],
    "notes": [],
    "target_days": 30,
}


@pytest.fixture
def light(qapp):
    theme.apply_app_theme(qapp, "light")
    yield
    theme.apply_app_theme(qapp, "dark")


def test_arrows_are_dark_on_the_light_theme(light) -> None:
    rules = theme.dialog_stylesheet("light").split("}")
    # The title bar is dark in both themes and keeps its light arrow.
    own = "}".join(rule for rule in rules if "#chromeTitleBar" not in rule)
    used = set(re.findall(r"chevron-[\w-]+\.svg", own))
    assert used and all(name.endswith("-dark.svg") for name in used)
    dark = set(re.findall(r"chevron-[\w-]+\.svg", theme.dialog_stylesheet("dark")))
    assert dark and not any(name.endswith("-dark.svg") for name in dark)
    icons = Path(theme.__file__).parent / "resources" / "icons"
    background = QColor(theme.LIGHT_COLORS.surface_sunken).lightness()
    for name in used:
        stroke = re.search(r'stroke="(#\w+)"', (icons / name).read_text())
        assert stroke and background - QColor(stroke[1]).lightness() > 100


def test_the_toolbar_keeps_light_arrows_in_either_theme(light) -> None:
    # The title bar, toolbar and camera list stay dark in the light theme.
    assert "-dark.svg" not in theme.arrow_rules()


def test_a_long_row_is_shown_whole_without_a_sideways_scroll_bar(qtbot) -> None:
    from PySide6.QtWidgets import QListWidget

    view = QListWidget()
    qtbot.addWidget(view)
    wrap_rows(view)
    view.addItem(ONE_LINE_RULE)
    view.resize(360, 300)
    view.show()
    line = view.fontMetrics().lineSpacing()
    qtbot.waitUntil(lambda: view.visualItemRect(view.item(0)).height() >= 4 * line)
    assert not view.horizontalScrollBar().isVisible()
    # Wider again: the row takes the fewer lines it needs.
    view.resize(1600, 300)
    qtbot.waitUntil(lambda: view.visualItemRect(view.item(0)).height() < 3 * line)


@pytest.mark.parametrize("long_name", [False, True])
def test_the_alert_rule_never_scrolls_sideways(qtbot, long_name: bool) -> None:
    from neurowatch.dialogs.alert_editors import RuleDialog
    from neurowatch.models.alerts import Rule

    name = "The camera over the loading bay behind the second warehouse" if long_name else "Gate"
    dialog = RuleDialog(Rule("new", "", ["motion"], []), [(f"c{i}", name) for i in range(6)], [])
    qtbot.addWidget(dialog)
    dialog._hours.setChecked(True)  # the row of days and hours was the widest
    dialog.show()
    qtbot.wait(50)
    scroll = dialog.findChild(QScrollArea)
    assert scroll is not None
    assert scroll.widget().minimumSizeHint().width() <= scroll.viewport().width()


def test_a_long_camera_name_is_kept_in_the_tooltip(qtbot) -> None:
    name = "The camera over the loading bay behind the second warehouse"
    box = name_box(name)
    qtbot.addWidget(box)
    assert box.text().endswith("…") and box.toolTip() == name and box.accessibleName() == name
    short = name_box("Gate")
    qtbot.addWidget(short)
    assert short.text() == "Gate" and not short.toolTip()


def test_the_audit_log_shows_the_whole_time_and_action(qtbot, monkeypatch) -> None:
    from neurowatch.dialogs import audit_dialog

    monkeypatch.setattr(audit_dialog.AuditLogDialog, "refresh", lambda self: None)
    dialog = audit_dialog.AuditLogDialog(None)
    qtbot.addWidget(dialog)
    dialog.show()
    entry = {
        "id": 1,
        "ts_ms": 1_765_275_300_000,
        "actor": "ann",
        "source": "192.0.2.10",
        "action": "sign_in_requirement_changed",
        "target": "Camera 1",
        "details": "{}",
        "result": "ok",
    }
    dialog._loaded({"entries": [entry]}, False)
    table = dialog.table
    for name in ("Time", "User", "Source", "Action", "Target", "Result"):
        column = audit_dialog.COLUMNS.index(name)
        assert table.columnWidth(column) >= table.sizeHintForColumn(column), name
    assert dialog.status.text().startswith("1 entry shown")


def test_fields_of_forms_under_each_other_start_at_one_place(qtbot) -> None:
    from neurowatch.dialogs.users_dialog import UserDialog

    dialog = UserDialog(None, [("c1", "Gate")])
    qtbot.addWidget(dialog)
    dialog.show()
    qtbot.wait(30)
    fields = (dialog.username, dialog.role, dialog.password, dialog.confirm)
    assert len({field.mapTo(dialog, QPoint(0, 0)).x() for field in fields}) == 1


def test_labels_are_aligned_by_the_widest(qtbot) -> None:
    from PySide6.QtWidgets import QVBoxLayout, QWidget

    window = QWidget()
    qtbot.addWidget(window)
    column = QVBoxLayout(window)
    first, second = QFormLayout(), QFormLayout()
    a, b = QLineEdit(), QLineEdit()
    first.addRow("A:", a)
    second.addRow("A much longer label:", b)
    column.addLayout(first)
    column.addLayout(second)
    align_labels(first, second)
    window.show()
    assert a.x() == b.x()


def test_the_evidence_pack_shows_its_notes_whole(qtbot, monkeypatch, tmp_path) -> None:
    from neurowatch.dialogs.evidence_pack_dialog import EvidencePackDialog
    from neurowatch.models.camera import CameraConfig

    monkeypatch.setattr(EvidencePackDialog, "_ask_cameras", lambda self: None)
    camera = CameraConfig(id="c1", name="Gate", url="rtsp://camera.invalid/1")
    dialog = EvidencePackDialog([camera], "unix:/tmp/nw-test.sock", runner=lambda *a, **k: None)
    qtbot.addWidget(dialog)
    dialog.show()
    path = tmp_path / "a folder with a long name" / "another folder with a long name" / "packs"
    path.mkdir(parents=True)
    folder = str(path)
    dialog._set_folder(folder)
    qtbot.wait(50)
    hint = dialog.camera_hint
    assert hint.height() >= hint.heightForWidth(hint.width())
    assert hint.width() == pytest.approx(dialog.camera_list.width(), abs=4)
    # The path keeps both ends on one line and has all of its height.
    label = dialog.folder_label
    assert label.text() == folder and "…" in label.shown_text()
    assert label.height() >= label.fontMetrics().height()


def test_text_without_room_ends_in_dots(qtbot) -> None:
    label = ShortLabel()
    qtbot.addWidget(label)
    label.setText("Analysis rate: 9.8 fps")
    label.resize(70, 20)
    assert label.shown_text().endswith("…") and label.text() == "Analysis rate: 9.8 fps"
    label.resize(400, 20)
    assert label.shown_text() == label.text()


@pytest.mark.parametrize("size", [(380, 214), (300, 90)])
def test_words_under_an_events_glyph_never_meet_it(qapp, size: tuple[int, int]) -> None:
    """The lowest painted row of the glyph is above the band for the words."""
    from neurowatch.widgets.event_list import paint_kind_tile

    width, height = size
    band = min(44.0, height * 0.4)
    image = QImage(QSize(width, height), QImage.Format.Format_RGB32)
    image.fill(0)
    painter = QPainter(image)
    paint_kind_tile(painter, QRectF(0, 0, width, height), "motion", theme.COLORS, 0, below=band)
    painter.end()
    tile = image.pixel(2, 2)
    painted = [
        y for y in range(height) if any(image.pixel(x, y) != tile for x in range(4, width - 4))
    ]
    assert painted and max(painted) < height - band


@pytest.fixture(params=[100, 125])
def letter_width(request, qapp):
    before = QFont(QApplication.font())
    font = QFont(before)
    font.setStretch(request.param)
    QApplication.setFont(font)
    yield request.param
    QApplication.setFont(before)


def test_the_retention_table_fits_the_settings_window(qtbot, monkeypatch, letter_width) -> None:
    """Also with a font of wider letters, which needs a third line."""
    from neurowatch.dialogs import settings_dialog
    from neurowatch.models.retention_forecast import RetentionForecast

    for name in ("_scan_drives", "_read_archive_status", "_read_failover_status"):
        monkeypatch.setattr(settings_dialog.SettingsDialog, name, lambda self: None)
    for name in ("_read_decoder_status", "_read_retention_forecast"):
        monkeypatch.setattr(settings_dialog.SettingsDialog, name, lambda self: None)
    dialog = settings_dialog.SettingsDialog(
        {"recording": {"storage_path": "/rec", "retention_target": {"days": 30}}},
        ipc_endpoint="unix:/tmp/nw.sock",
        tab="recording",
    )
    qtbot.addWidget(dialog)
    dialog.show()
    resize_window(dialog, QSize(settings_dialog._MIN_WIDTH, 700))
    dialog._on_retention_forecast(RetentionForecast.from_json(FORECAST))
    # Readings are held back until the window has settled.
    qtbot.waitUntil(lambda: dialog._camera_forecasts.isVisible())
    qtbot.wait(50)
    scroll = dialog._stack.currentWidget()
    assert isinstance(scroll, QScrollArea) and dialog._camera_forecasts.isVisible()
    assert scroll.widget().minimumSizeHint().width() <= scroll.viewport().width()
    for label in dialog._camera_forecasts.findChildren(QLabel):
        assert label.height() >= label.heightForWidth(label.width()), label.text()
    QApplication.processEvents()


@pytest.mark.parametrize("mode", ["onvif", "urls"])
def test_the_camera_page_lines_up_without_gaps(qtbot, mode: str) -> None:
    from neurowatch.dialogs.camera_dialog import AddEditCameraDialog
    from neurowatch.models.camera import CameraConfig

    camera = CameraConfig(id="c1", name="Gate", url="rtsp://camera.invalid/1")
    dialog = AddEditCameraDialog(camera, ipc_endpoint="unix:/tmp/nw-layout-unused.sock")
    qtbot.addWidget(dialog)
    dialog.show()
    qtbot.wait(100)  # the window settles just after it opens
    size = dialog.size()
    (dialog._mode_onvif if mode == "onvif" else dialog._mode_urls).setChecked(True)
    qtbot.wait(50)
    assert dialog.size() == size  # changing the mode does not move the window

    def top(widget) -> int:
        return widget.mapTo(dialog, QPoint(0, 0)).y()

    def left(widget) -> int:
        return widget.mapTo(dialog, QPoint(0, 0)).x()

    shown = (
        [dialog._s_host, dialog._brand_combo, dialog._s_main_combo, dialog._s_sub_combo]
        if mode == "onvif"
        else [dialog._a_url, dialog._a_sub_url, dialog._a_more_streams, dialog._a_protocol]
    )
    fields = [dialog._name, dialog._user, dialog._pass, *shown, dialog._notes]
    assert len({left(field) for field in fields}) == 1
    ends = [top(field) + field.height() for field in shown]
    for end, following in zip(ends, shown[1:], strict=False):
        assert top(following) - end < 24
    last = dialog._s_sub_combo if mode == "onvif" else dialog._a_tcp
    assert top(dialog._notes) - (top(last) + last.height()) < 24


def test_every_camera_tab_is_readable_and_the_events_box_has_no_empty_room(qtbot) -> None:
    from neurowatch.dialogs.camera_dialog import PLUGINS_TAB, AddEditCameraDialog

    dialog = AddEditCameraDialog(ipc_endpoint="unix:/tmp/nw-layout-unused.sock")
    qtbot.addWidget(dialog)
    dialog.show()
    bar = dialog._tabs.tabBar()
    names = [bar.tabText(index) for index in range(bar.count())]
    dialog._tabs.setCurrentIndex(names.index(PLUGINS_TAB))
    qtbot.wait(50)
    assert bar.width() <= dialog._tabs.width()
    for index, name in enumerate(names):
        assert bar.tabRect(index).width() > bar.fontMetrics().horizontalAdvance(name)
    description = dialog._camera_events.parentWidget().description
    box = dialog._camera_events.parentWidget()
    assert box.height() - (description.y() + description.height()) < 24


def test_a_line_with_nothing_to_say_takes_no_room(qtbot) -> None:
    from PySide6.QtWidgets import QVBoxLayout, QWidget

    from neurowatch.utils.forms import StatusLine

    window = QWidget()
    qtbot.addWidget(window)
    line = StatusLine()
    line.setText("not in a window yet")
    assert not line.isVisible()
    line.setText("")
    QVBoxLayout(window).addWidget(line)
    window.show()
    assert line.isHidden()
    line.setText("Checking…")
    assert line.isVisible()
    line.setText("")
    assert line.isHidden()


@pytest.mark.parametrize("height", [560, 640, 900])
def test_the_playback_panel_shows_cameras_and_its_whole_note(qtbot, height: int) -> None:
    from neurowatch.models.camera import CameraConfig
    from neurowatch.widgets.playback_view import PlaybackView

    class Client:
        endpoint = "unix:/tmp/nw-layout-unused.sock"

    cameras = [CameraConfig(id=f"c{i}", name=f"Camera {i}", url="") for i in range(256)]
    view = PlaybackView(Client(), cameras)
    qtbot.addWidget(view)
    view.resize(1240, height)
    view.show()
    qtbot.wait(50)
    # The lowest main window (720) leaves the page about 640.
    assert view.minimumSizeHint().height() <= 600
    view.resize(1240, height)
    qtbot.wait(30)
    rows = view._cam_list.viewport().height() / view._cam_list.sizeHintForRow(0)
    assert rows >= (3 if height == 560 else 4)
    note = view._zone_note
    assert note.height() >= note.heightForWidth(note.width())
    note.setText(note.text() + " and a longer name of a time zone that takes another line")
    qtbot.wait(30)
    assert note.height() >= note.heightForWidth(note.width())


def test_the_gaps_of_the_video_wall_are_dark_in_the_light_theme(qtbot, light) -> None:
    from neurowatch.widgets.video_wall import VideoWallWidget

    # Inside a window, as in the app: only a window paints its own colour.
    window = QMainWindow()
    qtbot.addWidget(window)
    wall = VideoWallWidget()
    window.setCentralWidget(wall)
    wall.set_grid(2, 2)
    window.resize(800, 520)
    window.show()
    qtbot.wait(50)
    picture = window.grab().toImage()
    gap = wall._grid.cellRect(0, 0).right() + 1
    for x, y in ((0, 0), (799, 519), (gap, 260)):
        assert QColor(picture.pixel(x, y)).lightness() < 40, (x, y)
