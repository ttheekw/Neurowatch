"""Models of a detection plugin: added in the app, shown with their state,
chosen per camera."""

from __future__ import annotations

import json
from pathlib import Path
from typing import Any

import pytest
import shiboken6
from PySide6.QtWidgets import QWidget

from neurowatch.dialogs.plugin_dialogs import BindingEditor, Camera
from neurowatch.models import detect_models
from neurowatch.models.plugins import Manifest, PluginBinding, model_of
from neurowatch.widgets import plugin_models
from neurowatch.widgets.plugin_models import AddModelDialog, ModelsCard

SITE = {
    "id": "site",
    "name": "Site model",
    "prefix": "site__",
    "state": "ready",
    "kinds": 3,
    "start": ["site__helmet", "site__vest"],
}
OWN = {
    "id": "",
    "name": "Built in",
    "prefix": "",
    "state": "ready",
    "kinds": 2,
    "start": ["person"],
}
KINDS = ["person", "car", "site__helmet", "site__vest", "site__crane"]


def manifest(models: list[dict[str, Any]] | None = None) -> Manifest:
    schema = {
        "properties": {
            "classes": {
                "type": "array",
                "title": "What to detect",
                "x-nw-widget": "nw:classes",
                "x-nw-models": [OWN, SITE] if models is None else models,
                "x-nw-add-models": True,
                "default": [{"id": "person", "confidence": 50}],
                "items": {
                    "properties": {
                        "id": {"enum": KINDS},
                        "confidence": {"type": "integer", "minimum": 5, "maximum": 95},
                    }
                },
            }
        }
    }
    return Manifest(id="nw.detect", name="NeuroWatch Detect", config_schema=schema)


def editor(qtbot: Any, config: dict[str, Any] | None = None, **kwargs: Any) -> BindingEditor:
    camera = Camera("c1", "Gate", None)
    binding = PluginBinding("nw.detect", "c1", config=config or {})
    form = BindingEditor(manifest(**kwargs), [camera], binding)
    qtbot.addWidget(form)
    form.show()
    qtbot.waitUntil(lambda: form._opened_as is not None)
    assert not form.edited()
    return form


def ids(form: BindingEditor) -> list[str]:
    return [c["id"] for c in form.config()["classes"]]


def test_a_camera_chooses_its_models(qtbot: Any) -> None:
    form = editor(qtbot)
    picker = form._inputs["classes"]
    assert [b.text() for b in picker.model_boxes.values()] == ["Built in", "Site model"]
    assert ids(form) == ["person"]
    # Only the kinds of the models it uses are offered, a search included.
    picker.search.setText("helmet")
    assert picker.boxes["site__helmet"].isHidden()
    picker.search.setText("")
    picker.model_boxes["site"].setChecked(True)
    assert ids(form) == ["person", "site__helmet", "site__vest"]
    assert form.edited()
    picker.model_boxes[""].setChecked(False)
    assert ids(form) == ["site__helmet", "site__vest"]


def test_a_chosen_model_with_nothing_to_look_for_says_so(qtbot: Any) -> None:
    form = editor(qtbot, {"classes": [{"id": "site__crane", "confidence": 40}]})
    picker = form._inputs["classes"]
    assert not picker.model_boxes[""].isChecked()
    assert picker.model_boxes["site"].isChecked()
    picker.boxes["site__crane"].setChecked(False)
    assert "Site model" in picker.model_note.text()
    picker.model_boxes["site"].setChecked(False)
    assert "nothing is looked for" in picker.model_note.text()


def test_one_model_is_shown_with_where_to_add_more(qtbot: Any) -> None:
    form = editor(qtbot, models=[OWN])
    picker = form._inputs["classes"]
    assert [b.isChecked() for b in picker.model_boxes.values()] == [True]
    assert "Add Model" in picker.model_note.text() and not picker.model_note.isHidden()
    assert not form.edited()


def test_a_class_belongs_to_the_longest_prefix() -> None:
    models = manifest().models
    assert model_of(models, "site__helmet").ident == "site"
    assert model_of(models, "car").ident == ""
    assert manifest().model_used(models[0], {})
    assert not manifest().model_used(models[1], {})


def write_status(folder: Path, *models: dict[str, Any]) -> None:
    folder.mkdir(parents=True, exist_ok=True)
    (folder / "status.json").write_text(json.dumps({"version": 1, "models": list(models)}))


def test_a_model_is_handed_over_whole_and_last(tmp_path: Path) -> None:
    file = tmp_path / "best.onnx"
    file.write_bytes(b"model")
    folder = tmp_path / "models"
    write_status(folder, {"id": "", "name": "Built in", "state": "ready"})
    token = detect_models.hand_over(folder, file, "Site model")
    incoming = folder / "incoming"
    assert (incoming / f"{token}.onnx").read_bytes() == b"model"
    assert json.loads((incoming / f"{token}.request.json").read_text()) == {"name": "Site model"}
    assert not list(incoming.glob("*.part"))
    library = detect_models.read_library(folder)
    assert library is not None and library.handovers[0].name == "Site model"


