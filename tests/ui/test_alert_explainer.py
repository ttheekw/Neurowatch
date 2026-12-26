"""Why an event did or did not alert, one-tap snooze, and "This was nothing"
(ignore spots): the model, the off-thread calls, the toast, the event
preview, the Events tab and the Alert Notifications dialog."""

from __future__ import annotations

from typing import Any

import pytest

from neurowatch.models.camera import CameraConfig
from neurowatch.models.events import Event

SPOT = {
    "id": "spot-0a1b2c3d",
    "camera_id": "cam-1",
    "object_kind": "object",
    "label": "Person",
    "box": [0.12, 0.3, 0.4, 0.7],
    "created_at_ms": 1_798_300_000_000,
}
SETTINGS = {
    "channels": [
        {
            "id": "desk",
            "name": "This computer",
            "kind": "desktop",
            "enabled": True,
            "attach_picture": False,
        }
    ],
    "rules": [
        {
            "id": "r",
            "name": "Motion",
            "enabled": True,
            "kinds": ["motion"],
            "cameras": [],
            "schedule": [],
            "cooldown_sec": 60,
            "channels": ["desk"],
        }
    ],
    "snoozes": {"cam-1": {"until_ms": 4_102_444_800_000}},
    "ignore_spots": [SPOT],
    "explain_supported": True,
}


def _event(**fields: Any) -> Event:
    raw: dict[str, Any] = {
        "id": 5,
        "kind": "object",
        "camera_id": "cam-1",
        "start_ms": 1_000,
        "end_ms": 2_000,
        "detail": "Person",
        "bbox": [0.1, 0.2, 0.3, 0.4],
    }
    raw.update(fields)
    event = Event.from_dict(raw)
    assert event is not None
    return event


class _Recorder:
    """A fake recorder for ``SyncIpcClient``: answers by method, records calls."""

    def __init__(self, answers: dict[str, Any] | None = None) -> None:
        self.calls: list[tuple[str, dict[str, Any]]] = []
        self.answers = answers or {}

    def client(self):
        recorder = self

        class Client:
            def __init__(self, endpoint=None):
                self.endpoint = endpoint

            def call(self, method, params):
                recorder.calls.append((method, params))
                answer = recorder.answers.get(method, {})
                if isinstance(answer, Exception):
                    raise answer
                return answer(params) if callable(answer) else answer

        return Client

    def methods(self) -> list[str]:
        return [method for method, _ in self.calls]


# -- model ----------------------------------------------------------------


def test_settings_read_snoozes_spots_and_support_but_never_save_them():
    from neurowatch.models.alerts import AlertSettings, IgnoreSpot

    settings = AlertSettings.from_dict(SETTINGS)
    assert settings.explain_supported
    assert settings.snoozes == {"cam-1": 4_102_444_800_000}
    assert settings.ignore_spots == [
        IgnoreSpot(
            "spot-0a1b2c3d",
            "cam-1",
            "object",
            (0.12, 0.3, 0.4, 0.7),
            "Person",
            None,
            1_798_300_000_000,
        )
    ]
    assert set(settings.to_dict()) == {"channels", "rules"}, "Save sends channels and rules only"
    # An older recorder: none of them, and no support.
    old = AlertSettings.from_dict({"channels": [], "rules": []})
    assert (old.snoozes, old.ignore_spots, old.explain_supported) == ({}, [], False)
    # Malformed entries are skipped.
    odd = AlertSettings.from_dict(
        {
            "snoozes": {"cam-1": "soon", "cam-2": {"until_ms": 5}},
            "ignore_spots": [{"id": "x"}, "nope", SPOT],
        }
    )
    assert odd.snoozes == {"cam-2": 5} and len(odd.ignore_spots) == 1


def test_a_suggested_spot_is_the_events_box_with_room_around_it():
    from neurowatch.models.alerts import spot_area_text, suggest_ignore_spot

    spot = suggest_ignore_spot(_event())
    assert spot is not None
    assert spot.camera_id == "cam-1" and spot.object_kind == "object" and spot.label == "Person"
    assert spot.box == pytest.approx((0.05, 0.15, 0.45, 0.65))
    assert spot.to_params() == {
        "camera_id": "cam-1",
        "object_kind": "object",
        "box": [0.05, 0.15, 0.45, 0.65],
        "label": "Person",
    }
    # Kept inside the picture.
    edge = suggest_ignore_spot(_event(bbox=[0.0, 0.9, 0.1, 0.1]))
    assert edge is not None and edge.box == pytest.approx((0.0, 0.85, 0.15, 1.0))
    # Motion has no class.
    motion = suggest_ignore_spot(_event(kind="motion", detail=None))
    assert motion is not None and motion.label is None
    # No box, no camera, or not an activity: nothing to suggest.
    assert suggest_ignore_spot(_event(bbox=None)) is None
    assert suggest_ignore_spot(_event(camera_id=None)) is None
    assert suggest_ignore_spot(_event(kind="camera_offline")) is None
    assert spot_area_text((0.12, 0.3, 0.4, 0.7)) == "left 12–40%, top 30–70% of the picture"


