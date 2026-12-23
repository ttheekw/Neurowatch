"""Review items: a camera's events that happen together read as one item in
the Events tab, with all their labels, one clip and one picture, while each
stored event stays listable and filterable on its own."""

from __future__ import annotations

import re
from pathlib import Path
from typing import Any

from neurowatch.models.camera import CameraConfig
from neurowatch.models.event_clips import event_clip
from neurowatch.models.event_groups import (
    JOIN_GAP_MS,
    MAX_SPAN_MS,
    ReviewItem,
    group_events,
    item_of,
)
from neurowatch.models.events import Event

ROOT = Path(__file__).resolve().parents[2]
T0 = 1_800_000_000_000
DETECT = {"id": "nw.detect", "name": "NeuroWatch Detect"}
CAMERAS = [
    CameraConfig(id="cam-a", name="Driveway", url="rtsp://x/a"),
    CameraConfig(id="cam-b", name="Yard", url="rtsp://x/b"),
]


def _raw(
    id_: int,
    start_s: float,
    end_s: float | None,
    *,
    kind: str = "object",
    label: str | None = None,
    cam: str | None = "cam-a",
    **extra: Any,
) -> dict[str, Any]:
    raw: dict[str, Any] = {
        "id": id_,
        "kind": kind,
        "camera_id": cam,
        "start_ms": T0 + int(start_s * 1000),
        "end_ms": None if end_s is None else T0 + int(end_s * 1000),
        "source": "plugin" if kind == "object" else "onvif",
        **extra,
    }
    if kind == "object":
        raw.update(detail=label or "Person", topic=DETECT["id"], plugin=DETECT)
    return raw


def _event(*args: Any, **kwargs: Any) -> Event:
    event = Event.from_dict(_raw(*args, **kwargs))
    assert event is not None
    return event


def _scene_raw() -> list[dict[str, Any]]:
    """Two people and a car on the driveway with its motion; the yard at the
    same time; a camera problem; and the driveway again much later."""
    return [
        _raw(1, 0, 20, kind="motion"),
        _raw(2, 1, 12, label="Person"),
        _raw(3, 2, 9, label="Person", thumbnail="saved"),
        _raw(4, 5, 25, label="Car", thumbnail="saved"),
        # Starts 10 s after the last end (25 s): close enough to join.
        _raw(5, 35, 40, kind="line_crossing"),
        _raw(6, 3, 8, label="Dog", cam="cam-b"),
        _raw(7, 4, 30, kind="camera_offline", source="system"),
        # 40 s + the gap + 1 s: an item of its own.
        _raw(8, 40 + JOIN_GAP_MS / 1000 + 1, None, kind="motion"),
    ]


def _scene() -> list[Event]:
    return [event for raw in _scene_raw() if (event := Event.from_dict(raw)) is not None]


# ── Grouping ───────────────────────────────────────────────────────────────


def test_overlapping_and_close_events_of_a_camera_are_one_item_with_every_label():
    rows = group_events(_scene())
    # Newest first, an item by its first start.
    assert [type(row).__name__ for row in rows] == [
        "Event",
        "Event",
        "Event",
        "ReviewItem",
    ]
    later, offline, yard, item = rows
    assert isinstance(item, ReviewItem)
    assert item.member_ids == (1, 2, 3, 4, 5)
    assert item.labels == ("Motion", "Person", "Car", "Line crossed")
    assert item.describe("Driveway") == "Motion, Person, Car, Line crossed"
    assert item.label == "5 events"
    # The item spans its members: first start to last end.
    assert (item.start_ms, item.end_ms) == (T0, T0 + 40_000)
    # Its picture is the first object that has one.
    assert item.id == 3 and item.has_image and item.kind == "object"
    # Distant events, other cameras and other kinds are not joined.
    assert (later.id, offline.id, yard.id) == (8, 7, 6)
    assert item_of(rows, 4) is item and item_of(rows, 6) is yard


def test_an_ongoing_event_keeps_its_item_open_until_its_longest_span():
    parked = _event(1, 0, None, label="Car")
    rows = group_events(
        [
            parked,
            _event(2, MAX_SPAN_MS / 1000, MAX_SPAN_MS / 1000 + 5, label="Person"),
            _event(3, MAX_SPAN_MS / 1000 + 1, MAX_SPAN_MS / 1000 + 9, label="Person"),
        ]
    )
    assert [row.id for row in rows] == [3, 1]
    item = rows[1]
    assert isinstance(item, ReviewItem) and item.member_ids == (1, 2)
    assert item.going_on, "a member going on keeps the item going on"


