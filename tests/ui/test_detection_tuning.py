"""The detection tuning helper: recent events of one object kind with their
score, box size and shape, sorting, previewed limits, suggestions from
marked false alarms, and the dialog opened from a camera's plugin settings."""

from __future__ import annotations

import re
from pathlib import Path
from typing import Any

import pytest
from PySide6.QtCore import QRect, QRectF, Qt
from PySide6.QtGui import QPainter, QPixmap
from PySide6.QtWidgets import QStyleOptionViewItem

from neurowatch.dialogs.detection_tuning_dialog import PICTURE, TILE
from neurowatch.models import detection_tuning as tuning
from neurowatch.models.camera import CameraConfig
from neurowatch.models.detection_tuning import Limits, Sample
from neurowatch.models.event_images import PictureNote
from neurowatch.models.events import Event
from neurowatch.models.plugins import PluginsConfig

ROOT = Path(__file__).resolve().parents[2]
DETECT = {"id": "nw.detect", "name": "NeuroWatch Detect"}
CAMERAS = [
    CameraConfig(id="cam-a", name="Gate", url="rtsp://x/a"),
    # A USB camera's events are like any other camera's.
    CameraConfig(id="usb-1", name="Bench", url="/dev/video0"),
]


def _raw(
    id_: int,
    score: float | None = 0.8,
    bbox: list[float] | None = None,
    *,
    detail: str = "Car",
    cam: str = "cam-a",
    **extra: Any,
) -> dict[str, Any]:
    raw: dict[str, Any] = {
        "id": id_,
        "kind": "object",
        "camera_id": cam,
        "start_ms": 1_800_000_000_000 + id_ * 1000,
        "end_ms": 1_800_000_000_000 + id_ * 1000 + 5000,
        "source": "plugin",
        "detail": detail,
        "plugin": DETECT,
        "thumbnail": "saved",
        **extra,
    }
    if score is not None:
        raw["score"] = score
    if bbox is not None:
        raw["bbox"] = bbox
    return raw


def _event(*args: Any, **kwargs: Any) -> Event:
    event = Event.from_dict(_raw(*args, **kwargs))
    assert event is not None
    return event


def _samples(*events: Event) -> list[Sample]:
    return [Sample(e) for e in events]


# ── Score, box size and shape ──────────────────────────────────────────────


def test_a_sample_reads_score_size_and_shape_from_the_event():
    sample = Sample(_event(1, 0.874, [0.1, 0.2, 0.18, 0.19]))
    assert sample.score == pytest.approx(87.4)
    assert sample.width == pytest.approx(18)
    assert sample.height == pytest.approx(19)
    # Area as a percent of the picture: width × height of its fractions.
    assert sample.size == pytest.approx(0.18 * 0.19 * 100)
    # Width ÷ height of the same fractions, as Narrowest and Widest compare it.
    assert sample.shape == pytest.approx(0.18 / 0.19)
    # Where it stands: the middle of the box's bottom edge.
    assert sample.foot == pytest.approx((0.19, 0.39))
    assert tuning.score_text(sample) == "87%"
    assert tuning.size_text(sample) == "3.4% (18 × 19%)"
    assert tuning.shape_text(sample) == "0.95"


def test_an_event_without_score_or_box_says_so():
    sample = Sample(_event(1, None, None))
    assert (sample.score, sample.size, sample.shape, sample.foot) == (None, None, None, None)
    assert tuning.score_text(sample) == "No score"
    assert tuning.size_text(sample) == "No box"
    assert tuning.shape_text(sample) == ""


@pytest.mark.parametrize(
    ("bbox", "text"),
    [
        ([0, 0, 0.05, 0.05], "0.25% (5 × 5%)"),
        ([0, 0, 0.3, 0.4], "12% (30 × 40%)"),
        ([0, 0, 1, 1], "100% (100 × 100%)"),
    ],
)
def test_box_sizes_read_with_sensible_precision(bbox, text):
    assert tuning.size_text(Sample(_event(1, 0.5, bbox))) == text


def test_recent_events_are_read_for_one_camera_and_object_events_only():
    assert tuning.recent_params("usb-1") == {
        "camera_ids": ["usb-1"],
        "kinds": ["object"],
        "limit": 1000,
    }


