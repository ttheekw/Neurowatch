"""Windows that list every camera stay usable with 256 of them."""

from __future__ import annotations

import pytest

CAMERAS = [(f"cam-{n}", f"Camera {n}") for n in range(256)]


def _shown(qtbot, dialog):
    qtbot.addWidget(dialog)
    dialog.show()
    qtbot.waitExposed(dialog)
    qtbot.wait(50)
    return dialog


def _user(cameras, chosen):
    from neurowatch.dialogs.users_dialog import UserDialog

    return UserDialog(None, cameras, {"username": "ana", "role": "viewer", "cameras": chosen})


def _rule(cameras, chosen):
    from neurowatch.dialogs.alert_editors import RuleDialog
    from neurowatch.models.alerts import Rule

    return RuleDialog(Rule("r", "Night", ["motion"], [], cameras=chosen), cameras, [])


def test_the_user_window_fits_a_small_screen_with_256_cameras(qtbot):
    """It grew by a row for every three cameras: Save was off the screen from about 64."""
    dialog = _shown(qtbot, _user(CAMERAS, ["cam-200"]))
    assert dialog.height() <= 720
    assert dialog._save.isVisible()


def test_the_alert_rule_keeps_its_times_and_channels_near_with_256_cameras(qtbot):
    from PySide6.QtWidgets import QScrollArea

    few = _shown(qtbot, _rule(CAMERAS[:6], ["cam-2"]))
    many = _shown(qtbot, _rule(CAMERAS, ["cam-200"]))

    def content(dialog):
        return dialog.findChild(QScrollArea).widget().height()

    assert content(many) - content(few) <= 400


@pytest.mark.parametrize("cameras", [CAMERAS[:6], CAMERAS])
def test_cameras_are_ticked_and_read_back_by_id(qtbot, cameras):
    user = _shown(qtbot, _user(cameras, ["cam-3"]))
    user.camera_list.boxes["cam-5"].setChecked(True)
    assert user.request()["cameras"] == ["cam-3", "cam-5"]
    user.all_cameras.setChecked(True)
    assert user.request()["cameras"] == [] and not user.camera_list.isEnabled()
    rule = _shown(qtbot, _rule(cameras, ["cam-3"]))
    rule._cameras.boxes["cam-3"].setChecked(False)
    rule._cameras.boxes["cam-5"].setChecked(True)
    assert rule.read().cameras == ["cam-5"]


def test_ticking_a_camera_updates_the_events_the_rule_offers(qtbot, monkeypatch):
    from neurowatch.dialogs.alert_editors import RuleDialog

    seen = []
    monkeypatch.setattr(
        RuleDialog, "_refresh_choices", lambda self: seen.append(self._chosen_cameras())
    )
    dialog = _shown(qtbot, _rule(CAMERAS, ["cam-3"]))
    seen.clear()
    dialog._cameras.boxes["cam-9"].setChecked(True)
    assert seen == [["cam-3", "cam-9"]]


def test_a_long_camera_list_shows_all_with_the_chosen_first_and_searches_whole_names(qtbot):
    from neurowatch.widgets.choice_list import CameraChoiceList

    long_name = "Warehouse north entrance beside the loading dock"
    cameras = [*CAMERAS[:40], ("dock-id", long_name)]
    chooser = CameraChoiceList(cameras, ["dock-id"])
    _shown(qtbot, chooser)
    boxes = chooser.boxes
    assert not any(box.isHidden() for box in boxes.values())
    assert chooser._body._boxes[0] is boxes["dock-id"]
    # Found by the part of its name that is cut off, and never by an id nobody sees.
    chooser.search.setText("loading dock")
    assert [cid for cid, box in boxes.items() if not box.isHidden()] == ["dock-id"]
    chooser.search.setText("cam-1")
    assert all(box.isHidden() for box in boxes.values())
