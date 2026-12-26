"""Plugin settings form: x-nw-order, long choice lists that scroll, area fields."""

from __future__ import annotations

from typing import Any

from PySide6.QtCore import QPoint, Qt
from PySide6.QtWidgets import QCheckBox, QScrollArea

from neurowatch.dialogs.plugin_dialogs import BindingEditor, Camera
from neurowatch.models.plugins import (
    Manifest,
    PluginBinding,
    apply_order,
    chosen_first,
    extra_fields,
    form_fields,
    needs_scroll,
)
from neurowatch.widgets.choice_list import ChoiceList
from neurowatch.widgets.zone_canvas import ZoneCanvas
from neurowatch.widgets.zone_editor import ZoneEditor

SQUARE = [[0.1, 0.1], [0.9, 0.1], [0.9, 0.9], [0.1, 0.9]]
PENTAGON = [[0.1, 0.1], [0.9, 0.1], [0.9, 0.9], [0.5, 0.95], [0.1, 0.9]]


def test_apply_order_puts_named_keys_first() -> None:
    assert apply_order(["a", "b", "c", "d"], ["c", "x", "a", "c"]) == ["c", "a", "b", "d"]
    assert apply_order(["a", "b"], []) == ["a", "b"]


def test_form_fields_follow_x_nw_order_at_the_top_level() -> None:
    schema: dict[str, Any] = {
        "x-nw-order": ["zeta", "alpha"],
        "properties": {
            "alpha": {"type": "integer"},
            "mid": {"type": "integer"},
            "zeta": {"type": "boolean"},
        },
    }
    assert [f.key for f in form_fields(schema)] == ["zeta", "alpha", "mid"]
    del schema["x-nw-order"]
    assert [f.key for f in form_fields(schema)] == ["alpha", "mid", "zeta"]


def test_item_fields_follow_x_nw_order() -> None:
    item = {
        "x-nw-order": ["b"],
        "properties": {"a": {"type": "integer"}, "b": {"type": "integer"}},
    }
    assert [f.key for f in extra_fields(item, frozenset())] == ["b", "a"]


def test_scroll_threshold_and_chosen_first() -> None:
    assert not needs_scroll(8) and needs_scroll(9)
    assert chosen_first(["a", "b", "c", "d"], ["d", "b"]) == ["b", "d", "a", "c"]


def test_a_long_choice_list_scrolls_and_searches(qtbot) -> None:
    names = [f"item{i}" for i in range(20)]
    short = ChoiceList(names[:5])
    long = ChoiceList(names, chosen=["item7"])
    qtbot.addWidget(short)
    qtbot.addWidget(long)
    assert not short.scrolls and long.scrolls
    assert long.summary.text() == "1 chosen"
    long.show()
    assert [c for c, b in long.boxes.items() if b.isVisible()] == ["item7"], "only what is in use"
    long.search.setText("item1")
    assert long.boxes["item1"].isVisible() and not long.boxes["item2"].isVisible()
    long.search.clear()
    long.show_all.setChecked(True)
    assert all(b.isVisible() for b in long.boxes.values())
    long.boxes["item9"].setChecked(True)
    long.show_all.setChecked(False)
    long.boxes["item9"].setChecked(False)
    shown = [c for c, b in long.boxes.items() if b.isVisible()]
    assert shown == ["item7", "item9"], "a row stays where it was after it is unticked"
    long.set_suggested(["item3"])
    assert [c for c, b in long.boxes.items() if b.isVisible()] == ["item3", "item7"]
    assert long.values() == ["item7"]


def _zones_schema() -> dict[str, Any]:
    return {
        "type": "array",
        "x-nw-widget": "nw:zones",
        "items": {
            "x-nw-order": ["sides_m", "frames"],
            "properties": {
                "frames": {"type": "integer", "title": "Frames", "minimum": 1, "default": 3},
                "sides_m": {
                    "type": "array",
                    "title": "Side lengths (metres)",
                    "items": {"type": "number", "minimum": 0},
                    "minItems": 4,
                    "maxItems": 4,
                },
            },
        },
    }


def test_side_lengths_only_for_a_four_corner_area(qtbot) -> None:
    fields = extra_fields(_zones_schema()["items"], frozenset({"id", "name", "kind", "points"}))
    assert [f.key for f in fields] == ["sides_m", "frames"]
    editor = ZoneEditor(
        [
            {"id": "a", "name": "Four", "kind": "include", "points": SQUARE},
            {"id": "b", "name": "Five", "kind": "include", "points": PENTAGON},
        ],
        area_fields=fields,
    )
    qtbot.addWidget(editor)
    editor.picker.setCurrentRow(0)
    assert editor.area_field_shown("sides_m") and editor.area_field_shown("frames")
    assert editor.sides_note.isHidden()
    editor.picker.setCurrentRow(1)
    assert not editor.area_field_shown("sides_m") and editor.area_field_shown("frames")
    assert not editor.sides_note.isHidden()