def test_explanations_and_snooze_times_read_as_text():
    from neurowatch.models.alerts import explanation_text, snooze_text
    from neurowatch.utils import recorder_time

    reply = {
        "summary": "No alert was sent for Motion on Gate.",
        "lines": ["“Night”: outside its hours.", "", 5],
    }
    assert explanation_text(reply) == (
        "No alert was sent for Motion on Gate.\n• “Night”: outside its hours."
    )
    assert explanation_text({}) == "No explanation available."
    assert explanation_text(RuntimeError("x")) == "No explanation available."
    recorder_time.set_effective(recorder_time.EffectiveZone(name="UTC", source="setting"))
    import time

    soon = int(time.time() * 1000) + 60_000
    assert snooze_text(soon).startswith("Snoozed until ")
    assert snooze_text(None) == ""
    assert snooze_text(4_102_444_800_000) == "Snoozed until 01 Jan 00:00"


# -- off-thread calls --------------------------------------------------------


def test_alert_actions_call_off_the_ui_thread_and_report_results(qtbot, monkeypatch):
    from neurowatch.ipc import alert_actions
    from neurowatch.utils.threads import alive_count

    base = alive_count()
    recorder = _Recorder(
        {
            "alerts.get": SETTINGS,
            "alerts.snooze": lambda p: {
                "camera_id": p["camera_id"],
                "until_ms": 9,
                "snoozes": {p["camera_id"]: {"until_ms": 4_102_444_800_000}},
                "ignore_spots": [],
            },
            "alerts.explain": {
                "summary": "An alert was sent by “Motion” to This computer.",
                "lines": [],
            },
            "alerts.add_ignore_spot": {"spot": SPOT, "snoozes": {}, "ignore_spots": [SPOT]},
        }
    )
    monkeypatch.setattr(alert_actions, "SyncIpcClient", recorder.client())
    actions = alert_actions.AlertActions(None)
    with qtbot.waitSignal(actions.support_changed) as support:
        actions.refresh()
    assert support.args == [True] and actions.supported
    qtbot.waitUntil(lambda: actions.snoozes == {"cam-1": 4_102_444_800_000})
    assert [spot.id for spot in actions.ignore_spots] == ["spot-0a1b2c3d"]
    with qtbot.waitSignal(actions.snoozes_changed) as changed:
        actions.snooze("cam-2")
    assert changed.args == [{"cam-2": 4_102_444_800_000}]
    assert recorder.calls[-1] == ("alerts.snooze", {"camera_id": "cam-2", "duration_sec": 3600})
    with qtbot.waitSignal(actions.explained) as explained:
        actions.explain(42)
    assert explained.args == [42, "An alert was sent by “Motion” to This computer."]
    assert recorder.calls[-1] == ("alerts.explain", {"event_id": 42})
    from neurowatch.models.alerts import IgnoreSpot

    with qtbot.waitSignal(actions.spot_added) as added:
        actions.add_ignore_spot(IgnoreSpot("", "cam-1", "object", (0.1, 0.2, 0.3, 0.4)), 5)
    assert added.args[0] == 5 and added.args[1].id == "spot-0a1b2c3d"
    qtbot.waitUntil(lambda: alive_count() == base)
    assert not actions._workers


def test_a_snooze_that_ends_is_forgotten_by_itself(qtbot, monkeypatch):
    import time

    from neurowatch.ipc import alert_actions

    until = int(time.time() * 1000) + 150
    settings = {**SETTINGS, "snoozes": {"cam-1": {"until_ms": until}, "cam-9": {"until_ms": 9}}}
    monkeypatch.setattr(
        alert_actions, "SyncIpcClient", _Recorder({"alerts.get": settings}).client()
    )
    actions = alert_actions.AlertActions(None)
    actions.refresh()
    qtbot.waitUntil(lambda: actions.snoozes == {"cam-1": until})
    with qtbot.waitSignal(actions.snoozes_changed, timeout=2000) as changed:
        pass
    assert changed.args == [{}]
    actions.shutdown()


