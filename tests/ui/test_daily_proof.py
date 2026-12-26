"""The daily recording proof: its settings panel, the "Test my system"
dialog, and where both are reached (Settings, the ≡ menu, Diagnostics)."""

from __future__ import annotations

import threading
from typing import Any

import pytest
from PySide6.QtWidgets import QPushButton

# Imported under another name: pytest collects classes named Test*.
from neurowatch.dialogs.test_system_dialog import TONE_ROLE
from neurowatch.dialogs.test_system_dialog import TestSystemDialog as SystemCheckDialog
from neurowatch.models.daily_proof import (
    DailyProofConfigReply,
    DailyProofSettings,
    DigestOutcome,
    ProofJob,
    ProofReport,
    gap_list,
    offset_text,
    time_problem,
    zone_text,
)
from neurowatch.widgets.daily_proof_panel import DailyProofPanel

# -- a recorder's answers ------------------------------------------------------


def _camera(**fields: Any) -> dict:
    camera = {
        "id": "cam-1",
        "name": "Front Door",
        "schedule": "continuous",
        "verdict": "full",
        "scheduled_secs": 86_400,
        "recorded_secs": 86_400,
        "coverage_pct": 100.0,
        "gaps": [],
        "segment_count": 1440,
    }
    camera.update(fields)
    return camera


def _gap(start: str, end: str, start_ms: int) -> dict:
    return {
        "start_ts": start_ms,
        "end_ts": start_ms + 420_000,
        "duration_secs": 420,
        "label": f"{start}–{end}",
    }


def _report(level: str = "ok", cameras: list[dict] | None = None, **fields: Any) -> dict:
    report = {
        "generated_at_ms": 1_798_167_600_000,
        "window": "last_24h",
        "window_start_ms": 1_798_081_200_000,
        "window_end_ms": 1_798_167_600_000,
        "window_label": "24 Dec 11:57 – 25 Dec 11:57",
        "cameras": cameras if cameras is not None else [_camera()],
        "oldest_footage_ts": 1_797_000_000_000,
        "oldest_footage_days": 13,
        "storage": {
            "state": "ok",
            "drives": [{"path": "/rec", "state": "ok", "free_bytes": 400 * 1024**3}],
            "free_bytes": 400 * 1024**3,
            "total_bytes": 1000 * 1024**3,
            "error_events_24h": 0,
        },
        "alerts": {"state": "healthy", "channels": 2, "recent_ok": 5, "recent_failed": 0},
        "clocks_checked": True,
        "playback_checked": True,
        "summary": "Front Door recorded fully in the last 24 hours. Oldest footage: 13 days.",
        "level": level,
    }
    report.update(fields)
    return report


def _problem_report() -> dict:
    gappy = _camera(
        id="cam-2",
        name="Garage",
        verdict="gaps",
        coverage_pct=97.5,
        recorded_secs=84_240,
        gaps=[
            _gap("03:11", "03:40", 1_798_092_660_000),
            _gap("14:02", "14:09", 1_798_088_520_000),
            _gap("15:00", "15:07", 1_798_092_000_000),
            _gap("16:00", "16:07", 1_798_095_600_000),
        ],
        clock={"offset_secs": 192, "drifting": True},
        playback={"status": "unreadable", "path": "/rec/cam-2/a.mkv"},
    )
    dark = _camera(
        id="cam-3",
        name="Yard",
        verdict="no_footage",
        coverage_pct=0.0,
        recorded_secs=0,
        clock={"note": "no ONVIF service", "drifting": False},
        playback={"status": "no_recent_file"},
    )
    full = _camera(
        clock={"offset_secs": 1, "drifting": False},
        playback={
            "status": "verified",
            "path": "/rec/cam-1/b.mkv",
            "start_ts": 1_798_160_000_000,
            "end_ts": 1_798_160_060_000,
            "size_bytes": 4_000_000,
        },
    )
    events = _camera(id="cam-4", name="Gate", schedule="event_only", verdict="event_only")
    return _report(
        "error",
        [full, gappy, dark, events],
        storage={
            "state": "low",
            "drives": [{"path": "/rec", "state": "low", "free_bytes": 1024**3}],
            "free_bytes": 1024**3,
            "error_events_24h": 2,
        },
        alerts={
            "state": "failing",
            "channels": 1,
            "recent_ok": 0,
            "recent_failed": 3,
            "last_error": "Telegram said 401",
        },
        summary="1 of 3 cameras recorded fully in the last 24 hours. Garage: 4 gaps.",
    )


