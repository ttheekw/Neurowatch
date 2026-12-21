"""Every recorder time on screen follows the recorder's time zone, with this
process in UTC and the recorder elsewhere: events, the timeline, playback,
export, the audit log, bookmarks, alerts, plugins, failover status and
Settings → General → Time zone."""

from __future__ import annotations

import datetime as dt
import os
import time
from collections.abc import Callable, Iterator
from typing import Any

import pytest

from neurowatch.utils import recorder_time


def ms(text: str) -> int:
    return int(dt.datetime.fromisoformat(text).timestamp() * 1000)


def effective(name: str | None, source: str = "setting", minutes: int = 0, abbr: str = "") -> dict:
    return {"name": name, "source": source, "utc_offset_minutes": minutes, "abbreviation": abbr}


def use(name: str, source: str = "setting") -> None:
    recorder_time.update({"timezone_effective": effective(name, source)})


@pytest.fixture
def utc_process() -> Iterator[Callable[[str], None]]:
    """This process runs in UTC (``TZ=UTC``), as a container without ``TZ``."""
    if not hasattr(time, "tzset"):
        pytest.skip("TZ cannot be changed in a running process here")
    saved = os.environ.get("TZ")

    def set_tz(name: str) -> None:
        os.environ["TZ"] = name
        time.tzset()

    set_tz("UTC")
    yield set_tz
    if saved is None:
        os.environ.pop("TZ", None)
    else:
        os.environ["TZ"] = saved
    time.tzset()


# ---------------------------------------------------------------------------
# Events
# ---------------------------------------------------------------------------


def test_event_times_days_and_headings_follow_the_recorder(utc_process) -> None:
    from neurowatch.models import events

    use("Asia/Tokyo")
    at = ms("2026-12-20T16:05:09+00:00")  # 01:05 on the 21st in Tokyo
    now = ms("2026-12-21T02:00:00+00:00")  # 11:00 in Tokyo
    assert events.clock_text(at) == "01:05:09"
    assert events.full_time_text(at) == "2026-12-21 01:05:09"
    assert events.day_key(at) == (2026, 12, 21)
    assert events.day_text(at, now) == "Today", "in UTC it was yesterday"
    assert events.day_text(at - 86_400_000, now) == "Yesterday"
    assert events.when_text(at, now) == "01:05:09"
    assert events.day_text(ms("2025-06-01T03:00:00+00:00"), now) == "Sunday 1 June 2025"


def test_the_event_list_groups_days_by_the_recorders_calendar(qtbot, utc_process) -> None:
    from neurowatch.models.events import Event
    from neurowatch.widgets.event_list import EventListModel

    use("America/New_York")
    model = EventListModel()
    late_ms = ms("2026-07-05T03:30:00+00:00")  # 23:30 on the 4th
    early_ms = ms("2026-07-04T13:00:00+00:00")  # 09:00 on the 4th
    late = Event(1, "motion", "cam-1", late_ms, late_ms)
    early = Event(2, "motion", "cam-1", early_ms, early_ms)
    model.set_events([late, early])
    assert [model.event_at(r) is None for r in range(model.rowCount())] == [True, False, False]
    use("Asia/Tokyo")  # 12:30 on the 5th and 22:00 on the 4th: two days
    model.set_events(model.events)
    assert model.rowCount() == 4


def test_events_today_and_custom_days_are_recorder_days(qtbot, utc_process) -> None:
    from neurowatch.widgets.events_view import EventsView

    use("Asia/Tokyo")
    view = EventsView(None, [])
    qtbot.addWidget(view)
    now = ms("2026-12-20T16:00:00+00:00")  # 01:00 on the 21st in Tokyo
    assert view._range_params("today", now) == {"from_ms": ms("2026-12-20T15:00:00+00:00")}
    assert view._range_params("24h", now) == {"from_ms": now - 86_400_000}
    view._from_date.setDate(recorder_time.qdate_for(dt.date(2026, 12, 1)))
    view._to_date.setDate(recorder_time.qdate_for(dt.date(2026, 12, 2)))
    assert view._range_params("custom", now) == {
        "from_ms": ms("2026-12-01T00:00:00+09:00"),
        "to_ms": ms("2026-12-03T00:00:00+09:00") - 1,
    }
    assert recorder_time.date_from_qdate(view._to_date.date()) == dt.date(2026, 12, 2)
    view._range_filter.setCurrentIndex(view._range_filter.findData("today"))
    today = view._filter_params()["from_ms"]
    assert today == recorder_time.local_midnight_ms(recorder_time.today())

    use("America/New_York")  # Today begins elsewhere: loaded again
    view.recorder_zone_changed()
    assert view._search_timer.isActive()
    assert view._filter_params()["from_ms"] == recorder_time.local_midnight_ms(
        recorder_time.today()
    )