def test_alert_actions_fail_quietly(qtbot, monkeypatch):
    from neurowatch.ipc import alert_actions
    from neurowatch.ipc.sync_client import BackendOfflineError
    from neurowatch.utils.threads import alive_count

    base = alive_count()
    offline = BackendOfflineError("recorder not running")
    recorder = _Recorder(
        {"alerts.get": offline, "alerts.snooze": offline, "alerts.explain": offline}
    )
    monkeypatch.setattr(alert_actions, "SyncIpcClient", recorder.client())
    actions = alert_actions.AlertActions(None)
    seen: list[Any] = []
    actions.support_changed.connect(lambda supported: seen.append(("support", supported)))
    actions.refresh()
    with qtbot.waitSignal(actions.failed) as failed:
        actions.snooze("cam-1")
    assert "not running" in failed.args[0]
    with qtbot.waitSignal(actions.explained) as explained:
        actions.explain(3)
    assert explained.args[0] == 3 and isinstance(explained.args[1], BackendOfflineError)
    qtbot.waitUntil(lambda: alive_count() == base)
    assert not actions.supported and seen == [], "an older recorder: nothing shows"
    actions.shutdown()


# -- toast ---------------------------------------------------------------------


def test_a_toast_snoozes_its_camera_without_opening_anything(qtbot):
    from PySide6.QtCore import Qt
    from PySide6.QtWidgets import QWidget

    from neurowatch.widgets.alert_toasts import AlertToasts

    host = QWidget()
    qtbot.addWidget(host)
    host.resize(900, 600)
    host.show()
    toasts = AlertToasts(host)
    toasts.show_alert({"title": "Motion · Gate", "message": "m", "camera_id": "cam-1"})
    assert toasts.shown[0].snooze_button is None, "off until the user may change alerts"
    toasts.snooze_enabled = True
    toasts.show_alert({"title": "Disk", "message": "m", "camera_id": None})
    assert toasts.shown[0].snooze_button is None, "a recorder-wide alert has no camera"
    toasts.show_alert({"title": "Motion · Gate", "message": "m", "camera_id": "cam-1"})
    toast = toasts.shown[0]
    button = toast.snooze_button
    assert button is not None and button.text() == "Snooze 1h"
    assert button.accessibleName() == "Snooze alerts for this camera for 1 hour"
    opened: list[Any] = []
    toasts.opened.connect(opened.append)
    with qtbot.waitSignal(toasts.snooze_requested) as snoozed:
        qtbot.mouseClick(button, Qt.MouseButton.LeftButton)
    assert snoozed.args == ["cam-1"]
    assert opened == [], "the click does not open the Events tab"
    assert toast not in toasts.shown


# -- event preview -----------------------------------------------------------------


def _preview(qtbot, *, compact: bool = False):
    from neurowatch.widgets.event_list import EventImageLoader
    from neurowatch.widgets.event_preview import EventPreview

    preview = EventPreview(EventImageLoader(None), compact=compact)
    qtbot.addWidget(preview)
    preview.resize(420, 640)
    preview.show()
    return preview


def test_the_preview_offers_why_snooze_and_this_was_nothing_when_enabled(qtbot):
    preview = _preview(qtbot)
    event = _event()
    preview.set_event(event, "Gate")
    assert not preview._alert_actions.isVisibleTo(preview), "hidden until enabled"
    preview.set_alert_actions_enabled(True)
    assert preview._alert_actions.isVisibleTo(preview)
    assert preview._why.isVisibleTo(preview) and preview._ignore.isVisibleTo(preview)
    assert preview._snooze.text() == "Snooze 1h"
    preview.set_snooze_until(4_102_444_800_000)
    assert preview._snooze.text() == "Unsnooze" and preview.snoozed
    assert "Snoozed until" in preview._snooze.toolTip()
    preview.set_snooze_until(None)
    assert preview._snooze.text() == "Snooze 1h"
    # Why? says it is checking and asks.
    with qtbot.waitSignal(preview.why_requested) as asked:
        preview._why.click()
    assert asked.args[0] is event and preview.explanation == "Checking…"
    preview.show_explanation(99, "about another event")
    assert preview.explanation == "Checking…", "a late answer about another is dropped"
    preview.show_explanation(5, "An alert was sent.")
    assert preview.explanation == "An alert was sent."
    with qtbot.waitSignal(preview.snooze_requested):
        preview._snooze.click()
    with qtbot.waitSignal(preview.ignore_requested):
        preview._ignore.click()
    # Another event clears the explanation.
    preview.set_event(_event(id=6), "Gate")
    assert preview.explanation == ""
    # Not an activity: no spot to ignore; no camera: no snooze either.
    preview.set_event(_event(kind="camera_offline", bbox=None), "Gate")
    assert preview._snooze.isVisibleTo(preview) and not preview._ignore.isVisibleTo(preview)
    preview.set_event(_event(kind="disk_low", camera_id=None, bbox=None), "Recorder")
    assert preview._why.isVisibleTo(preview)
    assert not preview._snooze.isVisibleTo(preview) and not preview._ignore.isVisibleTo(preview)