class _FakeRecorder:
    """``recording.proof.*`` as the recorder answers them; the check runs for
    ``steps`` status reads, then finishes with ``report``."""

    def __init__(self, report: dict | None = None, steps: int = 2) -> None:
        self.calls: list[tuple[str, dict]] = []
        self.threads: set[int] = set()
        self.config: dict = {
            "enabled": False,
            "send_time": "08:00",
            "include_clock_check": True,
            "channel_ids": [],
        }
        self.channels = [
            {"id": "desk", "name": "This computer", "kind": "desktop", "enabled": True},
            {"id": "bot", "name": "Family", "kind": "telegram", "enabled": True},
        ]
        self.report = report or _report()
        self.steps = steps
        self.job: dict | None = None
        self.cancelled = False
        self.last_report: dict | None = None
        self.fail: set[str] = set()

    def __call__(self, method: str, params: dict, timeout: float) -> Any:
        self.calls.append((method, dict(params)))
        self.threads.add(threading.get_ident())
        if method in self.fail:
            raise RuntimeError(f"{method} refused")
        if method == "recording.proof.config.get":
            return self._config_reply()
        if method == "recording.proof.config.set":
            self.config = {**self.config, **params}
            return self._config_reply()
        if method == "recording.proof.start":
            already = self.job is not None and self.job["state"] == "running"
            if not already:
                self.cancelled = False
                self.job = {
                    "id": (self.job or {}).get("id", 0) + 1,
                    "state": "running",
                    "stage": "Reading the recording index",
                    "progress": 0.1,
                    "window": params.get("window", "last_24h"),
                    "reads": 0,
                }
            assert self.job is not None
            return {"job_id": self.job["id"], "already_running": already}
        if method == "recording.proof.status":
            job = self.job
            if job is None:
                return {"job": None}
            if job["state"] == "running":
                job["reads"] += 1
                if self.cancelled:
                    job["state"] = "cancelled"
                elif job["reads"] > self.steps:
                    job["state"] = "done"
                    job["progress"] = 1.0
                    job["report"] = self.report
                    self.last_report = self.report
                else:
                    job["progress"] = min(0.9, 0.3 * job["reads"])
                    job["stage"] = "Checking camera clocks"
            return {"job": {k: v for k, v in job.items() if k != "reads"}}
        if method == "recording.proof.cancel":
            self.cancelled = True
            return {"cancelled": True}
        if method == "recording.proof.last_report":
            return {"report": self.last_report, "last_digest": None}
        if method == "recording.proof.send_digest":
            return {
                "sent_at_ms": 1_798_167_700_000,
                "title": "Recording proof (test) · Home",
                "summary": self.report["summary"],
                "test": True,
                "deliveries": [
                    {"channel_id": "desk", "channel_name": "This computer", "ok": True},
                    {
                        "channel_id": "bot",
                        "channel_name": "Family",
                        "ok": False,
                        "error": "Telegram said 401",
                    },
                ],
            }
        raise AssertionError(f"unexpected {method}")

    def _config_reply(self) -> dict:
        return {
            "config": dict(self.config),
            "channels": list(self.channels),
            "timezone": {"name": "Asia/Tokyo", "abbreviation": "JST", "utc_offset_minutes": 540},
            "last_digest": None,
        }

    def methods(self) -> list[str]:
        return [method for method, _ in self.calls]


@pytest.fixture(autouse=True)
def _workers_finish(qtbot):
    """Every background call has ended before the next test."""
    yield
    from neurowatch.dialogs import test_system_dialog
    from neurowatch.widgets import daily_proof_panel

    qtbot.waitUntil(
        lambda: not test_system_dialog._LIVE_WORKERS and not daily_proof_panel._LIVE_WORKERS,
        timeout=3000,
    )


# -- the model -----------------------------------------------------------------


def test_send_times_are_24_hour_hh_mm() -> None:
    for good in ("00:00", "08:00", "23:59", " 07:30 "):
        assert time_problem(good) is None, good
    for bad in ("24:00", "8:00", "08:60", "0800", "", "noon", "08:00:00"):
        assert time_problem(bad) is not None, bad
    assert DailyProofSettings(send_time="25:00").problem() is not None
    assert DailyProofSettings().problem() is None