def test_binding_editor_shows_every_description(qtbot) -> None:
    from neurowatch.models.plugins import Manifest

    schema = {
        "properties": {
            "n": {"type": "integer", "title": "N", "description": "How many"},
            "pick": {
                "type": "array",
                "title": "Pick",
                "description": "Which ones",
                "items": {"enum": [f"o{i}" for i in range(12)]},
            },
        }
    }
    manifest = Manifest.from_dict({"id": "p", "name": "P", "config_schema": schema})
    editor = BindingEditor(manifest, [], None)
    qtbot.addWidget(editor)
    from PySide6.QtWidgets import QLabel

    texts = {label.text() for label in editor.findChildren(QLabel)}
    assert {"How many", "Which ones"} <= texts


def test_a_lists_labels_kept_with_its_options_are_shown() -> None:
    """Detect's "Alerts for" keeps its labels in ``items``: shown as "Traffic
    light", not the id ``traffic_light`` (the desktop showed ids, 2026-11-23)."""
    from neurowatch.models.plugins import form_fields

    schema = {
        "properties": {
            "alert_classes": {
                "type": "array",
                "items": {
                    "enum": ["person", "traffic_light"],
                    "x-nw-labels": {"person": "Person", "traffic_light": "Traffic light"},
                },
            }
        }
    }
    (field,) = form_fields(schema)
    assert field.kind == "many"
    assert field.choice_labels == {"person": "Person", "traffic_light": "Traffic light"}


def test_shape_summary_says_any_size_until_limited() -> None:
    from neurowatch.models.plugins import shape_summary

    defaults = {"min_size": 0, "max_size": 100, "min_ratio": 0, "max_ratio": 20}
    assert shape_summary(dict(defaults), defaults) == "Any size"
    assert shape_summary({**defaults, "min_size": 1, "max_size": 20}, defaults) == "1–20%"
    both = {**defaults, "min_size": 1, "max_size": 20, "min_ratio": 0.2, "max_ratio": 1.0}
    assert shape_summary(both, defaults) == "1–20%, 0.2–1"


def _detect_editor():
    from neurowatch.models.plugins import Manifest, PluginBinding

    classes = [f"class{i}" for i in range(80)]
    props = {
        "classes": {
            "type": "array",
            "x-nw-widget": "nw:classes",
            "title": "Detect",
            "items": {
                "x-nw-order": ["confidence", "confirm", "min_size", "max_size"],
                "properties": {
                    "id": {"enum": classes},
                    "confidence": {"type": "integer", "minimum": 10, "maximum": 95},
                    "confirm": {"type": "integer", "title": "Confirmed", "default": 70},
                    "min_size": {"type": "number", "title": "Smallest", "default": 0},
                    "max_size": {"type": "number", "title": "Largest", "default": 100},
                },
            },
        },
        "alert_classes": {
            "type": "array",
            "title": "Alerts for",
            "items": {"enum": classes},
        },
        "zones": {
            "type": "array",
            "x-nw-widget": "nw:zones",
            "items": {
                "properties": {
                    "classes": {
                        "type": "array",
                        "title": "Applies to",
                        "items": {"enum": classes},
                    }
                }
            },
        },
    }
    manifest = Manifest.from_dict({"id": "d", "name": "D", "config_schema": {"properties": props}})
    square = [[0.1, 0.1], [0.5, 0.1], [0.5, 0.5], [0.1, 0.5]]
    binding = PluginBinding(
        "d",
        "c1",
        True,
        {
            "classes": [{"id": "class1"}, {"id": "class2"}],
            "zones": [{"id": "a", "name": "A", "kind": "include", "points": square}] * 2,
        },
    )
    return BindingEditor(
        manifest, [], binding, endpoint="unix:/nonexistent/none.sock"
    )  # a dead endpoint: nothing reaches a real service


def test_opening_the_form_with_80_classes_is_quick(qtbot) -> None:
    """The form once built every class's inputs up front (seconds of freeze)."""
    import time

    start = time.perf_counter()
    editor = _detect_editor()
    elapsed = time.perf_counter() - start
    qtbot.addWidget(editor)
    assert elapsed < 1.0, f"building the form took {elapsed:.2f} s"
    picker = editor._inputs["classes"]
    assert picker._boxes is None, "rows wait until the list appears"
    assert len(editor.findChildren(QCheckBox)) < 60, "no 80-box lists built up front"
    assert picker.values()[0]["id"] == "class1"