# ── Kinds ──────────────────────────────────────────────────────────────────


def test_kinds_are_listed_most_events_first_and_told_apart_by_plugin():
    other = {"id": "acme.yolo", "name": "Acme"}
    events = [
        _event(1, detail="Car"),
        _event(2, detail="Person"),
        _event(3, detail="Car"),
        _event(4, detail="Person", plugin=other),
        _event(5, detail="Car"),
        Event.from_dict({"id": 6, "kind": "motion", "camera_id": "cam-a", "start_ms": 1}),
        _event(7, detail="  "),
    ]
    kinds = tuning.object_kinds([e for e in events if e is not None])
    assert [(k.label, k.count) for k in kinds] == [
        ("Car", 3),
        ("Person (Acme)", 1),
        ("Person (NeuroWatch Detect)", 1),
    ]
    person = next(k for k in kinds if k.plugin_id == "nw.detect" and k.detail == "Person")
    assert [s.event.id for s in tuning.samples_of(events, person.key)] == [2]  # type: ignore[arg-type]


def test_older_person_events_are_a_kind_of_their_own():
    legacy = Event.from_dict({"id": 9, "kind": "person", "camera_id": "cam-a", "start_ms": 5})
    assert legacy is not None
    assert [(k.key, k.label) for k in tuning.object_kinds([legacy])] == [(("", "Person"), "Person")]


# ── Sorting ────────────────────────────────────────────────────────────────


def _sortable() -> list[Sample]:
    return _samples(
        _event(1, 0.9, [0, 0, 0.3, 0.4]),  # size 12, shape 0.75
        _event(2, 0.55, [0, 0, 0.02, 0.05]),  # size 0.1, shape 0.4
        _event(3, None, None),
        _event(4, 0.7, [0, 0, 0.5, 0.2]),  # size 10, shape 2.5
        _event(5, 0.7, [0, 0, 0.3, 0.4]),  # same as 1, newer
    )


@pytest.mark.parametrize(
    ("order", "ids"),
    [
        ("newest", [5, 4, 3, 2, 1]),
        ("score_low", [2, 5, 4, 1, 3]),
        ("score_high", [1, 5, 4, 2, 3]),
        ("size_small", [2, 4, 5, 1, 3]),
        ("size_large", [5, 1, 4, 2, 3]),
        ("shape_narrow", [2, 5, 1, 4, 3]),
        ("shape_wide", [4, 5, 1, 2, 3]),
    ],
)
def test_sorting_puts_events_without_the_value_last_and_ties_newest_first(order, ids):
    assert [s.event.id for s in tuning.sort_samples(_sortable(), order)] == ids


def test_every_sort_order_has_a_label():
    assert {order for order, _label in tuning.SORTS} == {
        "newest",
        "score_low",
        "score_high",
        "size_small",
        "size_large",
        "shape_narrow",
        "shape_wide",
    }


# ── Previewing limits ─────────────────────────────────────────────────────


def test_limits_hide_as_the_detector_compares_and_name_the_setting():
    sample = Sample(_event(1, 0.5, [0, 0, 0.25, 0.5]))  # 50%, size 12.5, shape 0.5
    assert Limits().reasons(sample) == ()
    assert (
        Limits(min_score=50, min_size=12.5, max_size=12.5, min_shape=0.5, max_shape=0.5).reasons(
            sample
        )
        == ()
    ), "a value at a limit is kept"
    assert Limits(min_score=51).reasons(sample) == (tuning.CONFIDENCE_LABEL,)
    assert Limits(min_size=13).reasons(sample) == (tuning.SMALLEST_LABEL,)
    assert Limits(max_size=12).reasons(sample) == (tuning.LARGEST_LABEL,)
    assert Limits(min_shape=0.6).reasons(sample) == (tuning.NARROWEST_LABEL,)
    assert Limits(max_shape=0.4).reasons(sample) == (tuning.WIDEST_LABEL,)
    wide = Sample(_event(2, 0.6, [0, 0, 1, 0.04]))  # shape 25
    assert Limits(max_shape=20).reasons(wide) == (), "Widest at 20 is no limit"
    assert not Limits().any and Limits(min_size=1).any