def test_settings_read_and_written_like_the_recorder() -> None:
    assert DailyProofSettings.from_json(None) == DailyProofSettings()
    settings = DailyProofSettings.from_json(
        {
            "enabled": True,
            "send_time": "06:15",
            "include_clock_check": False,
            "channel_ids": ["bot", 3],
        }
    )
    assert settings == DailyProofSettings(True, "06:15", False, ["bot"])
    assert settings.to_json() == {
        "enabled": True,
        "send_time": "06:15",
        "include_clock_check": False,
        "channel_ids": ["bot"],
    }
    reply = DailyProofConfigReply.from_json(_FakeRecorder()._config_reply())
    assert [c.label for c in reply.channels] == ["This computer (desktop)", "Family (Telegram)"]
    assert reply.timezone == "Asia/Tokyo (JST)"
    assert zone_text({"utc_offset_minutes": -330}) == "UTC-05:30"
    assert zone_text(None) == "the recorder's time zone"


def test_a_report_reads_into_words() -> None:
    report = ProofReport.from_json(_problem_report())
    assert report is not None
    assert report.tone == "error" and report.headline == "Something needs attention now"
    full, gappy, dark, events = report.cameras
    assert full.status_text == "Recorded fully (100%)" and full.tone == "success"
    assert gappy.status_text == (
        "4 gaps: 03:11–03:40, 14:02–14:09, 15:00–15:07, +1 more (97.5% recorded)"
    )
    assert gappy.tone == "warning"
    assert dark.status_text == "No footage" and dark.tone == "error"
    assert events.status_text == "Records events only" and events.tone == "muted"
    assert gappy.clock is not None and gappy.clock.text == "+3m 12s" and gappy.clock.drifting
    assert dark.clock is not None and dark.clock.text == "no ONVIF service"
    assert gappy.playback is not None and gappy.playback.text == "Does not open"
    assert full.preview_moment() == 1_798_160_000_000, "the latest recording checked"
    assert gappy.preview_moment() == 1_798_092_660_000 - 30_000, "just before the first gap"
    assert dark.preview_moment() is None
    assert report.storage.text == "Almost full: 1.0 GB free; 2 storage errors in the last 24 hours"
    assert report.storage.tone == "warning"
    assert report.alerts.text == "3 recent failures: Telegram said 401"
    assert report.oldest_footage_text == "13 days"
    healthy = ProofReport.from_json(_report())
    assert healthy is not None and healthy.tone == "success"
    assert healthy.storage.text == "OK, 400 GB free of 1.0 TB"
    assert healthy.alerts.text == "2 channels; 5 alerts delivered"
    missing = ProofReport.from_json(
        _report(
            "error",
            storage={
                "state": "missing",
                "drives": [
                    {"path": "/rec", "state": "missing", "reason": "the drive is unplugged"}
                ],
            },
        )
    )
    assert missing is not None and missing.storage.text == "Missing: the drive is unplugged"
    assert ProofReport.from_json(None) is None


def test_words_for_offsets_gaps_and_jobs() -> None:
    assert [offset_text(s) for s in (0, -45, 192, 3720)] == ["+0s", "-45s", "+3m 12s", "+1h 2m"]
    assert gap_list([]) == "No gaps"
    job = ProofJob.from_json({"id": 3, "state": "running", "progress": 7, "window": "yesterday"})
    assert job is not None and job.running and job.progress == 1.0
    assert ProofJob.from_json({"state": "done"}) is None
    digest = DigestOutcome.from_json(
        {"deliveries": [{"channel_name": "Phone", "ok": False, "error": "timed out"}]}
    )
    assert digest is not None and not digest.ok
    assert digest.text == "Not delivered to Phone: timed out."
    nowhere = DigestOutcome.from_json({"deliveries": []})
    assert nowhere is not None and "add an alert channel" in nowhere.text


# -- the settings panel ------------------------------------------------------------


