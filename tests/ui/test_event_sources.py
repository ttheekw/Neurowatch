"""Event choices by source: grouped rule editor, event filter, plugin labels."""

from __future__ import annotations

from typing import Any

from neurowatch.models.camera import CameraConfig
from neurowatch.models.event_sources import ANY_PLUGIN, EventSources
from neurowatch.models.events import Event

RAW: dict[str, Any] = {
    "groups": [
        {"id": "camera", "label": "On the camera"},
        {"id": "plugins", "label": "From plugins"},
        {"id": "recorder", "label": "Recorder problems"},
        {"id": "cloud", "label": "NeuroWatch Cloud"},
    ],
    "kinds": [
        {"kind": "motion", "label": "Motion", "group": "camera"},
        {"kind": "intrusion", "label": "Intrusion", "group": "camera"},
        {"kind": "tamper", "label": "Tampering", "group": "camera"},
        {"kind": "camera_offline", "label": "Camera offline", "group": "recorder"},
        {"kind": "backup_failed", "label": "Backup failed", "group": "cloud"},
    ],
    "cameras": {
        "cam-1": {
            "onvif": ["motion", "intrusion"],
            "onvif_assumed": False,
            "plugins": [{"id": "neurowatch-detect", "name": "NeuroWatch Detect"}],
        },
        "cam-2": {"onvif": ["motion", "tamper"], "onvif_assumed": False, "plugins": []},
    },
}
CAMERAS = [("cam-1", "Gate"), ("cam-2", "Yard")]


def _dialog(qtbot, rule, sources="raw"):
    from neurowatch.dialogs.alert_editors import RuleDialog
    from neurowatch.models.alerts import Channel

    sources = EventSources.parse(RAW) if sources == "raw" else sources
    dialog = RuleDialog(rule, CAMERAS, [Channel("desk", "This computer", "desktop")], None, sources)
    qtbot.addWidget(dialog)
    dialog.show()
    return dialog


def _rule(**kw):
    from neurowatch.models.alerts import Rule

    return Rule("r", "R", kw.pop("kinds", ["motion"]), ["desk"], **kw)


def test_sources_parse_and_reject_an_empty_reply():
    sources = EventSources.parse(RAW)
    assert sources is not None and [g for g, _ in sources.groups][:2] == ["camera", "plugins"]
    assert EventSources.parse({}) is None and EventSources.parse(RuntimeError("x")) is None
    assert [p.name for p in sources.plugins_on([])] == ["NeuroWatch Detect"]
    assert sources.plugins_on(["cam-2"]) == []


def test_rule_editor_shows_four_groups_and_only_what_the_cameras_raise(qtbot):
    dialog = _dialog(qtbot, _rule())
    shown = {k: b.isVisibleTo(dialog) for k, b in dialog._kinds.items()}
    assert shown["motion"] and shown["intrusion"] and shown["tamper"]  # every camera: union
    assert dialog._plugin_boxes[ANY_PLUGIN].text() == "Any plugin that raises events"
    assert dialog._plugin_boxes["neurowatch-detect"].text() == "NeuroWatch Detect"
    assert not {"person", "vehicle", "animal", "object"} & set(dialog._kinds)
    assert [h.text() for h, _g, _b in dialog._choice_groups.values()] == [
        "On the camera",
        "From plugins",
        "Recorder problems",
        "NeuroWatch Cloud",
    ]
    dialog._some_cameras.setChecked(True)
    dialog._cameras.boxes["cam-2"].setChecked(True)
    assert not dialog._kinds["intrusion"].isVisibleTo(dialog)
    assert not dialog._plugin_boxes["neurowatch-detect"].isVisibleTo(dialog)
    assert dialog._kinds["tamper"].isVisibleTo(dialog)


def test_a_choice_the_cameras_lack_stays_greyed_when_the_rule_has_it(qtbot):
    dialog = _dialog(
        qtbot,
        _rule(kinds=["motion", "intrusion"], plugins=["neurowatch-detect"], cameras=["cam-2"]),
    )
    for box in (dialog._kinds["intrusion"], dialog._plugin_boxes["neurowatch-detect"]):
        assert box.isVisibleTo(dialog) and box.property("unavailable") is True
        assert "not available on this camera" in box.text()
    assert dialog._kinds["motion"].property("unavailable") is False
    dialog._kinds["intrusion"].setChecked(False)  # removing it hides it
    assert not dialog._kinds["intrusion"].isVisibleTo(dialog)


def test_rule_save_carries_plugins_and_needs_a_kind_or_a_plugin(qtbot):
    dialog = _dialog(qtbot, _rule(kinds=[]))
    dialog._accept()
    assert dialog._error.isVisibleTo(dialog) and "kind of event" in dialog._error.text()
    dialog._plugin_boxes["neurowatch-detect"].setChecked(True)
    dialog._plugin_boxes[ANY_PLUGIN].setChecked(True)
    dialog._name.setText("Plugins")
    dialog._accept()
    assert dialog.rule.plugins == ["*", "neurowatch-detect"] and dialog.rule.kinds == []
    assert dialog.rule.to_dict()["plugins"] == ["*", "neurowatch-detect"]