def test_seen_and_detection_follow_every_member():
    item = ReviewItem.of(
        [
            _event(1, 0, 5, acknowledged=True, detection=True),
            _event(2, 1, 5, label="Car", detection=True),
        ]
    )
    assert not item.acknowledged and item.unseen_ids == [2]
    assert item.detection
    assert ReviewItem.of([_event(3, 0, 5, acknowledged=True)]).acknowledged


def test_the_rule_and_its_numbers_are_the_recorders():
    review = (ROOT / "crates/nw-backend/src/events/review.rs").read_text()
    assert "pub const MAX_SPAN_MS: i64 = 5 * 60 * 1000;" in review
    assert "DEFAULT_POST_ROLL_S as i64 * 1000" in review
    ticket = (ROOT / "crates/nw-backup-protocol/src/ticket.rs").read_text()
    post_roll = re.search(r"pub const DEFAULT_POST_ROLL_S: u32 = (\d+);", ticket)
    assert post_roll and int(post_roll.group(1)) * 1000 == JOIN_GAP_MS
    assert MAX_SPAN_MS == 5 * 60 * 1000


def test_one_clip_covers_the_whole_item_with_the_usual_padding():
    item = group_events(_scene())[-1]
    clip = event_clip(item, now_ms=T0 + 600_000, pre_sec=10, post_sec=15)
    assert clip is not None
    assert clip.bounds == (T0 - 10_000, T0 + 40_000 + 15_000)


# ── The Events tab ─────────────────────────────────────────────────────────


def _view(qtbot):
    from neurowatch.widgets.events_view import EventsView

    view = EventsView(None, CAMERAS)
    qtbot.addWidget(view)
    view.show()
    return view


def _rows(view) -> list[Event]:
    return view._list.events_model.events


def test_the_events_tab_shows_review_items_by_default_and_each_event_on_request(qtbot):
    view = _view(qtbot)
    assert view.grouped
    view._on_loaded({"events": _scene_raw()})
    assert [row.id for row in _rows(view)] == [8, 7, 6, 3]
    assert view._count.text() == "4 items · 8 events · 1 ongoing"
    model = view._list.events_model
    item = _rows(view)[3]
    assert model.describe(item).startswith("Motion, Person, Car, Line crossed · Driveway")
    view._list.select_event(item.id)
    details = view._preview.details_text()
    assert details.startswith("Motion, Person, Car, Line crossed · Driveway")
    assert "Person (NeuroWatch Detect)" in details and "Line crossed" in details
    assert view._preview._chip._text == "5 events"
    # Each event on its own: every stored event, the selection kept.
    view.set_grouped(False)
    assert [row.id for row in _rows(view)] == [8, 5, 4, 7, 6, 3, 2, 1]
    assert view._count.text() == "8 events · 1 ongoing"
    assert view._selected() is not None and view._selected().id == 3
    view.set_grouped(True)
    assert isinstance(view._selected(), ReviewItem)


def test_individual_events_stay_filterable_while_grouped(qtbot):
    view = _view(qtbot)
    # Only the plugin's events: the item holds just those.
    view._sources_known = True
    view._kind_filter.blockSignals(True)
    view._kind_filter.addItem("NeuroWatch Detect", ("plugin:nw.detect",))
    view._kind_filter.setCurrentIndex(view._kind_filter.count() - 1)
    view._kind_filter.blockSignals(False)
    assert view._filter_params()["choices"] == ["plugin:nw.detect"]
    view._on_loaded({"events": _scene_raw()})
    yard, item = _rows(view)
    assert isinstance(item, ReviewItem) and item.member_ids == (2, 3, 4)
    assert item.labels == ("Person", "Car")
    assert yard.id == 6
    # A camera filter: one camera's events only.
    for combo, index in (
        (view._kind_filter, 0),
        (view._camera_filter, view._camera_filter.findData("cam-b")),
    ):
        combo.blockSignals(True)
        combo.setCurrentIndex(index)
        combo.blockSignals(False)
    view._on_loaded({"events": _scene_raw()})
    assert [row.id for row in _rows(view)] == [6]