def test_the_panel_reads_and_saves_the_daily_proof(app, qtbot) -> None:
    recorder = _FakeRecorder()
    panel = DailyProofPanel(rpc=recorder)
    qtbot.addWidget(panel)
    qtbot.waitUntil(lambda: panel.save_button.isEnabled())
    assert "Asia/Tokyo (JST)" in panel.zone_label.text(), "labelled as recorder time"
    assert not panel.time_edit.isEnabled(), "off: nothing else to set"
    assert panel.channel_list.count() == 2
    assert panel.status_label.text() == "The daily proof is off."

    panel.enabled_box.setChecked(True)
    assert panel.time_edit.isEnabled() and not panel.channel_list.isEnabled()
    panel.time_edit.setTime(panel.time_edit.time().fromString("07:45", "HH:mm"))
    panel.clock_box.setChecked(False)
    panel.all_channels_box.setChecked(False)
    assert panel.channel_list.isEnabled()
    from PySide6.QtCore import Qt

    panel.channel_list.item(1).setCheckState(Qt.CheckState.Checked)
    panel.save_button.click()
    qtbot.waitUntil(lambda: panel.status_label.text().startswith("Saved"))
    method, sent = recorder.calls[-1]
    assert method == "recording.proof.config.set"
    assert sent == {
        "enabled": True,
        "send_time": "07:45",
        "include_clock_check": False,
        "channel_ids": ["bot"],
    }
    assert "07:45" in panel.status_label.text()
    assert threading.get_ident() not in recorder.threads, "no call on the Qt main thread"


def test_the_panel_needs_a_channel_when_not_sending_to_all(app, qtbot) -> None:
    recorder = _FakeRecorder()
    panel = DailyProofPanel(rpc=recorder)
    qtbot.addWidget(panel)
    qtbot.waitUntil(lambda: panel.save_button.isEnabled())
    panel.enabled_box.setChecked(True)
    panel.all_channels_box.setChecked(False)
    panel.save_button.click()
    assert "Pick at least one channel" in panel.error_label.text()
    assert recorder.methods() == ["recording.proof.config.get"]


def test_the_panel_reports_a_recorder_that_does_not_answer(app, qtbot) -> None:
    recorder = _FakeRecorder()
    recorder.fail.add("recording.proof.config.get")
    panel = DailyProofPanel(rpc=recorder)
    qtbot.addWidget(panel)
    qtbot.waitUntil(lambda: bool(panel.error_label.text()))
    assert "Could not read" in panel.status_label.text()
    assert not panel.save_button.isEnabled()


def test_the_panel_asks_for_the_test(app, qtbot) -> None:
    panel = DailyProofPanel(rpc=_FakeRecorder())
    qtbot.addWidget(panel)
    with qtbot.waitSignal(panel.test_system_requested, timeout=500):
        panel.test_button.click()


# -- the dialog --------------------------------------------------------------------


def _dialog(qtbot, recorder: _FakeRecorder, **kwargs: Any) -> SystemCheckDialog:
    dialog = SystemCheckDialog(None, rpc=recorder, poll_ms=10, **kwargs)
    qtbot.addWidget(dialog)
    return dialog


def test_a_healthy_check_shows_green(app, qtbot) -> None:
    recorder = _FakeRecorder(_report())
    dialog = _dialog(qtbot, recorder)
    assert not dialog.run_button.isEnabled() and dialog.cancel_button.isEnabled()
    qtbot.waitUntil(lambda: dialog.report() is not None, timeout=3000)
    assert recorder.calls[0] == (
        "recording.proof.start",
        {"window": "last_24h", "verify_playback": True, "check_clocks": True},
    )
    assert dialog.headline_label.text() == "Everything checks out"
    assert dialog.headline_label.property("tone") == "success"
    assert dialog.summary_label.text().startswith("Front Door recorded fully")
    assert dialog.oldest_label.text() == "13 days"
    assert dialog.drive_label.text().startswith("OK")
    assert dialog.table.rowCount() == 1
    assert dialog.table.item(0, 0).text() == "Front Door"
    assert dialog.table.item(0, 1).text() == "Always"
    assert dialog.run_button.isEnabled() and not dialog.cancel_button.isEnabled()
    assert dialog.send_button.isEnabled()
    assert threading.get_ident() not in recorder.threads, "no call on the Qt main thread"


def test_a_check_with_problems_shows_each_camera(app, qtbot) -> None:
    recorder = _FakeRecorder(_problem_report())
    dialog = _dialog(qtbot, recorder)
    qtbot.waitUntil(lambda: dialog.report() is not None, timeout=3000)
    assert dialog.headline_label.property("tone") == "error"
    assert dialog.table.rowCount() == 4
    status = dialog.table.item(1, 2)
    assert status.text().startswith("4 gaps: 03:11–03:40")
    assert status.data(TONE_ROLE) == "warning"
    assert "16:00–16:07" in status.toolTip(), "every gap in the tooltip"
    assert dialog.table.item(2, 2).data(TONE_ROLE) == "error"
    assert dialog.table.item(1, 3).text() == "+3m 12s"
    assert dialog.table.item(1, 3).data(TONE_ROLE) == "warning"
    assert dialog.table.item(1, 4).text() == "Does not open"
    assert dialog.table.item(0, 4).text() == "Opens"
    assert dialog.drive_label.property("tone") == "warning"
    assert dialog.alerts_label.text().startswith("3 recent failures")