def test_an_event_without_the_value_is_never_hidden_by_its_limit():
    sample = Sample(_event(1, None, None))
    assert (
        Limits(min_score=90, min_size=50, max_size=1, min_shape=5, max_shape=0.1).reasons(sample)
        == ()
    )


def test_preview_counts_kept_and_hidden_events_and_the_marked_ones():
    samples = _sortable()
    result = tuning.preview(samples, Limits(min_score=60), marked={2, 4, 999})
    assert (result.total, result.kept, result.hidden) == (5, 4, 1)
    assert (result.marked, result.marked_hidden, result.others_hidden) == (2, 1, 0)
    assert tuning.preview_text(result) == (
        "Keeps 4 of 5 events and hides 1. Hides 1 of 2 marked false alarms and 0 other events."
    )
    assert tuning.preview_text(tuning.preview(samples, Limits())) == "Keeps all 5 events."
    assert tuning.preview_text(tuning.preview([], Limits())) == "No events to preview."


# ── Suggestions ────────────────────────────────────────────────────────────


def _cars() -> list[Sample]:
    return _samples(
        _event(1, 0.9, [0.1, 0.1, 0.3, 0.4]),  # real
        _event(2, 0.55, [0.5, 0.8, 0.02, 0.05]),  # false alarm: small, low score
        _event(3, 0.8, [0.2, 0.2, 0.2, 0.3]),  # real
        _event(4, 0.6, [0.52, 0.82, 0.03, 0.04]),  # false alarm
    )


def test_marked_false_alarms_suggest_limits_that_keep_the_real_events():
    found = tuning.suggest(_cars(), {2, 4})
    assert [(s.setting, s.value, s.others_hidden) for s in found] == [
        (tuning.CONFIDENCE_LABEL, 70, 0),
        (tuning.SMALLEST_LABEL, 3, 0),
    ]
    assert found[0].limits == Limits(min_score=70)
    assert found[1].text == (
        "Smallest (% of picture): 3 hides them and keeps every other event shown."
    )
    # Each suggestion does what it says.
    for suggestion in found:
        result = tuning.preview(_cars(), suggestion.limits, {2, 4})
        assert (result.marked_hidden, result.others_hidden) == (2, 0)


def test_a_large_false_alarm_suggests_a_largest_limit_and_a_wide_one_a_widest_limit():
    samples = _samples(
        _event(1, 0.8, [0, 0, 0.2, 0.4]),  # size 8, shape 0.5
        _event(2, 0.8, [0, 0, 0.25, 0.4]),  # size 10, shape 0.625
        _event(3, 0.8, [0, 0, 0.9, 0.3]),  # false alarm: size 27, shape 3
    )
    found = {s.setting: s for s in tuning.suggest(samples, {3})}
    assert set(found) == {tuning.LARGEST_LABEL, tuning.WIDEST_LABEL}
    largest, widest = found[tuning.LARGEST_LABEL], found[tuning.WIDEST_LABEL]
    assert 10 <= largest.value < 27 and largest.others_hidden == 0
    assert 0.625 <= widest.value < 3 and widest.others_hidden == 0


def test_limits_that_would_hide_every_event_are_not_suggested():
    samples = _samples(
        _event(1, 0.9, [0, 0, 0.1, 0.1]),
        _event(2, 0.5, [0, 0, 0.3, 0.3]),  # false alarm: the biggest, the lowest score
    )
    found = tuning.suggest(samples, {2})
    assert [s.setting for s in found] == [tuning.CONFIDENCE_LABEL, tuning.LARGEST_LABEL]
    assert tuning.suggest(samples, set()) == []


def test_a_limit_that_also_hides_real_events_says_how_many():
    samples = _samples(
        _event(1, 0.62, [0, 0, 0.1, 0.1]),  # real, a low score
        _event(2, 0.9, [0, 0, 0.1, 0.1]),
        _event(3, 0.65, [0, 0, 0.1, 0.1]),  # false alarm
    )
    found = tuning.suggest(samples, {3})
    assert [(s.setting, s.value, s.others_hidden) for s in found] == [
        (tuning.CONFIDENCE_LABEL, 78, 1)
    ]
    assert found[0].text.endswith("also hides 1 other event.")