def test_events_date_pickers_open_on_the_recorders_today(qtbot) -> None:
    from neurowatch.widgets.events_view import EventsView

    use("Pacific/Kiritimati")
    view = EventsView(None, [])
    qtbot.addWidget(view)
    assert recorder_time.date_from_qdate(view._to_date.date()) == recorder_time.today()
    assert view._from_date.date().daysTo(view._to_date.date()) == 6


# ---------------------------------------------------------------------------
# Timeline
# ---------------------------------------------------------------------------


def test_ruler_marks_whole_recorder_hours_in_a_half_hour_zone(utc_process) -> None:
    from neurowatch.widgets.playback_timeline import ruler_ticks, tick_label

    use("Asia/Kolkata")  # UTC+05:30: whole hours there are half past in UTC
    start = ms("2026-12-21T00:00:00+00:00")
    step, ticks = ruler_ticks(start, start + 6 * 3_600_000, 600)
    assert step == 3_600_000
    assert ticks and all(t % 3_600_000 == 1_800_000 for t in ticks)
    assert [recorder_time.to_local(t).minute for t in ticks] == [0] * len(ticks)
    assert tick_label(ticks[0], step) == recorder_time.strftime("%H:%M", ticks[0])
    assert tick_label(ticks[0], step) == "06:00"


def test_ruler_days_start_at_the_recorders_midnight(utc_process) -> None:
    from neurowatch.widgets.playback_timeline import ruler_ticks, tick_label

    use("Asia/Tokyo")
    start = ms("2026-12-01T00:00:00+00:00")
    step, ticks = ruler_ticks(start, start + 10 * 86_400_000, 900)
    assert step == 86_400_000
    assert all(recorder_time.to_local(t).time() == dt.time(0) for t in ticks)
    assert ticks[0] == ms("2026-12-01T15:00:00+00:00")
    assert tick_label(ticks[0], step) == "Dec 02"


def test_ruler_marks_stay_on_midnight_and_hours_across_a_clock_change(utc_process) -> None:
    from neurowatch.widgets.playback_timeline import ruler_ticks

    use("America/New_York")
    start = ms("2026-03-05T00:00:00+00:00")
    _, days = ruler_ticks(start, start + 7 * 86_400_000, 900)
    assert all(recorder_time.to_local(t).time() == dt.time(0) for t in days)
    assert {recorder_time.offset_ms(t) for t in days} == {-5 * 3_600_000, -4 * 3_600_000}

    night = ms("2026-03-08T04:00:00+00:00")  # 23:00 EST, then 02:00 is skipped
    step, hours = ruler_ticks(night, night + 6 * 3_600_000, 800)
    assert step == 3_600_000
    walls = [recorder_time.to_local(t).hour for t in hours]
    assert walls == [23, 0, 1, 3, 4, 5, 6] or walls == [0, 1, 3, 4, 5, 6]
    assert len(set(hours)) == len(hours)


def test_timeline_day_bands_tooltips_and_time_label_repaint_in_a_new_zone(
    qtbot, utc_process
) -> None:
    from neurowatch.widgets.playback_timeline import PlaybackTimeline, _ms_to_hms

    use("Asia/Tokyo")
    timeline = PlaybackTimeline()
    qtbot.addWidget(timeline)
    timeline.resize(1000, 200)
    start = ms("2026-12-20T00:00:00+00:00")
    timeline.set_range(start, start + 2 * 86_400_000)
    timeline.set_playhead(start)
    assert timeline._time_label.text() == "Dec 20 09:00:00"
    assert _ms_to_hms(start) == "09:00:00"
    if timeline.ruler_height() > 22:
        bands = timeline._day_bands()
        assert bands[1][0] == ms("2026-12-20T15:00:00+00:00"), "the 21st begins at Tokyo midnight"
    use("America/New_York")
    timeline.recorder_zone_changed()
    assert timeline._time_label.text() == "Dec 19 19:00:00"


# ---------------------------------------------------------------------------
# Playback and export pickers
# ---------------------------------------------------------------------------