def test_preview_asks_for_that_camera_in_playback(app, qtbot) -> None:
    recorder = _FakeRecorder(_problem_report())
    dialog = _dialog(qtbot, recorder)
    qtbot.waitUntil(lambda: dialog.report() is not None, timeout=3000)
    buttons = [dialog.table.cellWidget(row, 5) for row in range(dialog.table.rowCount())]
    assert all(isinstance(b, QPushButton) for b in buttons)
    assert [b.isEnabled() for b in buttons] == [True, True, False, False]
    with qtbot.waitSignal(dialog.preview_requested, timeout=500) as blocker:
        buttons[0].click()
    assert blocker.args == ["cam-1", 1_798_160_000_000]
    with qtbot.waitSignal(dialog.preview_requested, timeout=500) as blocker:
        buttons[1].click()
    assert blocker.args == ["cam-2", 1_798_092_660_000 - 30_000]


def test_a_running_check_shows_progress_and_can_be_cancelled(app, qtbot) -> None:
    recorder = _FakeRecorder(steps=10_000)
    dialog = _dialog(qtbot, recorder)
    qtbot.waitUntil(lambda: dialog.progress.value() > 0, timeout=3000)
    assert dialog.stage_label.text() == "Checking camera clocks"
    assert not dialog.window_box.isEnabled()
    dialog.cancel_button.click()
    qtbot.waitUntil(lambda: dialog.run_button.isEnabled(), timeout=3000)
    assert "recording.proof.cancel" in recorder.methods()
    assert ("recording.proof.cancel", {"job_id": 1}) in recorder.calls
    assert dialog.stage_label.text() == "The check was cancelled."
    assert dialog.report() is None


def test_run_again_checks_the_period_chosen(app, qtbot) -> None:
    recorder = _FakeRecorder()
    dialog = _dialog(qtbot, recorder)
    qtbot.waitUntil(lambda: dialog.run_button.isEnabled(), timeout=3000)
    dialog.window_box.setCurrentIndex(dialog.window_box.findData("yesterday"))
    dialog.run_button.click()
    qtbot.waitUntil(
        lambda: (
            recorder.methods().count("recording.proof.start") == 2 and dialog.run_button.isEnabled()
        ),
        timeout=3000,
    )
    starts = [params for method, params in recorder.calls if method == "recording.proof.start"]
    assert starts[-1]["window"] == "yesterday"


def test_send_test_digest_shows_each_delivery(app, qtbot) -> None:
    recorder = _FakeRecorder()
    dialog = _dialog(qtbot, recorder)
    qtbot.waitUntil(lambda: dialog.send_button.isEnabled(), timeout=3000)
    dialog.send_button.click()
    qtbot.waitUntil(lambda: dialog.digest_label.text().startswith("Not delivered"), timeout=3000)
    assert dialog.digest_label.text() == "Not delivered to Family: Telegram said 401."
    assert dialog.digest_label.property("tone") == "warning"
    assert recorder.methods()[-1] == "recording.proof.send_digest"


def test_a_failed_start_is_reported_not_raised(app, qtbot) -> None:
    recorder = _FakeRecorder()
    recorder.fail.add("recording.proof.start")
    dialog = _dialog(qtbot, recorder)
    qtbot.waitUntil(lambda: dialog.run_button.isEnabled(), timeout=3000)
    assert dialog.headline_label.text() == "Could not ask the recorder"
    assert "refused" in dialog.summary_label.text()
    assert not dialog.send_button.isEnabled()


def test_without_starting_the_last_report_is_shown(app, qtbot) -> None:
    recorder = _FakeRecorder()
    recorder.last_report = _report()
    dialog = _dialog(qtbot, recorder, start=False)
    qtbot.waitUntil(lambda: dialog.report() is not None, timeout=3000)
    assert recorder.methods() == ["recording.proof.last_report"]