def test_an_ignore_area_is_suggested_where_the_false_alarms_stood():
    area = tuning.suggest_area(_cars(), {2, 4})
    assert area is not None
    # Feet at (51, 85) and (53.5, 86), with a 2% margin.
    assert (round(area.left), round(area.top), round(area.right), round(area.bottom)) == (
        49,
        83,
        56,
        88,
    )
    assert area.others_inside == 0
    assert "no other event shown stood there" in area.text
    assert tuning.suggest_area(_cars(), set()) is None


# ── Docs ───────────────────────────────────────────────────────────────────


def _detect_row() -> str:
    readme = (ROOT / "README.md").read_text(encoding="utf-8")
    match = re.search(r"^\| What to detect \|.*$", readme, re.MULTILINE)
    assert match is not None
    return match.group(0)


def test_the_readme_lists_every_per_kind_detection_filter():
    row = _detect_row()
    for label in ("Confidence", "Confirmed at", "Smallest", "Largest", "Narrowest", "Widest"):
        assert f"**{label}**" in row, label
    assert "**Fine-tune**" in row


def test_the_readme_and_the_helper_use_the_settings_labels():
    readme = (ROOT / "README.md").read_text(encoding="utf-8")
    assert "**Tune Detection…**" in readme
    for label in (
        tuning.CONFIDENCE_LABEL,
        tuning.SMALLEST_LABEL,
        tuning.LARGEST_LABEL,
        tuning.NARROWEST_LABEL,
        tuning.WIDEST_LABEL,
    ):
        short = label.split(" (")[0]
        assert f"**{short}**" in _detect_row(), short


def test_the_helpers_text_and_fields_use_the_settings_labels():
    from neurowatch.dialogs.detection_tuning_dialog import INTRO

    for label in ("What to detect", "Confidence", "Confirmed at", "Fine-tune"):
        assert label in INTRO, label
    # NeuroWatch Detect's own setting titles.
    assert (
        tuning.CONFIDENCE_LABEL,
        tuning.SMALLEST_LABEL,
        tuning.LARGEST_LABEL,
        tuning.NARROWEST_LABEL,
        tuning.WIDEST_LABEL,
    ) == (
        "Confidence (%)",
        "Smallest (% of picture)",
        "Largest (% of picture)",
        "Narrowest (width ÷ height)",
        "Widest (width ÷ height)",
    )


# ── The dialog ─────────────────────────────────────────────────────────────


class _Started:
    """Workers started by the dialog, not run."""

    def __init__(self, monkeypatch) -> None:
        from neurowatch.dialogs import detection_tuning_dialog as module

        self.workers: list[Any] = []
        monkeypatch.setattr(module._ListWorker, "start", lambda worker: self.workers.append(worker))


def _dialog(qtbot, monkeypatch, camera_id: str | None = "cam-a", cameras=CAMERAS):
    from neurowatch.dialogs.detection_tuning_dialog import DetectionTuningDialog

    started = _Started(monkeypatch)
    requested: list[int] = []
    from neurowatch.widgets.event_list import EventImageLoader

    monkeypatch.setattr(
        EventImageLoader,
        "request",
        lambda _self, event_id, urgent=False: requested.append(event_id),
    )
    dialog = DetectionTuningDialog("unix:/tmp/tuning.sock", cameras, camera_id=camera_id)
    qtbot.addWidget(dialog)
    return dialog, started, requested


def _load(dialog, started, events: list[dict[str, Any]]) -> None:
    worker = started.workers[-1]
    dialog._on_loaded(worker._generation, {"events": events})


def _shown(dialog) -> list[int]:
    return [s.event.id for s in dialog.model.samples]


CAR_EVENTS = [
    _raw(1, 0.9, [0.1, 0.1, 0.3, 0.4]),
    _raw(2, 0.55, [0.5, 0.8, 0.02, 0.05]),
    _raw(3, 0.8, [0.2, 0.2, 0.2, 0.3]),
    _raw(4, 0.6, [0.52, 0.82, 0.03, 0.04]),
    _raw(5, 0.7, [0.0, 0.0, 0.4, 0.4], detail="Person"),
]