def test_playing_exporting_and_marking_seen_take_the_whole_item(qtbot, monkeypatch):
    from neurowatch.widgets import events_view

    started = []
    monkeypatch.setattr(events_view._CallWorker, "start", lambda worker: started.append(worker))
    view = _view(qtbot)
    view._on_loaded({"events": _scene_raw()})
    item = _rows(view)[3]
    view._list.select_event(item.id)
    played, exported = [], []
    view.play_requested.connect(lambda cam, ts: played.append((cam, ts)))
    view.export_requested.connect(exported.append)
    view._preview._play.click()
    view._preview._export.click()
    assert played == [("cam-a", T0 - events_view.PLAY_LEAD_MS)]
    assert exported == [item]
    assert (exported[0].start_ms, exported[0].end_ms) == (T0, T0 + 40_000)
    assert "one clip" in view._preview._export.toolTip()
    assert view._preview._ack.isVisible()
    view._preview._ack.click()
    acknowledged = [w._params for w in started if w._method == "events.acknowledge"]
    assert acknowledged == [{"ids": [1, 2, 3, 4, 5]}]


def test_a_new_event_joins_its_item_live_without_redrawing_the_list(qtbot):
    view = _view(qtbot)
    view._on_loaded({"events": [_raw(1, 0, None, kind="motion")]})
    model = view._list.events_model
    resets: list[bool] = []
    model.modelReset.connect(lambda: resets.append(True))
    view._list.select_event(1)
    person = _raw(2, 2, None, label="Person", thumbnail="saved")
    view.add_notices([{"seq": 2, "phase": "start", "event": person}])
    (row,) = _rows(view)
    assert isinstance(row, ReviewItem) and row.member_ids == (1, 2)
    # The person's picture is the item's now; the selection follows it.
    assert row.id == 2 and view._selected() is not None and view._selected().id == 2
    assert view._preview.current_event == row
    # Ended, and a car well past the gap: a second item.
    view.add_notices(
        [
            {"seq": 3, "phase": "end", "event": {**_raw(1, 0, 4, kind="motion")}},
            {"seq": 4, "phase": "end", "event": {**person, "end_ms": T0 + 6000}},
            {"seq": 5, "phase": "start", "event": _raw(9, 6 + 16, None, label="Car")},
        ]
    )
    assert [r.id for r in _rows(view)] == [9, 2]
    assert _rows(view)[1].end_ms == T0 + 6000
    assert view._count.text() == "2 items · 3 events · 1 ongoing"
    assert not resets


def test_highest_score_first_lists_each_event(qtbot):
    view = _view(qtbot)
    view._on_sources(
        {
            "groups": [{"id": "camera", "label": "On the camera"}],
            "kinds": [{"kind": "motion", "label": "Motion", "group": "camera"}],
            "cameras": {},
            "list_filters": ["sort"],
        }
    )
    events = [_raw(1, 0, 5, score=0.6), _raw(2, 1, 6, label="Car", score=0.9)]
    view._on_loaded({"events": events})
    assert [type(row) for row in _rows(view)] == [ReviewItem]
    view._sort_filter.setCurrentIndex(view._sort_filter.findData("score"))
    view.stop()
    view._on_loaded({"events": events})
    # An item has no score of its own: by score, each event has its row.
    assert not view.grouped and not view._grouping.isEnabled()
    assert [row.id for row in _rows(view)] == [2, 1]
    view.add_notices([{"event": _raw(3, 2, 7, label="Dog", score=0.7)}])
    assert [row.id for row in _rows(view)] == [2, 3, 1]
    view._sort_filter.setCurrentIndex(view._sort_filter.findData("time"))
    view.stop()
    view._on_loaded({"events": events})
    assert view._grouping.isEnabled() and [type(row) for row in _rows(view)] == [ReviewItem]


def test_an_item_and_its_cover_event_play_their_own_clips(qtbot):
    view = _view(qtbot)
    view._player._clock = lambda: T0 + 600_000
    raws = [_raw(1, 0, 40, kind="motion"), _raw(2, 10, 20, thumbnail="2.jpg")]
    view._on_loaded({"events": raws})
    view._list.select_event(2)
    player = view._player
    item_clip = player.length_text()
    assert isinstance(player._event, ReviewItem) and item_clip
    # The item goes by event 2's id; on its own, that event's clip is shorter.
    view.set_grouped(False)
    assert view._list.selected_event().id == 2
    assert not isinstance(player._event, ReviewItem)
    assert player._event.start_ms == T0 + 10_000 and player.length_text() != item_clip
    view.set_grouped(True)
    assert isinstance(player._event, ReviewItem) and player.length_text() == item_clip