def test_closing_a_running_check_cancels_it(app, qtbot) -> None:
    recorder = _FakeRecorder(steps=10_000)
    dialog = _dialog(qtbot, recorder)
    qtbot.waitUntil(lambda: dialog.progress.value() > 0, timeout=3000)
    dialog.close()
    qtbot.waitUntil(lambda: "recording.proof.cancel" in recorder.methods(), timeout=3000)
    reads = recorder.methods().count("recording.proof.status")
    qtbot.wait(100)
    assert recorder.methods().count("recording.proof.status") <= reads + 1, "polling stopped"


# -- where it is reached -------------------------------------------------------------


def test_settings_has_a_recording_proof_page(qtbot, monkeypatch) -> None:
    from neurowatch.dialogs.settings_dialog import TABS, SettingsDialog
    from neurowatch.widgets import daily_proof_panel

    monkeypatch.setattr(SettingsDialog, "_scan_drives", lambda self: None)
    monkeypatch.setattr(SettingsDialog, "_read_archive_status", lambda self: None)
    monkeypatch.setattr(SettingsDialog, "_read_failover_status", lambda self: None)
    recorder = _FakeRecorder()
    monkeypatch.setattr(daily_proof_panel, "client_rpc", lambda endpoint: recorder)
    dlg = SettingsDialog({}, ipc_endpoint="tcp://127.0.0.1:1")
    qtbot.addWidget(dlg)
    assert dlg._proof_panel is None, "made when first shown"
    dlg._nav.setCurrentRow(list(TABS).index("proof"))
    panel = dlg._proof_panel
    assert isinstance(panel, DailyProofPanel)
    qtbot.waitUntil(lambda: panel.save_button.isEnabled())
    with qtbot.waitSignal(dlg.test_system_requested, timeout=500):
        panel.test_button.click()


def test_menu_and_diagnostics_open_the_test(qtbot) -> None:
    from neurowatch.widgets.performance_page import PerformancePage
    from neurowatch.widgets.title_bar import TitleBar

    bar = TitleBar()
    qtbot.addWidget(bar)
    menu = bar._build_file_menu()
    [entry] = [a for a in menu.actions() if a.text() == "Test My System…"]
    with qtbot.waitSignal(bar.test_system_requested, timeout=500):
        entry.trigger()

    class _Client:
        def call(self, method: str, params: dict | None = None, **_kw: Any) -> dict:
            return {}

    page = PerformancePage(ipc_client=_Client(), refresh_interval_ms=0)
    qtbot.addWidget(page)
    with qtbot.waitSignal(page.test_system_requested, timeout=500):
        page.test_system_button.click()


def test_preview_opens_playback_and_closes_settings_first(app, qtbot, monkeypatch) -> None:
    from PySide6.QtWidgets import QDialog, QWidget

    import neurowatch.main as main_mod

    class _Window(QWidget):
        def __init__(self) -> None:
            super().__init__()
            self.played: list[tuple[str, int]] = []

        def _play_event(self, camera_id: str, ts_ms: int) -> None:
            self.played.append((camera_id, ts_ms))

    window = _Window()
    qtbot.addWidget(window)
    preview = main_mod.MainWindow._preview_from_test
    # Beside the main window: straight to Playback.
    # Owned by their parents (not by qtbot), as the window makes them.
    beside = SystemCheckDialog(None, window, rpc=_FakeRecorder(), start=False)
    preview(window, beside, "cam-1", 1_798_160_000_000)  # type: ignore[arg-type]
    assert window.played == [("cam-1", 1_798_160_000_000)]

    # Over Settings (modal): asked first; "Stay Here" changes nothing.
    settings = QDialog(window)
    settings.setModal(True)
    over = SystemCheckDialog(None, settings, rpc=_FakeRecorder(), start=False)
    answers = [False, True]
    monkeypatch.setattr(main_mod, "ask", lambda *a, **k: answers.pop(0))
    preview(window, over, "cam-2", 5)  # type: ignore[arg-type]
    assert window.played == [("cam-1", 1_798_160_000_000)]
    # "Open Playback": Settings closes, the report stays, beside the window.
    settings.show()
    preview(window, over, "cam-2", 5)  # type: ignore[arg-type]
    assert window.played[-1] == ("cam-2", 5)
    assert over.parentWidget() is window
    assert not settings.isVisible()
    qtbot.wait(20)  # the dialog's chrome settles its focus
    over.close()
    qtbot.wait(20)