def _playback_view(qtbot, monkeypatch):
    from neurowatch.widgets import playback_view

    class Ipc:
        endpoint = ""

        def call(self, *_args, **_kwargs):
            return None

    view = playback_view.PlaybackView(Ipc(), [])
    qtbot.addWidget(view)
    loads: list[list] = []
    monkeypatch.setattr(view, "_start_worker", lambda batch, *_a, **_k: loads.append(batch))
    return view, loads


def test_playback_range_and_note_follow_the_recorder_and_a_change_keeps_the_range(
    qtbot, monkeypatch, utc_process
) -> None:
    use("Asia/Tokyo")
    view, _ = _playback_view(qtbot, monkeypatch)
    assert view._zone_note.text() == recorder_time.shown_in_text()
    assert "Asia/Tokyo (UTC+09:00)" in view._zone_note.text()
    assert "local time zone" not in view._zone_note.text()
    moment = ms("2026-12-21T03:04:05+00:00")
    monkeypatch.setattr(view, "_on_load", lambda: None)
    view.show_moment("cam-a", moment)
    view._from_dt.setDisplayFormat("yyyy-MM-dd HH:mm")
    shown = view._from_dt.text()
    first = recorder_time.ms_from_qdatetime(view._from_dt.dateTime())
    assert shown == recorder_time.strftime("%Y-%m-%d %H:%M", first)
    assert shown.startswith("2026-12-21 1"), "Tokyo afternoon, not the UTC morning"

    use("America/New_York")
    view.recorder_zone_changed()
    assert "America/New_York" in view._zone_note.text()
    assert recorder_time.ms_from_qdatetime(view._from_dt.dateTime()) == first, "same instants"
    assert view._from_dt.text().startswith("2026-12-20 2")


def test_export_fields_and_the_default_clip_name_use_the_recorder_zone(utc_process) -> None:
    from neurowatch.models.clip_export import default_clip_name

    use("Asia/Tokyo")
    assert default_clip_name("Front Door", ms("2026-12-20T16:05:09+00:00")) == (
        "Front_Door_2026-12-21_01-05-09.mp4"
    )
    use("America/New_York")
    assert default_clip_name("Gate", ms("2026-11-01T05:30:00+00:00")) == (
        "Gate_2026-11-01_01-30-00.mp4"
    )


def test_an_event_export_fills_the_pickers_in_recorder_time(
    qtbot, monkeypatch, utc_process
) -> None:
    from neurowatch.dialogs import export_video_dialog
    from neurowatch.dialogs.export_video_dialog import ExportVideoDialog
    from neurowatch.models.camera import CameraConfig
    from neurowatch.models.events import Event

    class Worker:
        def isRunning(self) -> bool:  # noqa: N802
            return False

    use("Asia/Tokyo")
    batches: list[list] = []
    camera = CameraConfig(id="cam-a", name="Gate", url="rtsp://x/a")
    dialog = ExportVideoDialog([camera], "unix:/tmp/nw-test.sock", camera_id="cam-a")
    qtbot.addWidget(dialog)
    monkeypatch.setattr(
        dialog, "_run", lambda calls, handler=None: batches.append(calls) or Worker()
    )
    monkeypatch.setattr(export_video_dialog, "FrameReaderThread", lambda *a, **k: None)
    at = ms("2026-12-20T16:05:00+00:00")
    dialog.load_event(Event(1, "motion", "cam-a", at, at + 5_000), now_ms=at + 60_000)
    assert dialog.from_edit.text().startswith("2026-12-21 01:0")
    params = next(p for calls in batches for m, p in calls if m == "playback.get_timeline")
    assert params["start_ms"] <= at - 10_000 < at + 15_000 <= params["end_ms"]
    assert params["end_ms"] - params["start_ms"] < 3_600_000
    assert dialog.from_edit.toolTip() == recorder_time.shown_in_text()
    dialog.shutdown()


# ---------------------------------------------------------------------------
# Audit log, bookmarks, alerts, plugins, failover, tiles
# ---------------------------------------------------------------------------