def test_the_compact_preview_never_shows_alert_actions(qtbot):
    preview = _preview(qtbot, compact=True)
    preview.set_alert_actions_enabled(True)
    preview.set_event(_event(), "Gate")
    assert not preview._alert_actions.isVisibleTo(preview)


# -- events tab ---------------------------------------------------------------------


def _events_view(qtbot, monkeypatch, recorder: _Recorder):
    from neurowatch.ipc import alert_actions
    from neurowatch.widgets.events_view import EventsView

    monkeypatch.setattr(alert_actions, "SyncIpcClient", recorder.client())
    actions = alert_actions.AlertActions(None)
    view = EventsView(None, [CameraConfig(id="cam-1", name="Gate")], alert_actions=actions)
    qtbot.addWidget(view)
    with qtbot.waitSignal(actions.support_changed):
        view.refresh_alert_actions()
    return view, actions


def test_this_was_nothing_saves_a_spot_only_after_confirming(qtbot, monkeypatch):
    from neurowatch.dialogs import confirm

    recorder = _Recorder(
        {
            "alerts.get": SETTINGS,
            "alerts.add_ignore_spot": lambda p: {
                "spot": {**p, "id": "spot-12345678"},
                "snoozes": {},
                "ignore_spots": [],
            },
        }
    )
    view, _actions = _events_view(qtbot, monkeypatch, recorder)
    event = _event()
    view._show_details(event)
    assert view._preview._alert_actions.isVisibleTo(view._preview)
    assert view._preview._snooze.text() == "Unsnooze", "cam-1 is snoozed"
    asked: list[tuple[str, str, str]] = []

    def answer(confirmed: bool):
        def confirm_action(parent, title, text, *, confirm_text, informative_text="", **_):
            asked.append((title, text, informative_text))
            return confirmed

        return confirm_action

    monkeypatch.setattr(confirm, "confirm_action", answer(False))
    view._ignore(event)
    qtbot.wait(50)
    assert "alerts.add_ignore_spot" not in recorder.methods(), "cancelled: nothing saved"
    title, text, info = asked[-1]
    assert title == "Ignore this spot for alerts?"
    assert text == "Stop alerts for Person in this spot on Gate?"
    assert "left 5–45%, top 15–65% of the picture" in info
    assert "recording, events and live view are not affected" in info
    monkeypatch.setattr(confirm, "confirm_action", answer(True))
    view._ignore(event)
    qtbot.waitUntil(lambda: view._preview.explanation.startswith("Saved:"))
    method, params = recorder.calls[-1]
    assert method == "alerts.add_ignore_spot"
    assert params == {
        "camera_id": "cam-1",
        "object_kind": "object",
        "box": [0.05, 0.15, 0.45, 0.65],
        "label": "Person",
    }
    # Without a box there is no spot: said, and nothing asked.
    count = len(asked)
    boxless = _event(id=8, bbox=None)
    view._show_details(boxless)
    view._ignore(boxless)
    assert len(asked) == count
    assert "no location box" in view._preview.explanation
    # One filling most of the picture would turn the camera's alerts off.
    huge = _event(id=9, bbox=[0.1, 0.1, 0.8, 0.8])
    view._show_details(huge)
    view._ignore(huge)
    assert len(asked) == count
    assert "too much of the picture" in view._preview.explanation
    view.shutdown()


