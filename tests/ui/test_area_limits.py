"""An area's own confidence, size and time limits are in view and saved."""

from __future__ import annotations

from neurowatch.models.plugins import form_fields
from neurowatch.widgets.zone_editor import ZoneEditor

INCLUDE = ["include"]
SCHEMA = {
    "properties": {
        "zones": {
            "type": "array",
            "x-nw-widget": "nw:zones",
            "items": {
                "type": "object",
                "x-nw-order": ["size_limits", "loiter_sec", "min_speed_kmh"],
                "properties": {
                    "id": {"type": "string"},
                    "points": {"type": "array"},
                    "size_limits": {
                        "type": "array",
                        "title": "Confidence and size here",
                        "x-nw-zone-kinds": INCLUDE,
                        "items": {
                            "type": "object",
                            "required": ["id"],
                            "x-nw-order": ["confidence", "min_size"],
                            "properties": {
                                "id": {"enum": ["bus", "person"]},
                                "confidence": {
                                    "type": "integer",
                                    "minimum": 0,
                                    "maximum": 95,
                                    "default": 0,
                                    "x-nw-zero": "As the camera",
                                    "title": "Confidence (%)",
                                },
                                "min_size": {"type": "number", "minimum": 0, "default": 0},
                            },
                        },
                    },
                    "loiter_sec": {
                        "type": "number",
                        "minimum": 0,
                        "default": 0,
                        "title": "Time in the area (seconds)",
                        "x-nw-zone-kinds": INCLUDE,
                    },
                    "min_speed_kmh": {
                        "type": "number",
                        "minimum": 0,
                        "default": 0,
                        "title": "Minimum speed (km/h)",
                        "x-nw-advanced": True,
                        "x-nw-zone-kinds": INCLUDE,
                    },
                },
            },
        }
    }
}


def test_an_area_has_its_own_confidence_beside_its_size_and_time(qtbot):
    field = form_fields(SCHEMA)[0]
    zone = {"id": "a", "kind": "include", "points": [[0, 0], [1, 0], [1, 1]]}
    editor = ZoneEditor([zone], area_fields=field.area_fields)
    qtbot.addWidget(editor)
    editor.set_suggested(["person"])
    assert editor.area_field_shown("size_limits") and editor.area_field_shown("loiter_sec")
    assert editor.more.about() == "Minimum speed"

    limits = editor._area_inputs["size_limits"]
    assert limits.choice.itemData(1) == "person", "what the camera detects comes first"
    limits.choice.setCurrentIndex(1)
    limits.add.click()
    confidence = limits.rows["person"].inputs["confidence"]
    assert confidence.text() == "As the camera"
    assert editor.zones()[0]["size_limits"] == [{"id": "person", "confidence": 0, "min_size": 0}]
    confidence.setValue(35)
    assert confidence.text() == "35"
    assert editor.zones()[0]["size_limits"][0]["confidence"] == 35