def test_audit_log_shows_and_filters_recorder_times(qtbot, monkeypatch, utc_process) -> None:
    from neurowatch.dialogs import audit_dialog

    calls: list[dict] = []

    class Client:
        def __init__(self, endpoint=None) -> None:
            pass

        def call(self, method, params=None, *, timeout=None):
            calls.append(params or {})
            return {
                "entries": [{"id": 1, "ts_ms": ms("2026-12-20T16:05:09+00:00"), "result": "ok"}]
            }

    use("Asia/Tokyo")
    monkeypatch.setattr(audit_dialog, "SyncIpcClient", Client)
    dialog = audit_dialog.AuditLogDialog(None)
    qtbot.addWidget(dialog)
    qtbot.waitUntil(lambda: dialog.table.rowCount() == 1)
    assert dialog.table.item(0, 0).text() == "2026-12-21 01:05:09"
    first = recorder_time.today() - dt.timedelta(days=audit_dialog.DEFAULT_DAYS)
    assert calls[0]["from_ms"] == recorder_time.local_midnight_ms(first)
    assert recorder_time.to_local(calls[0]["to_ms"]).time() == dt.time(23, 59, 59)
    assert audit_dialog.local_time(ms("2026-06-01T00:00:00+00:00")) == "2026-06-01 09:00:00"


def test_bookmark_alert_plugin_failover_and_tile_times(qtbot, utc_process) -> None:
    from neurowatch.dialogs.bookmark_dialog import BookmarkDialog
    from neurowatch.models.recording_failover import FailoverStatus
    from neurowatch.widgets.plugins_view import _midnight_ms, output_counts

    use("Asia/Tokyo")
    at = ms("2026-12-20T16:05:09+00:00")
    dialog = BookmarkDialog(None, [("cam-1", "Gate")], at)
    qtbot.addWidget(dialog)
    from PySide6.QtWidgets import QLabel

    texts = [label.text() for label in dialog.findChildren(QLabel)]
    assert "Mon 21 Dec 2026, 01:05:09" in texts

    now = ms("2026-12-20T16:00:00+00:00") / 1000  # 01:00 on the 21st in Tokyo
    assert _midnight_ms(now) == ms("2026-12-20T15:00:00+00:00")
    from neurowatch.models.events import Event

    today_ms = ms("2026-12-20T15:30:00+00:00")  # today in Tokyo
    yesterday_ms = ms("2026-12-20T14:30:00+00:00")  # yesterday there
    events = [
        Event(1, "motion", "c", today_ms, today_ms),
        Event(2, "motion", "c", yesterday_ms, yesterday_ms),
    ]
    assert output_counts(events, now) == (1, 1, 2), "last hour, Tokyo today, the week"

    status = FailoverStatus.from_json(
        {
            "configured": True,
            "path": "/spare",
            "ready": True,
            "locations": [{"path": "/rec", "reason": "missing", "since_ms": at}],
        }
    )
    assert "since 01:05" in status.summary()


def test_alerts_history_is_in_recorder_time(qtbot, utc_process) -> None:
    from neurowatch.dialogs import alerts_dialog

    use("Asia/Tokyo")
    dialog = alerts_dialog.AlertsDialog(None, [("cam-1", "Gate")])
    qtbot.addWidget(dialog)
    at = ms("2026-12-20T16:05:09+00:00")
    dialog._show_history(
        {"deliveries": [{"at_ms": at, "ok": True, "channel_name": "Mail", "title": "Motion"}]}
    )
    assert dialog._history.item(0).text().startswith("21 Dec 01:05:09 · Mail")


def test_a_playback_tile_shows_the_recorder_time(qtbot, utc_process) -> None:
    from neurowatch.widgets.cell_widget import CellWidget

    use("Asia/Tokyo")
    cell = CellWidget()
    qtbot.addWidget(cell)
    drawn: list[str] = []
    from PySide6.QtCore import QRect
    from PySide6.QtGui import QImage, QPainter, QPixmap

    cell._cached_strip = lambda _kind, key, _render: drawn.append(key[0]) or QPixmap(10, 10)  # type: ignore[method-assign]
    cell._mode = "playback"
    cell._overlay_ts_ms = ms("2026-12-20T16:05:09+00:00")

    image = QImage(400, 300, QImage.Format.Format_ARGB32)
    painter = QPainter(image)
    try:
        cell._draw_bottom_info(painter, QRect(0, 0, 400, 300))
    finally:
        painter.end()
    assert drawn and drawn[0].startswith("01:05:09  |")


# ---------------------------------------------------------------------------
# Settings → General → Time zone
# ---------------------------------------------------------------------------