def test_dead_kinds_in_a_rule_read_as_any_plugin(qtbot):
    dialog = _dialog(qtbot, _rule(kinds=["person", "motion"]))
    rule = dialog.read()
    assert rule.kinds == ["motion"] and rule.plugins == ["*"]


def test_older_recorder_gets_todays_kinds_minus_the_dead_ones(qtbot):
    dialog = _dialog(qtbot, _rule(), sources=None)
    assert "tamper" in dialog._kinds and "person" not in dialog._kinds
    assert not dialog._plugin_boxes
    assert [h.text() for h, _g, _b in dialog._choice_groups.values()] == [
        "On the camera",
        "Recorder problems",
        "NeuroWatch Cloud",
    ]
    assert "plugins" not in _rule().to_dict()


def test_alerts_dialog_fetches_sources_and_falls_back_on_an_older_recorder(qtbot, monkeypatch):
    from neurowatch.dialogs import alerts_dialog

    def make(old: bool):
        class Client:
            def __init__(self, endpoint):
                pass

            def call(self, method, params):
                if method == "events.sources":
                    if old:
                        raise RuntimeError("method not found")
                    return RAW
                return {"channels": [], "rules": []} if method == "alerts.get" else {}

        return Client

    for old in (False, True):
        monkeypatch.setattr(alerts_dialog, "SyncIpcClient", make(old))
        dialog = alerts_dialog.AlertsDialog(None, CAMERAS)
        qtbot.addWidget(dialog)
        qtbot.waitUntil(
            lambda d=dialog: d._status.text() == "" and "Loading" not in d._status.text()
        )
        assert dialog._sources.knows_plugins is not old


def test_event_filter_offers_the_groups_and_sends_choices(qtbot):
    from neurowatch.widgets.events_view import EventsView

    view = EventsView(None, [CameraConfig(id="cam-1", name="Gate", url="rtsp://x")])
    qtbot.addWidget(view)
    view._on_sources(RAW)
    combo = view._kind_filter
    headings = [combo.itemText(i) for i in range(combo.count()) if combo.itemData(i) is None]
    assert headings == [
        "On the camera",
        "From plugins",
        "Recorder problems",
        "NeuroWatch Cloud",
        "Other",
    ]
    combo.setCurrentIndex(combo.findText("NeuroWatch Detect"))
    assert view._filter_params()["choices"] == ["plugin:neurowatch-detect"]
    assert "kinds" not in view._filter_params()
    combo.setCurrentIndex(combo.findText("Motion"))
    assert view._filter_params()["choices"] == ["kind:motion"]
    plugin_event = Event.from_dict(
        {
            "id": 1,
            "kind": "object",
            "start_ms": 1,
            "detail": "Car",
            "plugin": {"id": "neurowatch-detect", "name": "NeuroWatch Detect"},
        }
    )
    motion = Event.from_dict({"id": 2, "kind": "motion", "start_ms": 2})
    assert plugin_event and motion
    assert not view._matches(plugin_event) and view._matches(motion)
    combo.setCurrentIndex(combo.findText("Any plugin that raises events"))
    assert view._matches(plugin_event) and not view._matches(motion)
    view.shutdown()


def test_older_recorder_keeps_kinds_in_the_filter(qtbot):
    from neurowatch.widgets.events_view import EventsView

    view = EventsView(None, [])
    qtbot.addWidget(view)
    view._on_sources(RuntimeError("method not found"))
    texts = [view._kind_filter.itemText(i) for i in range(view._kind_filter.count())]
    assert "Any plugin that raises events" not in texts and "Person" not in texts
    view._kind_filter.setCurrentIndex(view._kind_filter.findText("Motion"))
    assert view._filter_params()["kinds"] == ["motion"]
    view.shutdown()


def test_plugin_and_legacy_events_read_with_their_source():
    plugin = Event.from_dict(
        {
            "id": 1,
            "kind": "object",
            "start_ms": 1,
            "detail": "Car",
            "plugin": {"id": "neurowatch-detect", "name": "NeuroWatch Detect"},
        }
    )
    assert plugin and plugin.describe("Gate") == "Car (NeuroWatch Detect)"
    legacy = Event.from_dict({"id": 2, "kind": "person", "start_ms": 1, "detail": "Person"})
    assert legacy and legacy.kind == "object" and legacy.legacy
    assert legacy.describe() == "Person (older event)"
    bare = Event.from_dict({"id": 3, "kind": "vehicle", "start_ms": 1})
    assert bare and bare.describe() == "Vehicle (older event)"
    assert Event.from_dict({"id": 4, "kind": "object", "start_ms": 1}).describe() == "Plugin event"  # type: ignore[union-attr]


def test_no_person_vehicle_animal_labels_or_icons_remain():
    from neurowatch.models.events import EVENT_LABELS
    from neurowatch.widgets.event_icons import _GLYPHS

    for kind in ("person", "vehicle", "animal"):
        assert kind not in EVENT_LABELS and kind not in _GLYPHS
    assert "object" in _GLYPHS