def test_a_class_panel_is_made_only_when_opened(qtbot) -> None:
    editor = _detect_editor()
    qtbot.addWidget(editor)
    picker = editor._inputs["classes"]
    assert picker.boxes  # rows made
    assert picker._panels == {}
    picker._shape_buttons["class1"].setChecked(True)
    assert list(picker._panels) == ["class1"]
    picker.extra_input("class1", "min_size").setValue(5)
    assert picker._shape_buttons["class1"].text().endswith("5–100%")
    entry = picker.values()[0]
    assert entry["min_size"] == 5 and entry["confirm"] == 70


def _sectioned() -> dict[str, Any]:
    kinds = [f"kind{i}" for i in range(30)]
    advanced = {"type": "number", "minimum": 0, "maximum": 100, "x-nw-advanced": True}
    return {
        "x-nw-order": ["classes", "alert_classes", "zones", "ends", "fps"],
        "properties": {
            "classes": {
                "type": "array",
                "x-nw-widget": "nw:classes",
                "x-nw-alerts": "alert_classes",
                "title": "What to detect",
                "default": [{"id": "kind0"}, {"id": "kind2"}],
                "items": {
                    "properties": {
                        "id": {"enum": kinds},
                        "confidence": {
                            "type": "integer",
                            "minimum": 10,
                            "maximum": 95,
                            "default": 50,
                            "x-nw-ends": ["Finds more", "Fewer mistakes"],
                        },
                        "confirm": {**advanced, "title": "Confirmed at (%)", "default": 70},
                    }
                },
            },
            "alert_classes": {"type": "array", "items": {"enum": kinds}, "default": ["kind0"]},
            "zones": {
                "type": "array",
                "x-nw-widget": "nw:zones",
                "items": {
                    "properties": {
                        "classes": {"type": "array", "items": {"enum": kinds}},
                        "frames": {**advanced, "title": "Pictures in a row", "default": 3},
                    }
                },
            },
            "ends": {
                "type": "number",
                "default": 10,
                "title": "Ends after (seconds)",
                "x-nw-section": "Event timing",
            },
            "fps": {
                "type": "integer",
                "minimum": 1,
                "maximum": 10,
                "default": 2,
                "title": "Pictures per second",
                "x-nw-section": "Speed and hardware",
            },
        },
    }


def _sectioned_editor(qtbot, config: dict[str, Any], schema: dict[str, Any] | None = None):
    from neurowatch.models.plugins import Manifest, PluginBinding

    manifest = Manifest.from_dict({"id": "d", "name": "D", "config_schema": schema or _sectioned()})
    editor = BindingEditor(
        manifest, [], PluginBinding("d", "c1", True, config), endpoint="unix:/nonexistent/n.sock"
    )
    qtbot.addWidget(editor)
    return editor


def test_sections_are_closed_and_say_what_was_changed(qtbot) -> None:
    editor = _sectioned_editor(qtbot, {"ends": 25})
    folds = {fold._title.text(): fold for fold, _items in editor._folds}
    assert list(folds) == ["Event timing", "Speed and hardware"]
    assert not any(fold.is_open for fold in (*folds.values(), editor.video))
    assert folds["Event timing"].summary() == "Changed: Ends after"
    assert folds["Speed and hardware"].summary() == "Defaults"
    editor._inputs["fps"].setValue(6)
    assert folds["Speed and hardware"].summary() == "Changed: Pictures per second"
    editor.own_decoder.setChecked(True)
    assert editor.video.summary() == "Changed: Decoding"
    saved = editor.config()
    assert saved["ends"] == 25 and saved["fps"] == 6, "a closed section is saved too"


def test_alerts_are_a_switch_on_each_kinds_row(qtbot) -> None:
    editor = _sectioned_editor(
        qtbot,
        {"classes": [{"id": "kind2", "confidence": 40}], "alert_classes": ["kind5", "gone"]},
    )
    assert "alert_classes" not in editor._inputs, "no second list of the same kinds"
    picker = editor._inputs["classes"]
    editor.show()
    visible = [c for c, b in picker.boxes.items() if b.isVisible()]
    assert visible == ["kind0", "kind2"], "the chosen kind and the plugin's own suggestions"
    assert editor.config()["alert_classes"] == ["kind5", "gone"], "opening the form changes nothing"
    picker.alert_boxes["kind2"].setChecked(True)
    assert editor.config()["alert_classes"] == ["kind2", "kind5", "gone"]
    picker.search.setText("kind5")
    picker.boxes["kind5"].setChecked(True)
    assert picker.alert_boxes["kind5"].isChecked(), "its alert was kept while it was not detected"
    picker.search.setText("")
    assert picker.boxes["kind5"].isVisible()
    picker.sliders["kind2"].setValue(66)
    assert {e["id"]: e["confidence"] for e in editor.config()["classes"]}["kind2"] == 66