def test_the_dialog_reads_the_chosen_cameras_object_events(qtbot, monkeypatch):
    dialog, started, _requested = _dialog(qtbot, monkeypatch, camera_id="usb-1")
    assert dialog.property("nwThemed") is True
    assert [label for label, _field in dialog._limit_fields] == [
        tuning.CONFIDENCE_LABEL,
        tuning.SMALLEST_LABEL,
        tuning.LARGEST_LABEL,
        tuning.NARROWEST_LABEL,
        tuning.WIDEST_LABEL,
    ]
    assert dialog.camera.currentData() == "usb-1"
    worker = started.workers[-1]
    assert (worker._endpoint, worker._params) == (
        "unix:/tmp/tuning.sock",
        tuning.recent_params("usb-1"),
    )
    assert "Loading events" in dialog.status.text()
    _load(dialog, started, [{**e, "camera_id": "usb-1"} for e in CAR_EVENTS])
    assert [dialog.kind.itemText(i) for i in range(dialog.kind.count())] == [
        "Car (4)",
        "Person (1)",
    ]
    assert _shown(dialog) == [2, 4, 3, 1], "lowest score first to start with"
    assert "4 Car events since" in dialog.status.text()
    dialog.kind.setCurrentIndex(1)
    assert _shown(dialog) == [5]
    dialog.camera.setCurrentIndex(dialog.camera.findData("cam-a"))
    assert started.workers[-1]._params == tuning.recent_params("cam-a")


def test_a_reply_for_an_earlier_camera_is_ignored(qtbot, monkeypatch):
    dialog, started, _requested = _dialog(qtbot, monkeypatch)
    first = started.workers[-1]
    dialog.camera.setCurrentIndex(dialog.camera.findData("usb-1"))
    dialog._on_loaded(first._generation, {"events": CAR_EVENTS})
    assert dialog.model.samples == []


def test_sorting_and_previewing_limits_update_the_tiles(qtbot, monkeypatch):
    dialog, started, _requested = _dialog(qtbot, monkeypatch)
    _load(dialog, started, CAR_EVENTS)
    dialog.sort.setCurrentIndex(dialog.sort.findData("size_large"))
    assert _shown(dialog) == [1, 3, 4, 2]
    assert dialog.preview_label.text() == "Keeps all 4 events."
    assert not dialog.clear_limits.isEnabled()
    dialog.min_size.setValue(1.0)
    assert dialog.preview_label.text() == "Keeps 2 of 4 events and hides 2."
    assert dialog.model.limits == Limits(min_size=1.0)
    index = dialog.model.index(dialog.model.row_of(2))
    assert "hidden by Smallest (% of picture)" in index.data()
    dialog.min_score.setValue(85)
    assert dialog.preview_label.text() == "Keeps 1 of 4 events and hides 3."
    dialog.clear_limits.click()
    assert dialog.limits() == Limits()
    assert dialog.preview_label.text() == "Keeps all 4 events."


def test_marking_false_alarms_suggests_limits_that_can_be_previewed(qtbot, monkeypatch):
    from PySide6.QtWidgets import QLabel, QPushButton

    dialog, started, _requested = _dialog(qtbot, monkeypatch)
    _load(dialog, started, CAR_EVENTS)
    assert not dialog.mark.isEnabled()
    for event_id in (2, 4):
        dialog.tiles.setCurrentIndex(dialog.model.index(dialog.model.row_of(event_id)))
        assert "Score:" in dialog.detail.text() and "Box:" in dialog.detail.text()
        dialog.mark.click()
    assert dialog.model.marked == {2, 4}
    texts = [label.text() for label in dialog.suggestions.findChildren(QLabel)]
    assert any(t.startswith("Confidence (%): 70 hides them") for t in texts)
    assert any(t.startswith("Smallest (% of picture): 3 hides them") for t in texts)
    assert any(t.startswith("Ignore area:") for t in texts)
    buttons = {b.accessibleName(): b for b in dialog.suggestions.findChildren(QPushButton)}
    buttons["Preview Smallest (% of picture) 3"].click()
    assert dialog.limits() == Limits(min_size=3)
    assert dialog.preview_label.text() == (
        "Keeps 2 of 4 events and hides 2. Hides 2 of 2 marked false alarms and 0 other events."
    )
    # A refresh keeps the marks of events still listed; another kind drops them.
    _load(dialog, started, CAR_EVENTS)
    assert dialog.model.marked == {2, 4}
    dialog.kind.setCurrentIndex(1)
    assert dialog.model.marked == set()


