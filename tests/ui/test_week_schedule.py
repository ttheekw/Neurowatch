"""When a plugin runs for a camera (``nw:week``): painted on a week, saved as
windows, nothing at all meaning always."""

from __future__ import annotations

from typing import Any

import pytest

from neurowatch.dialogs.plugin_dialogs import BindingDialog
from neurowatch.models.plugins import Manifest, PluginBinding, form_fields
from neurowatch.models.week_schedule import RUNS
from neurowatch.widgets.week_schedule import WeekSchedule

SCHEMA = {
    "type": "object",
    "properties": {
        "run_windows": {
            "type": "array",
            "x-nw-widget": "nw:week",
            "default": [],
            "title": "Weekly schedule",
            "x-nw-section": "When it runs",
            "description": "For this camera only.",
        }
    },
}
NIGHTS = [{"days": [0, 1, 2, 3, 4], "start": "22:00", "end": "06:00"}]


def _form(qtbot: Any, config: dict[str, Any]) -> BindingDialog:
    manifest = Manifest.from_dict({"id": "nw.motion", "name": "Motion", "config_schema": SCHEMA})
    dialog = BindingDialog("Motion", manifest, [], PluginBinding("motion", "c1", True, config))
    qtbot.addWidget(dialog)
    return dialog


def _week(dialog: BindingDialog) -> WeekSchedule:
    widget = dialog.editor._inputs["run_windows"]
    assert isinstance(widget, WeekSchedule)
    return widget


def test_a_camera_always_runs_until_times_are_painted(qtbot: Any) -> None:
    dialog = _form(qtbot, {"sensitivity": 5})
    week = _week(dialog)
    assert week.mode.value() == "always" and week._body.isHidden()
    week.mode.set_value("times")
    assert not week._body.isHidden()
    assert "always runs" in week.note.text(), "nothing painted: said, not saved as paused"
    assert dialog.editor.config() == {"sensitivity": 5, "run_windows": []}

    week.paint(0, 4, 18 * 60, 24 * 60, RUNS)
    week.paint(5, 6, 0, 24 * 60, RUNS)
    assert dialog.editor.config()["run_windows"] == [
        {"days": [0, 1, 2, 3, 4], "start": "18:00", "end": "00:00"},
        {"days": [5, 6], "start": "00:00", "end": "00:00"},
    ]
    week.paint(6, 6, 0, 24 * 60, None)  # Sunday paused again
    assert week.values()[1]["days"] == [5]
    week.undo()
    assert week.values()[1]["days"] == [5, 6]
    fold, _items = dialog.editor._folds[0]
    assert fold.header.isChecked() is False

    # Always, and back: what was painted is still there.
    painted = week.values()
    week.mode.set_value("always")
    assert dialog.editor.config()["run_windows"] == []
    week.mode.set_value("times")
    assert week.values() == painted


def test_saved_times_open_as_they_were_and_change_to_the_minute(qtbot: Any) -> None:
    dialog = _form(qtbot, {"run_windows": NIGHTS})
    week = _week(dialog)
    assert week.mode.value() == "times"
    assert dialog.editor.config()["run_windows"] == NIGHTS, "opening it changes nothing"
    slots = week.grid.slots()
    assert slots[5 * 1440 + 60] == RUNS, "Friday's night goes on into Saturday"
    assert slots[5 * 1440 + 23 * 60] is None
    row = week._rows[0]
    row._end.setTime(row._end.time().addSecs(5 * 60))
    assert week.values()[0]["end"] == "06:05"
    week._add()
    assert len(week.values()) == 2 and week.problem() is not None, "18:00–08:00 overlaps"
    assert not week.grid.isEnabled()
    week._remove(week._rows[1])
    assert week.problem() is None and week.grid.isEnabled()


def test_times_that_cannot_be_saved_open_their_section(qtbot: Any) -> None:
    dialog = _form(qtbot, {"run_windows": NIGHTS})
    week = _week(dialog)
    for action in week._rows[0]._actions:
        action.setChecked(False)
    problem = dialog.editor.problem()
    assert problem is not None and problem.startswith("When it runs: ")
    assert dialog.editor._folds[0][0].is_open
    dialog.accept()
    assert dialog.result() == 0, "not saved"
    week.mode.set_value("always")
    assert dialog.editor.problem() is None


@pytest.mark.parametrize("saved", [None, "times", [1, "x"], {}])
def test_a_value_that_is_not_windows_is_always(qtbot: Any, saved: object) -> None:
    week = WeekSchedule(saved)
    qtbot.addWidget(week)
    assert week.values() == [] and week.mode.value() == "always"


def test_only_a_week_setting_is_drawn_as_one() -> None:
    assert [f.kind for f in form_fields(SCHEMA)] == ["week"]
    other = {"properties": {"x": {"type": "array", "items": {"type": "object"}}}}
    assert form_fields(other) == [], "a list of objects no form knows is left as it is"


def test_the_section_grows_with_the_week(qtbot: Any) -> None:
    """The grid appears in a section that is already open (its rows were laid
    out more than once by then): it was squashed to 11 pixels."""
    dialog = _form(qtbot, {})
    dialog.resize(900, 800)
    dialog.show()
    qtbot.waitExposed(dialog)
    week = _week(dialog)
    dialog.editor._folds[0][0].set_open(True)
    qtbot.waitUntil(week.mode.isVisible)
    week.mode.set_value("times")
    qtbot.waitUntil(lambda: week._body.height() >= week.grid.height(), timeout=2000)
    week.exact.click()
    week.paint(0, 6, 0, 8 * 60, RUNS)
    qtbot.waitUntil(lambda: week.height() >= week.sizeHint().height(), timeout=2000)
    assert week.grid.visibleRegion().boundingRect().height() == week.grid.height()