def test_an_alert_list_of_other_choices_stays_a_list(qtbot) -> None:
    schema = _sectioned()
    schema["properties"]["alert_classes"]["items"] = {"enum": ["kind0", "elsewhere"]}
    editor = _sectioned_editor(qtbot, {}, schema)
    assert "alert_classes" in editor._inputs
    assert editor._inputs["classes"]._alerts is None


def test_an_areas_fine_tuning_is_folded_and_offers_the_detected_kinds(qtbot) -> None:
    area = {"id": "a", "name": "A", "kind": "include", "points": SQUARE}
    editor = _sectioned_editor(qtbot, {"classes": [{"id": "kind7"}], "zones": [area]})
    zones = editor.zones
    assert zones is not None and zones.area_field_shown("frames")
    assert not zones.more.is_open and zones.more.summary() == "Defaults"
    zones._area_inputs["frames"].setValue(9)
    assert zones.more.summary() == "Changed: Pictures in a row"
    assert editor.config()["zones"][0]["frames"] == 9
    kinds = zones._area_inputs["classes"].list
    assert [c for c, b in kinds.boxes.items() if not b.isHidden()] == ["kind7"]
    editor._inputs["classes"].boxes["kind9"].setChecked(True)
    assert [c for c, b in kinds.boxes.items() if not b.isHidden()] == ["kind7", "kind9"]


def _areas_schema(kind: str) -> dict[str, Any]:
    """A plugin with areas: one short setting, or a table of kinds and areas
    with settings of their own."""
    areas: dict[str, Any] = {
        "id": {"type": "string"},
        "points": {"type": "array"},
    }
    if kind == "kinds":
        areas |= {
            f"n{i}": {"type": "integer", "minimum": 0, "maximum": 9, "title": f"Field {i}"}
            for i in range(6)
        }
        first = {
            "type": "array",
            "x-nw-widget": "nw:classes",
            "items": {"properties": {"id": {"enum": ["person", "car"]}}},
        }
    else:
        first = {"type": "integer", "minimum": 1, "maximum": 10, "title": "Sensitivity"}
    return {
        "x-nw-order": ["first", "zones"],
        "properties": {
            "first": first,
            "zones": {
                "type": "array",
                "x-nw-widget": "nw:zones",
                "items": {"type": "object", "properties": areas},
            },
        },
    }


def _open_editor(qtbot, kind: str) -> BindingEditor:
    manifest = Manifest(id="nw.x", name="X", config_schema=_areas_schema(kind))
    editor = BindingEditor(manifest, [Camera("c1", "Gate", {})], PluginBinding("nw.x", "c1"))
    scroll = QScrollArea()
    scroll.setWidgetResizable(True)
    scroll.setWidget(editor)
    qtbot.addWidget(scroll)
    scroll.resize(1100, 700)
    scroll.show()
    editor.scroll = scroll  # type: ignore[attr-defined]
    qtbot.wait(50)
    assert editor.zones is not None
    return editor


def test_every_plugin_with_areas_lays_its_settings_out_the_same(qtbot) -> None:
    pictures = []
    for kind in ("number", "kinds"):
        editor = _open_editor(qtbot, kind)
        canvas = editor.zones.canvas
        first = editor._inputs["first"]
        below = first.mapTo(editor, first.rect().bottomLeft()).y()
        assert canvas.mapTo(editor, canvas.rect().topLeft()).y() > below
        pictures.append((canvas.width(), canvas.mapTo(editor, canvas.rect().topLeft()).x()))
    assert pictures[0] == pictures[1], "the same picture in the same place"


def test_the_first_corner_is_where_the_mouse_clicked(qtbot) -> None:
    # The click makes the area; its settings then appear below and squeeze the
    # picture while they are laid out. The corner belongs to the picture as clicked.
    canvas = ZoneCanvas()
    qtbot.addWidget(canvas)
    canvas.resize(800, 450)
    canvas.show()
    canvas.changed.connect(lambda: canvas.resize(400, 300))
    qtbot.mouseClick(canvas, Qt.MouseButton.LeftButton, pos=QPoint(240, 135))
    assert canvas.zones()[0]["points"] == [[0.3, 0.3]]