def test_a_failed_copy_leaves_nothing(tmp_path: Path) -> None:
    file = tmp_path / "best.onnx"
    file.write_bytes(b"model")
    with pytest.raises(OSError):
        detect_models.hand_over(tmp_path / "m", file, "x", tmp_path / "missing.json")
    assert list((tmp_path / "m" / "incoming").iterdir()) == []


def test_what_cannot_be_added_is_said(tmp_path: Path) -> None:
    file = tmp_path / "best.onnx"
    file.write_bytes(b"model")
    weights = tmp_path / "best.pt"
    weights.write_bytes(b"x")
    assert detect_models.model_problem(str(file), "Site", []) is None
    assert ".onnx" in (detect_models.model_problem(str(weights), "Site", []) or "")
    assert "already" in (detect_models.model_problem(str(file), "site", ["Site"]) or "")
    assert detect_models.model_problem(str(file), "  ", []) is not None
    assert detect_models.model_problem("", "Site", []) is not None
    with pytest.raises(ValueError):
        detect_models.remove_model(tmp_path, "../best")


def card(qtbot: Any, folder: Path | None, connected: bool = True) -> ModelsCard:
    shown = ModelsCard(
        manifest().models,
        lambda m: ["Gate"] if m.ident else [],
        folder=folder,
        connected=lambda: connected,
    )
    qtbot.addWidget(shown)
    return shown


def texts(widget: ModelsCard) -> str:
    from PySide6.QtWidgets import QLabel

    return "\n".join(
        label.text()
        for i in range(widget._rows.count())
        for label in widget._rows.itemAt(i).widget().findChildren(QLabel)
    )


def test_the_card_follows_the_plugin(qtbot: Any, tmp_path: Path) -> None:
    write_status(tmp_path, {"id": "", "name": "Built in", "state": "ready", "kinds": 80})
    shown = card(qtbot, tmp_path)
    assert not shown.add_button.isHidden() and shown.note.isHidden()
    incoming = tmp_path / "incoming"
    incoming.mkdir()
    (incoming / "a1.request.json").write_text('{"name": "Site model"}')
    shown.refresh()
    assert "Loading…" in texts(shown)
    (incoming / "a1.request.json").unlink()
    (incoming / "a1.error.json").write_text('{"name": "Site model", "error": "no classes"}')
    shown.refresh()
    assert "Not added: no classes" in texts(shown)
    shown._dismiss("a1")
    write_status(
        tmp_path,
        {"id": "", "name": "Built in", "state": "ready"},
        {"id": "site", "name": "Site model", "state": "ready", "layout": "YOLOv8", "input": 640},
    )
    shown.refresh()
    assert "YOLOv8 · 640×640 · Used by Gate" in texts(shown)
    assert "Not added" not in texts(shown)


def test_a_plugin_elsewhere_is_only_shown(qtbot: Any) -> None:
    shown = card(qtbot, None)
    assert shown.add_button.isHidden() and not shown.note.isHidden()
    assert "Site model" in texts(shown)


def test_removing_a_model_in_use_names_its_cameras(
    qtbot: Any, tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    write_status(tmp_path, {"id": "site", "name": "Site model", "state": "ready"})
    for name in ("site.onnx", "site.json"):
        (tmp_path / name).write_text("x")
    asked: list[str] = []
    monkeypatch.setattr(plugin_models, "ask", lambda _p, _t, text, **_k: asked.append(text) or True)
    shown = card(qtbot, tmp_path)
    shown._remove(shown._library.models[0], ["Gate"])
    assert "Gate will stop" in asked[0]
    assert not (tmp_path / "site.onnx").exists() and not (tmp_path / "site.json").exists()


def test_the_dialog_hands_the_file_over(qtbot: Any, tmp_path: Path) -> None:
    file = tmp_path / "site_model.onnx"
    file.write_bytes(b"model")
    dialog = AddModelDialog(tmp_path / "models", ["Built in"])
    qtbot.addWidget(dialog)
    dialog.accept()
    assert "Choose" in dialog.problem.text()
    dialog.file_edit.setText(str(file))
    assert dialog.name_edit.text() == "site model"
    with qtbot.waitSignal(dialog.accepted, timeout=5000):
        dialog.accept()
    library = tmp_path / "models" / "incoming"
    assert len(list(library.glob("*.request.json"))) == 1


def test_the_add_window_outlives_its_page(
    qtbot: Any, tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    """A model just loaded makes the plugin connect again, which rebuilds the
    page: the window for the next model stays open."""
    write_status(tmp_path, {"id": "", "name": "Built in", "state": "ready"})
    window = QWidget()
    qtbot.addWidget(window)
    shown = ModelsCard(
        manifest().models, lambda _m: [], folder=tmp_path, connected=lambda: True, parent=window
    )
    alive: list[bool] = []

    def run(dialog: AddModelDialog) -> int:
        shown.setParent(None)
        shiboken6.delete(shown)
        alive.append(shiboken6.isValid(dialog))
        return 0

    monkeypatch.setattr(plugin_models, "run_dialog", run)
    shown._add()
    assert alive == [True]