def _settings(qtbot, config: dict[str, Any]):
    from neurowatch.dialogs.settings_dialog import SettingsDialog

    dialog = SettingsDialog(config)
    qtbot.addWidget(dialog)
    return dialog


SYSTEM_TOKYO = {
    "timezone": "",
    "timezone_effective": effective("Asia/Tokyo", "system", 540, "JST"),
}


def test_the_time_zone_row_shows_the_system_default_with_its_zone_and_offset(qtbot) -> None:
    dialog = _settings(qtbot, dict(SYSTEM_TOKYO))
    combo = dialog._timezone
    assert combo.isEnabled() and combo.isEditable()
    assert combo.itemText(0) == "System default (Asia/Tokyo, UTC+09:00)"
    assert combo.currentIndex() == 0
    assert dialog.timezone_setting() == ""
    note = dialog._timezone_note.text()
    assert "In use now: Asia/Tokyo (JST, UTC+09:00), from the system time zone." in note
    assert combo.findData("Europe/Berlin") > 0
    assert combo.findText("+09:00") < 0 and combo.findText("EST5EDT") < 0
    completer = combo.completer()
    assert completer is not None
    from PySide6.QtCore import Qt

    assert completer.filterMode() == Qt.MatchFlag.MatchContains
    completer.setCompletionPrefix("tokyo")
    found = [
        completer.completionModel().index(r, 0).data() for r in range(completer.completionCount())
    ]
    assert "Asia/Tokyo" in found


def test_saving_a_zone_sends_its_name(qtbot) -> None:
    dialog = _settings(qtbot, dict(SYSTEM_TOKYO))
    dialog._timezone.setCurrentIndex(dialog._timezone.findData("Europe/Berlin"))
    assert dialog.timezone_setting() == "Europe/Berlin"
    assert "Saving switches to Europe/Berlin (UTC+0" in dialog._timezone_note.text()
    config = dialog.get_config()
    assert config["timezone"] == "Europe/Berlin"
    dialog._timezone.setEditText("america/new_york")  # typed, any case
    assert dialog.get_config()["timezone"] == "America/New_York"


def test_choosing_system_default_clears_the_setting(qtbot) -> None:
    config = {
        "timezone": "Asia/Tokyo",
        "timezone_effective": effective("Asia/Tokyo", "setting", 540, "JST"),
    }
    dialog = _settings(qtbot, config)
    assert dialog._timezone.currentText() == "Asia/Tokyo"
    assert dialog._timezone.itemText(0) == "System default"
    assert "from the recorder's time zone setting" in dialog._timezone_note.text()
    assert dialog.get_config()["timezone"] == "Asia/Tokyo", "unchanged stays"
    dialog._timezone.setCurrentIndex(0)
    assert dialog.get_config()["timezone"] == ""
    assert "Saving goes back to the system time zone" in dialog._timezone_note.text()


def test_an_offset_typed_in_is_refused_and_keeps_the_dialog_open(qtbot) -> None:
    config = {
        "timezone": "Asia/Tokyo",
        "timezone_effective": effective("Asia/Tokyo", "setting", 540, "JST"),
    }
    dialog = _settings(qtbot, config)
    dialog._timezone.setEditText("+09:00")
    assert dialog.timezone_setting() is None
    assert dialog._timezone_note.property("tone") == "error"
    assert "UTC offsets" in dialog._timezone_note.text()
    dialog.accept()
    assert dialog.result() != dialog.DialogCode.Accepted
    assert dialog.current_page() == "general"
    assert dialog.get_config()["timezone"] == "Asia/Tokyo", "nothing valid typed: unchanged"
    dialog._timezone.setEditText("Asia/Seoul")
    dialog.accept()
    assert dialog.result() == dialog.DialogCode.Accepted


def test_a_zone_set_elsewhere_that_is_not_listed_still_shows(qtbot) -> None:
    config = {"timezone": "Etc/GMT-9", "timezone_effective": effective("Etc/GMT-9")}
    dialog = _settings(qtbot, config)
    assert dialog._timezone.currentText() == "Etc/GMT-9"
    assert dialog.get_config()["timezone"] == "Etc/GMT-9"


def test_an_older_recorder_has_no_time_zone_row_to_change(qtbot) -> None:
    dialog = _settings(qtbot, {"site_name": "Depot"})
    assert not dialog._timezone.isEnabled()
    assert "no time zone setting" in dialog._timezone_note.text()
    assert "timezone" not in dialog.get_config()