def test_why_and_snooze_from_the_events_tab(qtbot, monkeypatch):
    recorder = _Recorder(
        {
            "alerts.get": SETTINGS,
            "alerts.explain": {
                "summary": "No alert was sent: alerts for Gate are snoozed.",
                "lines": [],
            },
            "alerts.unsnooze": {
                "camera_id": "cam-1",
                "until_ms": None,
                "snoozes": {},
                "ignore_spots": [],
            },
            "alerts.snooze": {
                "camera_id": "cam-1",
                "until_ms": 9,
                "snoozes": {"cam-1": {"until_ms": 4_102_444_800_000}},
                "ignore_spots": [],
            },
        }
    )
    view, _actions = _events_view(qtbot, monkeypatch, recorder)
    event = _event()
    view._show_details(event)
    view._preview._why.click()
    qtbot.waitUntil(lambda: "snoozed" in view._preview.explanation)
    assert recorder.calls[-1] == ("alerts.explain", {"event_id": 5})
    view._preview._snooze.click()  # snoozed: unsnooze
    qtbot.waitUntil(lambda: view._preview._snooze.text() == "Snooze 1h")
    assert recorder.calls[-1] == ("alerts.unsnooze", {"camera_id": "cam-1"})
    view._preview._snooze.click()
    qtbot.waitUntil(lambda: view._preview._snooze.text() == "Unsnooze")
    assert recorder.calls[-1] == ("alerts.snooze", {"camera_id": "cam-1", "duration_sec": 3600})
    view.shutdown()


# -- alerts dialog ----------------------------------------------------------------------


def _dialog(qtbot, monkeypatch, settings: dict[str, Any]):
    from neurowatch.dialogs import alerts_dialog

    recorder = _Recorder(
        {
            "alerts.get": settings,
            "alerts.history": {"deliveries": []},
            "events.sources": {},
            "alerts.set": lambda p: {**settings, **p},
            "alerts.unsnooze": {
                "camera_id": "cam-1",
                "until_ms": None,
                "snoozes": {},
                "ignore_spots": [SPOT],
            },
            "alerts.remove_ignore_spot": {"removed": True, "snoozes": {}, "ignore_spots": []},
        }
    )
    monkeypatch.setattr(alerts_dialog, "SyncIpcClient", recorder.client())
    dialog = alerts_dialog.AlertsDialog(None, [("cam-1", "Gate")])
    qtbot.addWidget(dialog)
    qtbot.waitUntil(lambda: dialog._rules.count() == 1)
    return dialog, recorder


def _tab_titles(dialog) -> list[str]:
    return [dialog._tabs.tabText(n) for n in range(dialog._tabs.count())]


def test_the_alerts_dialog_lists_and_ends_snoozes_and_spots(qtbot, monkeypatch):
    dialog, recorder = _dialog(qtbot, monkeypatch, SETTINGS)
    assert "Snoozed && ignored" in _tab_titles(dialog)
    assert dialog._snoozed.count() == 1
    assert dialog._snoozed.item(0).text().startswith("Gate · until")
    spot_text = dialog._spots.item(0).text()
    assert spot_text.startswith("Gate · Person · left 12–40%, top 30–70% · added "), spot_text
    assert not dialog._unsnooze.isEnabled()
    dialog._snoozed.setCurrentRow(0)
    assert dialog._unsnooze.isEnabled()
    dialog._unsnooze.click()
    qtbot.waitUntil(lambda: "No camera is snoozed" in dialog._snoozed.item(0).text())
    assert recorder.calls[-1] == ("alerts.unsnooze", {"camera_id": "cam-1"})
    dialog._spots.setCurrentRow(0)
    dialog._remove_spot.click()
    qtbot.waitUntil(lambda: "No spot is ignored" in dialog._spots.item(0).text())
    assert recorder.calls[-1] == (
        "alerts.remove_ignore_spot",
        {"id": "spot-0a1b2c3d", "camera_id": "cam-1"},
    )
    assert not dialog.dirty, "these take effect at once, apart from Save"
    dialog._settings.rules[0].enabled = False
    dialog._save_settings()
    qtbot.waitUntil(lambda: "Saved" in dialog._status.text())
    method, params = recorder.calls[-1]
    assert method == "alerts.set" and set(params) == {"channels", "rules"}


def test_an_older_recorder_has_no_snoozed_and_ignored_tab(qtbot, monkeypatch):
    older = {key: SETTINGS[key] for key in ("channels", "rules")}
    dialog, _recorder = _dialog(qtbot, monkeypatch, older)
    assert "Snoozed && ignored" not in _tab_titles(dialog)
