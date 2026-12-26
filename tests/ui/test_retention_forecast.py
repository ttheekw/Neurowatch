"""The retention forecast in Settings → Recording: what it shows, the targets
and their checks, and that the recorder is only asked off the UI thread."""

from __future__ import annotations

import pytest

from neurowatch.dialogs import settings_dialog
from neurowatch.dialogs.settings_dialog import SettingsDialog
from neurowatch.ipc.sync_client import IpcError
from neurowatch.models.retention_forecast import (
    CameraForecast,
    RetentionForecast,
    RetentionTarget,
    about_days,
    parse_target_days,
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
def quiet(monkeypatch):
    """No drive scan, no status reads and no forecast read on their own."""
    for name in (
        "_scan_drives",
        "_read_archive_status",
        "_read_failover_status",
        "_read_decoder_status",
    ):
        monkeypatch.setattr(SettingsDialog, name, lambda self: None)
    reads: list[str] = []
    monkeypatch.setattr(
        SettingsDialog, "_read_retention_forecast", lambda self: reads.append("read")
    )
    return reads


def dialog(qtbot, target: object = None, *, endpoint: str | None = "unix:/tmp/nw.sock"):
    recording: dict = {"storage_path": "/rec"}
    if target is not None:
        recording["retention_target"] = target
    dlg = SettingsDialog({"recording": recording}, ipc_endpoint=endpoint)
    qtbot.addWidget(dlg)
    return dlg


def test_targets_are_whole_days_or_empty() -> None:
    assert parse_target_days("") is None
    assert parse_target_days("  ") is None
    assert parse_target_days("30") == 30
    assert parse_target_days(" 14 days") == 14
    assert parse_target_days("1 day") == 1
    assert parse_target_days("3650") == 3650
    for bad in ("0", "3651", "-3", "7.5", "abc", "30d"):
        with pytest.raises(ValueError):
            parse_target_days(bad)


def test_the_forecast_reads_older_or_odd_answers_safely() -> None:
    missing = RetentionForecast.from_json(None)
    assert not missing.available and missing.message
    waiting = RetentionForecast.from_json(
        {"available": False, "message": "The retention forecast is not available yet."}
    )
    assert waiting.message == "The retention forecast is not available yet."
    odd = RetentionForecast.from_json(
        {"available": True, "overall": "x", "cameras": [{"name": "no id"}, 5], "warnings": [1]}
    )
    assert odd.available and odd.cameras == () and odd.warnings == ()
    full = RetentionForecast.from_json(FORECAST)
    assert full.detail_text() == "Recording about 40.0 GB/day; the drive fills in about 4 days."
    steady = RetentionForecast.from_json(
        {**FORECAST, "overall": {"state": "steady", "bytes_per_day": GB}}
    )
    assert "oldest footage is deleted" in steady.detail_text()
    garage = full.cameras[1]
    assert garage.rate_text() == "10.0 GB/day (early estimate)"
    assert garage.projected_text() == "about 5 days (limit 50.0 GB)"
    assert CameraForecast(id="x", name="x").kept_text() == "No recordings"
    assert about_days(0.4) == "less than a day" and about_days(None) == "—"
    target = RetentionTarget.from_json({"days": 0, "cameras": {"a": 14, "b": True, "c": 9999}})
    assert target == RetentionTarget(days=None, cameras={"a": 14})


def test_the_dialog_shows_the_forecast_warnings_and_causes(qtbot, quiet) -> None:
    dlg = dialog(qtbot, {"days": 30, "cameras": {"cam-2": 14}})
    assert quiet == ["read"], "read once, in the background"
    assert dlg._forecast_warning.isHidden() and dlg._camera_forecasts.isHidden()
    dlg._on_retention_forecast(RetentionForecast.from_json(FORECAST))
    assert dlg._forecast_summary.text() == FORECAST["summary"]
    assert not dlg._forecast_detail.isHidden()
    assert "fills in about 4 days" in dlg._forecast_detail.text()
    assert not dlg._forecast_warning.isHidden()
    assert dlg._forecast_warning.text().startswith("You asked for 30 days")
    assert "Garage: you asked for 14 days" in dlg._forecast_warning.text()
    assert dlg._forecast_warning.property("tone") == "warning"
    assert dlg._forecast_causes.text() == (
        "Why: Garage started recording on 22 Dec 2026 and adds about 10 GB/day."
    )
    # One row per camera.
    assert not dlg._camera_forecasts.isHidden()
    front = [label.text() for label in dlg._camera_row_labels["cam-1"]]
    assert front == [
        "Front door",
        "Since 3 Dec 2026 · about 21 days",
        "30.0 GB/day",
        "75%",
        "about 25 days",
    ]
    garage = dlg._camera_row_labels["cam-2"]
    assert garage[4].property("tone") == "warning"
    assert garage[4].toolTip().startswith("Garage:")
    assert dlg._camera_target_edits["cam-2"].text() == "14"
    assert dlg._camera_target_edits["cam-1"].text() == ""

    # A refresh with the target met: the warning and the reasons go; typed
    # targets stay.
    dlg._camera_target_edits["cam-1"].setText("7")
    calm = {**FORECAST, "warnings": [], "causes": []}
    calm["cameras"] = [{**camera, "warning": None} for camera in FORECAST["cameras"]]
    dlg._on_retention_forecast(RetentionForecast.from_json(calm))
    assert dlg._forecast_warning.isHidden() and dlg._forecast_causes.isHidden()
    assert dlg._camera_target_edits["cam-1"].text() == "7"
    assert garage[4].property("tone") == "muted"
    assert len(dlg._camera_row_labels) == 2, "rows are updated, not added again"


def test_many_cameras_wait_for_a_click_and_come_a_few_at_a_time(qtbot, quiet) -> None:
    """256 rows at once would hold up the video wall behind the dialog."""
    many = {
        **FORECAST,
        "cameras": [
            {**FORECAST["cameras"][0], "id": f"cam-{n}", "name": f"C{n}"} for n in range(256)
        ],
    }
    dlg = dialog(qtbot, {"days": 30, "cameras": {"cam-200": 14}})
    dlg._on_retention_forecast(RetentionForecast.from_json(many))
    assert dlg._camera_row_labels == {} and dlg._camera_forecasts.isHidden()
    assert dlg._each_camera.text() == "Show Each of 256 Cameras"
    # Rows not shown keep their saved targets.
    assert dlg.get_config()["recording"]["retention_target"]["cameras"] == {"cam-200": 14}
    dlg._each_camera.click()
    assert dlg._each_camera.isHidden()
    assert len(dlg._camera_row_labels) == settings_dialog.FORECAST_ROWS
    qtbot.waitUntil(lambda: len(dlg._camera_row_labels) == 256)
    assert dlg._camera_target_edits["cam-200"].text() == "14"


def test_targets_are_checked_and_saved(qtbot, quiet) -> None:
    dlg = dialog(qtbot, {"days": 30, "cameras": {"cam-2": 14, "gone": 5}})
    assert dlg._target_days.text() == "30"
    dlg._on_retention_forecast(RetentionForecast.from_json(FORECAST))
    # Unchanged: saved as it was (a camera not listed keeps its target).
    assert dlg.get_config()["recording"]["retention_target"] == {
        "days": 30,
        "cameras": {"cam-2": 14, "gone": 5},
    }
    dlg._target_days.setText("abc")
    assert not dlg._target_error.isHidden()
    assert "whole number" in dlg._target_error.text()
    dlg.accept()
    assert dlg.result() != SettingsDialog.DialogCode.Accepted, "not saved while invalid"
    assert dlg.current_page() == "recording"
    dlg._target_days.setText("4000")
    assert "1 to 3650" in dlg._target_error.text()
    dlg._target_days.setText("")
    assert dlg._target_error.isHidden()
    dlg._camera_target_edits["cam-1"].setText("10")
    dlg._camera_target_edits["cam-2"].setText("")
    assert dlg.get_config()["recording"]["retention_target"] == {
        "days": None,
        "cameras": {"cam-1": 10, "gone": 5},
    }
    dlg.accept()
    assert dlg.result() == SettingsDialog.DialogCode.Accepted


def test_a_recorder_without_targets_or_forecast_changes_nothing(qtbot, quiet) -> None:
    dlg = dialog(qtbot)
    assert "retention_target" not in dlg.get_config()["recording"]
    assert not dlg._target_days.parentWidget().isEnabled()
    # An older recorder: the method is missing; the card goes, nothing raises.
    dlg._on_retention_forecast(IpcError(-32601, "Method not found"))
    assert dlg._retention_card.isHidden()
    assert not dlg._forecast_timer.isActive()
    assert "retention_target" not in dlg.get_config()["recording"]

    # A recorder with targets that does not answer: says so, keeps working.
    dlg = dialog(qtbot, {"days": None, "cameras": {}})
    dlg._on_retention_forecast(TimeoutError("timed out"))
    assert dlg._forecast_summary.text() == "The retention forecast is not available."
    # A forecast already shown stays through a failed refresh.
    dlg._on_retention_forecast(RetentionForecast.from_json(FORECAST))
    dlg._on_retention_forecast(OSError("connection refused"))
    assert dlg._forecast_summary.text() == FORECAST["summary"]
    # Before the first measurement.
    dlg._on_retention_forecast(
        RetentionForecast.from_json({"available": False, "message": "Not available yet."})
    )
    assert dlg._forecast_summary.text() == "Not available yet."
    assert dlg._forecast_warning.isHidden()


def test_without_a_recorder_nothing_is_asked(qtbot, monkeypatch) -> None:
    monkeypatch.setattr(SettingsDialog, "_scan_drives", lambda self: None)
    started: list[str] = []
    monkeypatch.setattr(
        settings_dialog._RetentionForecastWorker, "start", lambda self: started.append("x")
    )
    dlg = dialog(qtbot, endpoint=None)
    assert started == [] and dlg._forecast_worker is None
    assert not dlg._forecast_timer.isActive()
    assert dlg._retention_card.isHidden()


def test_the_forecast_is_read_in_a_worker_and_refreshed_only_while_shown(
    qtbot, monkeypatch
) -> None:
    for name in (
        "_scan_drives",
        "_read_archive_status",
        "_read_failover_status",
        "_read_decoder_status",
    ):
        monkeypatch.setattr(SettingsDialog, name, lambda self: None)
    started: list[object] = []
    monkeypatch.setattr(
        settings_dialog._RetentionForecastWorker, "start", lambda self: started.append(self)
    )
    dlg = dialog(qtbot, {"days": 30, "cameras": {}})
    assert len(started) == 1, "the dialog only starts a worker; it never calls the recorder"
    assert dlg._forecast_timer.isActive()
    assert dlg._forecast_timer.interval() == settings_dialog.FORECAST_REFRESH_MS
    # One read at a time.
    dlg._read_retention_forecast()
    assert len(started) == 1
    dlg._forecast_worker = None
    # Hidden, or another page shown: the timer does not read.
    dlg._refresh_retention_forecast()
    assert len(started) == 1
    dlg.show()
    dlg._nav.setCurrentRow(list(settings_dialog.TABS).index("general"))
    dlg._refresh_retention_forecast()
    assert len(started) == 1
    dlg._nav.setCurrentRow(list(settings_dialog.TABS).index("recording"))
    dlg._refresh_retention_forecast()
    assert len(started) == 2
    dlg._forecast_worker = None
    dlg.reject()
    assert not dlg._forecast_timer.isActive(), "closing stops the refresh"


def test_the_worker_asks_for_the_cached_forecast(monkeypatch) -> None:
    calls: list[tuple[str, object]] = []

    class Client:
        def __init__(self, endpoint):
            assert endpoint == "unix:/isolated-test"

        def call(self, method, params):
            calls.append((method, params))
            return FORECAST

    monkeypatch.setattr(settings_dialog, "SyncIpcClient", Client)
    results: list[object] = []
    worker = settings_dialog._RetentionForecastWorker("unix:/isolated-test")
    worker.done.connect(results.append)
    worker.run()
    assert calls == [("storage.retention_forecast", {})]
    assert isinstance(results[0], RetentionForecast) and results[0].available

    class Broken(Client):
        def call(self, method, params):
            raise IpcError(-32601, "Method not found")

    monkeypatch.setattr(settings_dialog, "SyncIpcClient", Broken)
    worker = settings_dialog._RetentionForecastWorker("unix:/isolated-test")
    worker.done.connect(results.append)
    worker.run()
    assert isinstance(results[1], IpcError)