def test_tiles_use_the_saved_event_pictures(qtbot, monkeypatch):
    dialog, started, requested = _dialog(qtbot, monkeypatch)
    dialog.resize(1100, 700)
    dialog.show()
    _load(dialog, started, CAR_EVENTS)
    qtbot.waitUntil(lambda: set(requested) == {1, 2, 3, 4})


def test_the_dialog_only_reads_events_and_their_saved_pictures(
    qtbot, monkeypatch, _no_event_image_network
):
    """Read-only: the helper lists events and loads saved pictures (privacy
    masks already applied), and calls nothing that changes settings."""
    from neurowatch.dialogs import detection_tuning_dialog as module
    from neurowatch.widgets import event_list

    calls: list[str] = []

    class Client:
        def __init__(self, *, endpoint):
            pass

        def call(self, method, params):
            calls.append(method)
            if method == "events.thumbnail":
                return {"available": False}
            return {"events": CAR_EVENTS}

    monkeypatch.setattr(module, "SyncIpcClient", Client)
    monkeypatch.setattr(event_list, "SyncIpcClient", Client)
    worker = module._ListWorker(None, tuning.recent_params("cam-a"), 3)
    replies: list[Any] = []
    worker.done.connect(lambda generation, result: replies.append((generation, result)))
    worker.run()
    assert replies == [(3, {"events": CAR_EVENTS})]
    picture = _no_event_image_network(None, 2, 0)  # the real picture worker
    picture.run()
    assert calls == ["events.list", "events.thumbnail"]
    source = Path(module.__file__).read_text(encoding="utf-8")
    assert set(re.findall(r'"((?:events|plugins|cameras?|plugin)\.[a-z_.]+)"', source)) == {
        "events.list"
    }


def test_opening_an_event_closes_the_dialog_with_it(qtbot, monkeypatch):
    dialog, started, _requested = _dialog(qtbot, monkeypatch)
    _load(dialog, started, CAR_EVENTS)
    assert not dialog.open_button.isEnabled()
    dialog.tiles.setCurrentIndex(dialog.model.index(dialog.model.row_of(3)))
    dialog.open_button.click()
    assert dialog.chosen_event is not None and dialog.chosen_event.id == 3
    assert dialog.result() == dialog.DialogCode.Accepted


def test_no_cameras_or_no_object_events_say_so(qtbot, monkeypatch):
    dialog, started, _requested = _dialog(qtbot, monkeypatch, camera_id=None, cameras=[])
    assert started.workers == []
    assert dialog.status.text() == "No cameras yet."
    dialog, started, _requested = _dialog(qtbot, monkeypatch)
    _load(dialog, started, [])
    assert not dialog.kind.isEnabled()
    assert "No object events for this camera yet" in dialog.status.text()
    dialog._on_loaded(started.workers[-1]._generation + 1, None)  # a stale reply
    dialog.reload()
    dialog._on_loaded(started.workers[-1]._generation, RuntimeError("offline"))
    assert dialog.status.text() == "Events could not be read: offline"


