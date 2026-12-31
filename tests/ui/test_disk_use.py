"""Settings → Disk Space: what it shows, what it deletes and what it asks
first, and that the recorder is only called off the UI thread."""

from __future__ import annotations

import threading
from typing import Any

import pytest
from PySide6.QtWidgets import QApplication

from neurowatch.dialogs.settings_dialog import TABS, SettingsDialog
from neurowatch.models.disk_use import (
    ClearJob,
    DiskItem,
    DiskUse,
    age_text,
    measured_text,
)
from neurowatch.widgets import disk_use_panel
from neurowatch.widgets.disk_use_panel import DiskUsePanel

MB = 1024**2
GB = 1024**3


def _older(everything: int, by_months: dict[int, int]) -> list[list[int]]:
    """Bytes older than 0, 1, 2 … months; a thing is 1 MB."""
    last = max(by_months, default=0)
    sizes, size = [everything], everything
    for month in range(1, last + 1):
        size = by_months.get(month, size)
        sizes.append(size)
    return [[size, size // MB] for size in sizes]


def answer(**changes: Any) -> dict[str, Any]:
    data: dict[str, Any] = {
        "measured_at_ms": 1_000,
        "measuring": False,
        "max_months": 120,
        "job": None,
        "items": [
            {"key": "recordings", "bytes": 900 * GB, "clearable": False, "older": []},
            {
                "key": "pictures",
                "bytes": 6 * GB,
                "clearable": True,
                "older": _older(5 * GB, {1: 4 * GB, 3: 2 * GB}),
            },
            {
                "key": "exports",
                "bytes": 2 * GB,
                "clearable": True,
                "older": _older(2 * GB, {1: 1 * GB}),
            },
            {
                "key": "events",
                "bytes": 200 * MB,
                "clearable": True,
                "older": _older(180 * MB, {1: 100 * MB, 14: 10 * MB}),
            },
            {"key": "logs", "bytes": 40 * MB, "clearable": True, "older": []},
            {"key": "audit", "bytes": 2 * MB, "clearable": False, "older": []},
        ],
    }
    data.update(changes)
    return data


class _Recorder:
    def __init__(self) -> None:
        self.calls: list[tuple[str, dict[str, Any]]] = []
        self.answer: Any = answer()
        self.on_ui_thread = False

    def __call__(self, method: str, params: dict[str, Any]) -> Any:
        self.on_ui_thread |= threading.current_thread() is threading.main_thread()
        self.calls.append((method, params))
        if isinstance(self.answer, Exception):
            raise self.answer
        return self.answer

    def methods(self) -> list[str]:
        return [method for method, _ in self.calls]


@pytest.fixture
def recorder() -> _Recorder:
    return _Recorder()


@pytest.fixture
def panel(qtbot, recorder: _Recorder) -> DiskUsePanel:
    panel = DiskUsePanel(rpc=recorder)
    qtbot.addWidget(panel)
    panel.show()
    qtbot.waitUntil(lambda: bool(panel._rows) and panel._worker is None)
    return panel


def _confirm(monkeypatch, agree: bool) -> list[tuple[str, str]]:
    asked: list[tuple[str, str]] = []

    def confirm(_parent, _title, text, **kwargs) -> bool:
        assert kwargs["destructive"] is True
        asked.append((text, kwargs["informative_text"]))
        return agree

    monkeypatch.setattr(disk_use_panel, "confirm_action", confirm)
    return asked


def test_sizes_are_listed_as_the_recorder_orders_them(panel, recorder) -> None:
    assert list(panel._rows) == ["recordings", "pictures", "exports", "events", "logs", "audit"]
    assert panel._rows["pictures"].size.text() == "6.0 GB"
    # The bars compare what recordings would dwarf.
    assert panel._rows["recordings"].bar.isHidden()
    assert panel._rows["pictures"].bar.value() == 1000
    assert 0 < panel._rows["audit"].bar.value() < panel._rows["exports"].bar.value() < 1000
    assert not recorder.on_ui_thread


def test_recordings_and_the_activity_log_cannot_be_ticked(panel) -> None:
    assert [key for key, row in panel._rows.items() if row.box is None] == ["recordings", "audit"]
    # Clips were saved on purpose: not ticked until someone does.
    assert panel.chosen_items() == ["pictures", "events", "logs"]


def test_an_age_says_what_it_frees(panel) -> None:
    assert panel.chosen_months() == 1
    assert panel.summary_label.text() == "Frees about 4.1 GB."
    panel.age.set_value(3)
    assert panel.summary_label.text() == "Frees about 2.1 GB."
    panel.age.set_value(0)
    assert panel.summary_label.text() == "Frees about 5.2 GB."
    panel.age.set_value(-1)
    assert not panel._custom.isHidden() and panel.chosen_months() == 14
    assert panel.summary_label.text() == "Frees about 10.0 MB."
    panel.years.setValue(2)
    assert panel.summary_label.text() == "There is nothing that old."
    assert not panel.delete_button.isEnabled()
    panel.years.setValue(0)
    panel.months.setValue(0)
    assert "Choose an age" in panel.summary_label.text()
    assert not panel.delete_button.isEnabled()


def test_events_take_their_pictures_with_them(panel) -> None:
    pictures, events = panel._rows["pictures"].box, panel._rows["events"].box
    pictures.setChecked(False)
    assert not events.isChecked(), "an event is not deleted without its picture"
    events.setChecked(True)
    assert pictures.isChecked()
    events.setChecked(False)
    assert pictures.isChecked(), "pictures alone can go"


def test_nothing_is_deleted_without_a_yes(panel, recorder, monkeypatch) -> None:
    asked = _confirm(monkeypatch, agree=False)
    panel._rows["exports"].box.setChecked(True)
    panel.delete_button.click()
    text, note = asked[0]
    assert "older than 1 month" in text
    assert "Exported clips: about 1.0 GB" in text and "Event pictures: about 4.0 GB" in text
    assert "Logs" not in text, "there are none that old"
    assert "Recordings" in note and "24 hours" in note
    assert "disk_use.clear" not in recorder.methods()


def test_a_removal_shows_how_far_it_is_and_how_it_went(qtbot, panel, recorder, monkeypatch) -> None:
    _confirm(monkeypatch, agree=True)
    monkeypatch.setattr(disk_use_panel, "BUSY_MS", 10)
    running = {"running": True, "done": 25, "expected": 100}
    recorder.answer = answer(job=running)
    panel.delete_button.click()
    qtbot.waitUntil(lambda: not panel.progress.isHidden())
    assert (
        "disk_use.clear",
        {"items": ["pictures", "events", "logs"], "older_than_months": 1},
    ) in (recorder.calls)
    assert panel.progress.value() == 25
    assert panel.delete_button.isHidden() and not panel.stop_button.isHidden()
    panel.stop_button.click()
    qtbot.waitUntil(lambda: "disk_use.cancel" in recorder.methods())
    recorder.answer = answer(
        job={"running": False, "cancelled": True, "done": 1200, "freed_bytes": 3 * GB}
    )
    qtbot.waitUntil(lambda: not panel.result_label.isHidden())
    assert panel.result_label.text() == "Stopped. 1,200 items deleted, 3.0 GB freed."
    assert panel.progress.isHidden() and not panel.delete_button.isHidden()


def test_an_old_removal_is_not_announced_again(qtbot, recorder) -> None:
    recorder.answer = answer(job={"running": False, "done": 5, "finished_at_ms": 1})
    panel = DiskUsePanel(rpc=recorder)
    qtbot.addWidget(panel)
    panel.show()
    qtbot.waitUntil(lambda: bool(panel._rows))
    assert panel.result_label.isHidden()


def test_ticks_stay_when_the_order_changes(panel) -> None:
    panel._rows["logs"].box.setChecked(False)
    panel._rows["exports"].box.setChecked(True)
    turned = answer()
    turned["items"].reverse()
    panel._show_use(DiskUse.from_json(turned))
    assert next(iter(panel._rows)) == "audit"
    assert set(panel.chosen_items()) == {"pictures", "events", "exports"}


def test_a_hidden_page_asks_nothing(qtbot, panel, recorder, monkeypatch) -> None:
    monkeypatch.setattr(disk_use_panel, "BUSY_MS", 10)
    recorder.answer = answer(measuring=True)
    panel.refresh_button.click()
    assert ("disk_use.get", {"refresh": True}) in recorder.calls or panel._worker is not None
    qtbot.waitUntil(lambda: len(recorder.calls) > 3)
    panel.hide()
    qtbot.waitUntil(lambda: panel._worker is None)
    QApplication.processEvents()
    calls = len(recorder.calls)
    qtbot.wait(80)
    assert len(recorder.calls) == calls


def test_a_recorder_that_does_not_answer_is_said(qtbot, recorder) -> None:
    recorder.answer = RuntimeError("away")
    panel = DiskUsePanel(rpc=recorder)
    qtbot.addWidget(panel)
    panel.show()
    qtbot.waitUntil(lambda: not panel.result_label.isHidden())
    assert "could not be read" in panel.result_label.text()
    assert not panel.delete_button.isEnabled()


def test_settings_has_a_disk_space_page(qtbot, monkeypatch, recorder) -> None:
    monkeypatch.setattr(SettingsDialog, "_scan_drives", lambda self: None)
    monkeypatch.setattr(SettingsDialog, "_read_archive_status", lambda self: None)
    monkeypatch.setattr(SettingsDialog, "_read_failover_status", lambda self: None)
    monkeypatch.setattr(disk_use_panel, "client_rpc", lambda endpoint: recorder)
    dlg = SettingsDialog({}, ipc_endpoint="tcp://127.0.0.1:1")
    qtbot.addWidget(dlg)
    dlg.show()
    assert dlg._disk_panel is None and not recorder.calls, "asked only when shown"
    dlg._nav.setCurrentRow(list(TABS).index("disk"))
    panel = dlg._disk_panel
    assert isinstance(panel, DiskUsePanel)
    qtbot.waitUntil(lambda: bool(panel._rows))
    dlg.reject()


def test_answers_are_read_defensively() -> None:
    assert DiskUse.from_json(None) == DiskUse()
    odd = DiskUse.from_json(
        {"items": [None, {"key": 1}, {"key": "new_kind", "bytes": -4, "older": [1, [2]]}]}
    )
    assert odd.items == (DiskItem("new_kind", size=0),)
    assert odd.items[0].name == "New kind"
    assert odd.chosen(["new_kind"], 0) == [], "only what the recorder says can go"


@pytest.mark.parametrize(
    ("months", "text"),
    [(1, "1 month"), (12, "1 year"), (14, "1 year and 2 months"), (30, "2 years and 6 months")],
)
def test_ages_in_words(months: int, text: str) -> None:
    assert age_text(months) == text


def test_other_words() -> None:
    assert measured_text(None, 0) == "Not measured yet"
    assert measured_text(0, 59_000) == "Measured just now"
    assert measured_text(0, 3 * 60_000) == "Measured 3 minutes ago"
    assert measured_text(0, 3_600_000) == "Measured 1 hour ago"
    assert ClearJob(done=0).summary == "Done. There was nothing to delete."
    assert ClearJob(done=1, failed=1).summary == "Done. 1 item deleted. 1 could not be deleted."
    room = DiskItem("drawings", size=5 * MB, reusable=3 * MB)
    assert room.hint.endswith("3.0 MB of it is empty space")


def test_a_delete_during_another_request_counts_and_tells_of_itself_only(
    qtbot, panel, recorder, monkeypatch
) -> None:
    _confirm(monkeypatch, agree=True)
    held = threading.Event()
    earlier = answer(job={"running": False, "done": 5, "finished_at_ms": 1})
    this = answer(job={"running": False, "done": 7, "finished_at_ms": 2})

    def reply(method: str, _params: dict[str, Any]) -> Any:
        recorder.calls.append((method, _params))
        if method == "disk_use.clear":
            return this
        held.wait(5)
        return earlier

    monkeypatch.setattr(panel, "_rpc", reply)
    told: list[str] = []
    monkeypatch.setattr(panel, "_say", lambda text, _tone: told.append(text))
    panel.refresh_button.click()
    panel.delete_button.click()
    held.set()
    qtbot.waitUntil(lambda: bool(told))
    assert told == ["Done. 7 items deleted."]


def test_empty_space_in_a_file_is_called_that(qtbot, recorder, monkeypatch) -> None:
    asked = _confirm(monkeypatch, agree=True)
    size = 441 * MB
    drawings = {
        "key": "drawings",
        "bytes": size,
        "reusable_bytes": size,
        "clearable": True,
        "older": [[size, 0], [size, 0]],
    }
    recorder.answer = answer(items=[drawings])
    panel = DiskUsePanel(rpc=recorder)
    qtbot.addWidget(panel)
    panel.show()
    qtbot.waitUntil(lambda: bool(panel._rows) and panel._worker is None)
    assert panel.summary_label.text() == (
        "Frees about 441.0 MB of empty space. Nothing is that old, so nothing is deleted."
    )
    recorder.answer = answer(items=[], job={"running": False, "done": 0, "freed_bytes": size})
    panel.delete_button.click()
    assert "Plugin drawings: about 441.0 MB of empty space" in asked[0][0]
    qtbot.waitUntil(lambda: not panel.result_label.isHidden())
    assert panel.result_label.text() == (
        "Done. 441.0 MB of empty space freed; nothing was deleted."
    )