def test_a_cameras_plugin_settings_open_the_helper_and_play_the_chosen_event(qtbot, monkeypatch):
    from neurowatch.models.plugins import Manifest, PluginBinding, PluginServer
    from neurowatch.widgets import plugins_view

    listed = {"type": "array", "x-nw-widget": "nw:classes"}
    detect = Manifest(id="nw.detect", config_schema={"properties": {"classes": listed}})
    motion = Manifest(id="nw.motion", config_schema={"properties": {"areas": {"type": "array"}}})
    server = PluginServer("detect", "unix:/x.sock")
    view = plugins_view.PluginsView("unix:/tmp/tuning.sock", rpc=lambda *_: None)
    qtbot.addWidget(view)
    unbound = CameraConfig(id="cam-z", name="Yard", url="rtsp://x/z")
    view.set_cameras([*CAMERAS, unbound])
    view._snapshot = plugins_view.Snapshot(
        config=PluginsConfig(
            servers=[server],
            bindings=[PluginBinding("detect", "cam-a"), PluginBinding("detect", "usb-1")],
        ),
        status={},
        cameras=[],
    )
    for part in ("_fill_layer_boxes", "_fill_settings", "_refresh_status", "_load_output"):
        monkeypatch.setattr(view, part, lambda: None)
    view._selection = ("detect", "usb-1")

    # Only for a plugin that detects kinds of object.
    monkeypatch.setattr(view, "_manifest", lambda _server: motion)
    view._show_camera("detect", "usb-1")
    assert view.tune_button.isHidden()
    monkeypatch.setattr(view, "_manifest", lambda _server: detect)
    view._show_camera("detect", "usb-1")
    assert not view.tune_button.isHidden()
    assert view.tune_button.text() == "Tune Detection…"

    opened: list[Any] = []

    def run(dialog):
        opened.append(dialog)
        dialog.chosen_event = _event(7, cam="usb-1") if len(opened) == 1 else None
        return 1

    monkeypatch.setattr(plugins_view, "run_dialog", run)
    monkeypatch.setattr(
        "neurowatch.dialogs.detection_tuning_dialog._ListWorker.start", lambda _worker: None
    )
    played: list[Event] = []
    view.play_requested.connect(played.append)
    view.tune_button.click()
    view.tune_button.click()  # closed without choosing an event
    assert [e.id for e in played] == [7]
    camera = opened[0].camera
    assert camera.currentData() == "usb-1"
    assert [camera.itemData(i) for i in range(camera.count())] == ["cam-a", "usb-1"]


def test_the_events_tab_has_no_tuning_button(qtbot):
    from PySide6.QtWidgets import QPushButton

    from neurowatch.widgets.events_view import EventsView

    view = EventsView("unix:/tmp/tuning.sock", CAMERAS)
    qtbot.addWidget(view)
    assert not [b for b in view.findChildren(QPushButton) if "Tune" in b.text()]


@pytest.mark.parametrize(
    ("note", "drawn"),
    [
        # Cropped to the right half: the box is where the object is in the crop.
        (PictureNote(region=(0.5, 0.0, 0.5, 1.0)), (0.5, 0.2, 0.4, 0.4)),
        # Drawn in the picture already: not a second time.
        (PictureNote(boxed=True), None),
        # An older recorder's picture: the whole camera picture.
        (None, (0.75, 0.2, 0.2, 0.4)),
    ],
)
def test_a_tiles_box_fits_a_cropped_or_already_boxed_picture(qtbot, monkeypatch, note, drawn):
    dialog, started, _requested = _dialog(qtbot, monkeypatch)
    _load(dialog, started, [_raw(1, 0.8, [0.75, 0.2, 0.2, 0.4])])
    picture = QPixmap(640, 360)
    picture.fill(Qt.GlobalColor.black)
    monkeypatch.setattr(dialog._images, "thumbnail", lambda *_a, **_k: picture)
    monkeypatch.setattr(dialog._images, "note", lambda _id: note)
    boxes: list[QRectF] = []

    class Painter(QPainter):
        def drawRect(self, rect):  # noqa: N802
            boxes.append(QRectF(rect))

    option = QStyleOptionViewItem()
    option.rect = QRect(0, 0, TILE.width(), TILE.height())
    canvas = QPixmap(TILE)
    painter = Painter(canvas)
    dialog.delegate.paint(painter, option, dialog.model.index(0))
    painter.end()
    if drawn is None:
        assert boxes == []
        return
    frame = QRectF(8, 8, PICTURE.width(), PICTURE.height())
    scale = min(frame.width() / 640, frame.height() / 360)
    shown = QRectF(0, 0, 640 * scale, 360 * scale)
    shown.moveCenter(frame.center())
    (box,) = boxes
    assert (
        (box.left() - shown.left()) / shown.width(),
        (box.top() - shown.top()) / shown.height(),
        box.width() / shown.width(),
        box.height() / shown.height(),
    ) == pytest.approx(drawn)
