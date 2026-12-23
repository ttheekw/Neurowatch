"""The Events tab's filters by detected object, zone, lowest score and time of
day, and its order by score (``events.list``'s ``objects``, ``zones``,
``min_score``, ``time_from``/``time_to`` and ``sort``)."""

from __future__ import annotations

import datetime as dt
from typing import Any

from PySide6.QtCore import QTime

from neurowatch.models.camera import CameraConfig
from neurowatch.models.event_sources import EventSources, Zone
from neurowatch.models.events import (
    Event,
    in_time_of_day,
    matches_list_filters,
    percent_text,
    score_key,
)
from neurowatch.utils import recorder_time

CAMERAS = [
    CameraConfig(
        id="cam-a",
        name="Gate",
        url="rtsp://x/a",
        motion={"zones": [{"id": "drive", "name": "Driveway", "points": []}]},
    ),
    CameraConfig(id="cam-b", name="Yard", url="rtsp://x/b"),
]

SOURCES: dict[str, Any] = {
    "groups": [{"id": "camera", "label": "On the camera"}],
    "kinds": [{"kind": "motion", "label": "Motion", "group": "camera"}],
    "cameras": {
        "cam-a": {
            "onvif": ["motion"],
            "plugins": [],
            "objects": ["Car", "Person", "car", 7, ""],
            "zones": [{"id": "drive", "name": "Driveway"}, {"id": "gone"}, {"name": "x"}],
        },
        "cam-b": {"onvif": [], "plugins": [], "objects": ["Dog"], "zones": [{"id": "lawn"}]},
    },
    "list_filters": ["objects", "zones", "min_score", "time_of_day", "sort", "later"],
}


def _event(id_: int, **extra: Any) -> dict:
    return {"id": id_, "kind": "motion", "camera_id": "cam-a", "start_ms": id_ * 1000, **extra}


def _parsed(raw: dict) -> Event:
    event = Event.from_dict(raw)
    assert event is not None
    return event


def _view(qtbot):
    from neurowatch.widgets.events_view import EventsView

    view = EventsView(None, CAMERAS)
    qtbot.addWidget(view)
    view.show()
    view.set_grouped(False)  # what the filters do to each event
    return view


def _ids(view) -> list[int]:
    return [event.id for event in view._list.events_model.events]


def _choose(combo, data: object) -> None:
    index = combo.findData(data)
    assert index >= 0, data
    combo.setCurrentIndex(index)


# ── Model ──────────────────────────────────────────────────────────────────


def test_sources_name_each_cameras_objects_zones_and_the_filters_the_recorder_has():
    sources = EventSources.parse(SOURCES)
    assert sources is not None
    assert sources.list_filters == {"objects", "zones", "min_score", "time_of_day", "sort"}
    assert sources.cameras["cam-a"].objects == ("Car", "Person", "car")
    assert sources.cameras["cam-a"].zones == (Zone("drive", "Driveway"), Zone("gone"))
    # Each name once whatever its case, alphabetically; one camera or all.
    assert sources.objects_on([]) == ["Car", "Dog", "Person"]
    assert sources.objects_on(["cam-b"]) == ["Dog"]
    assert [(c, z.id) for c, z in sources.zones_on([])] == [
        ("cam-a", "drive"),
        ("cam-a", "gone"),
        ("cam-b", "lawn"),
    ]
    # An older recorder: none of the newer filters.
    older = EventSources.parse({**SOURCES, "list_filters": None})
    assert older is not None and older.list_filters == frozenset()
    assert EventSources.fallback().list_filters == frozenset()


def test_events_match_objects_zones_a_lowest_score_and_a_time_of_day():
    car = _parsed(_event(1, kind="object", detail="Car", score=0.7, zones=["drive"]))
    older = _parsed(_event(2, kind="person"))  # read as the object "Person"
    motion = _parsed(_event(3, score=0.2))
    assert matches_list_filters(car, objects=["car"])
    assert matches_list_filters(older, objects=["Person"])
    assert not matches_list_filters(motion, objects=["Car"])
    assert matches_list_filters(car, zones=["lawn", "drive"])
    assert not matches_list_filters(motion, zones=["drive"])
    # 0.7 as stored (a 32-bit number) is at least 0.7.
    stored = _parsed(_event(4, score=0.699999988079071))
    assert matches_list_filters(stored, min_score=0.7)
    below = _parsed(_event(5, score=0.6999999))
    assert not matches_list_filters(below, min_score=0.7)
    assert not matches_list_filters(motion, min_score=0.5)
    assert not matches_list_filters(older, min_score=0.0), "no score: left out"
    assert matches_list_filters(car)
    assert percent_text(0.875) == "87.5%" and percent_text(0.9) == "90%"


def test_old_and_invalid_event_metadata_and_full_local_zone_lists():
    assert _parsed(_event(1)).score is None
    for score in (None, float("nan"), float("inf"), -0.1, 1.1):
        event = _parsed(_event(1, score=score, zones=None))
        assert event.score is None and event.zones == ()
        assert not matches_list_filters(event, min_score=0)
    zones = [str(index) for index in range(12)]
    event = _parsed(_event(1, score=0, zones=zones))
    assert matches_list_filters(event, zones=[zones[-1]], min_score=0)


def test_a_time_of_day_is_read_on_the_recorders_clock_and_may_wrap():
    recorder_time.set_effective(recorder_time.EffectiveZone(name="Asia/Tokyo", source="setting"))
    tokyo = dt.timezone(dt.timedelta(hours=9))

    def at(hour: int, minute: int) -> int:
        return int(dt.datetime(2026, 12, 22, hour, minute, 30, tzinfo=tokyo).timestamp() * 1000)

    assert in_time_of_day(at(8, 0), (480, 1079))
    assert in_time_of_day(at(17, 59), (480, 1079)), "to the end of the last minute"
    assert not in_time_of_day(at(18, 0), (480, 1079))
    assert in_time_of_day(at(23, 10), (1320, 360)) and in_time_of_day(at(5, 0), (1320, 360))
    assert not in_time_of_day(at(12, 0), (1320, 360))


def test_score_order_puts_the_highest_first_and_unscored_last():
    events = [
        _parsed(_event(1, score=0.3)),
        _parsed(_event(2)),
        _parsed(_event(3, score=0.9)),
        _parsed(_event(4, score=0.3)),
    ]
    assert [e.id for e in sorted(events, key=score_key, reverse=True)] == [3, 4, 1, 2]


# ── The Events tab ─────────────────────────────────────────────────────────


def test_the_newer_filters_show_only_for_a_recorder_that_has_them(qtbot):
    view = _view(qtbot)
    fields = (
        view._object_filter,
        view._zone_filter,
        view._score_filter,
        view._hours_filter,
        view._sort_filter,
    )
    assert not any(field.isVisible() for field in fields)
    view._on_sources({**SOURCES, "list_filters": []})
    assert not any(field.isVisible() for field in fields)
    assert set(view._filter_params()) == {"limit"}
    view._on_sources(SOURCES)
    assert all(field.isVisible() for field in fields)
    objects = [view._object_filter.itemText(i) for i in range(view._object_filter.count())]
    assert objects == ["Any object", "Car", "Dog", "Person"]
    zones = [view._zone_filter.itemText(i) for i in range(view._zone_filter.count())]
    assert zones == ["Any zone", "Driveway · Gate", "Zone gone · Gate", "Zone lawn · Yard"]
    # One camera: its own objects and zones.
    _choose(view._camera_filter, "cam-b")
    assert [view._zone_filter.itemText(i) for i in range(view._zone_filter.count())] == [
        "Any zone",
        "Zone lawn",
    ]
    assert view._object_filter.count() == 2
    view.stop()


def test_chosen_filters_are_sent_to_the_recorder_and_cleared_together(qtbot):
    view = _view(qtbot)
    view._on_sources(SOURCES)
    _choose(view._object_filter, "Car")
    _choose(view._zone_filter, "drive")
    view._score_filter.setValue(75)
    _choose(view._hours_filter, "between")
    view._from_time.setTime(QTime(22, 0))
    view._to_time.setTime(QTime(6, 30))
    _choose(view._sort_filter, "score")
    params = view._filter_params()
    assert params["objects"] == ["Car"]
    assert params["zones"] == ["drive"]
    assert params["min_score"] == 0.75
    assert (params["time_from"], params["time_to"]) == ("22:00", "06:30")
    assert params["sort"] == "score"
    assert view._hours_range.isVisible()
    assert "past midnight" in view._hours_note.text()
    assert view._has_filters()
    view._clear_filters()
    assert set(view._filter_params()) == {"limit"}
    assert not view._has_filters() and not view._hours_range.isVisible()
    # The order alone filters nothing out.
    _choose(view._sort_filter, "score")
    assert not view._has_filters()
    view.stop()


def test_new_events_are_kept_to_the_filters(qtbot):
    view = _view(qtbot)
    view._on_sources(SOURCES)
    _choose(view._object_filter, "Car")
    view._score_filter.setValue(50)
    view.stop()
    view._on_loaded({"events": [_event(1, kind="object", detail="Car", score=0.8)]})
    view.add_notices(
        [
            {"event": _event(2, kind="object", detail="Car", score=0.9)},
            {"event": _event(3, kind="object", detail="Car", score=0.4)},
            {"event": _event(4, kind="object", detail="Person", score=0.9)},
        ]
    )
    assert _ids(view) == [2, 1]
    # A change that leaves the filters drops the event.
    view.add_notices([{"event": _event(2, kind="object", detail="Car", score=0.3)}])
    assert _ids(view) == [1]


def test_by_score_the_list_pages_on_and_new_events_find_their_place(qtbot):
    from neurowatch.widgets.events_view import PAGE_SIZE

    view = _view(qtbot)
    view._on_sources(SOURCES)
    _choose(view._sort_filter, "score")
    view.stop()
    page = [_event(i, score=0.5) for i in range(PAGE_SIZE, 2, -1)]
    view._on_loaded({"events": [_event(1, score=0.9), *page, _event(2)]})
    model = view._list.events_model
    assert model.by_score
    assert _ids(view)[:3] == [1, PAGE_SIZE, PAGE_SIZE - 1] and _ids(view)[-1] == 2
    # No day headings: one row per event.
    assert model.rowCount() == len(view._events)
    assert view._older_btn.text() == "Load More"
    calls = []
    view._load = lambda params, append: calls.append(params)
    view._load_older()
    assert calls[0]["sort"] == "score"
    assert (calls[0]["before_ms"], calls[0]["before_id"], calls[0]["before_score"]) == (
        2000,
        2,
        None,
    )
    # A new event and a changed score each go where their score puts them.
    view.add_notices([{"event": _event(PAGE_SIZE + 5, score=0.7)}])
    assert _ids(view)[:2] == [1, PAGE_SIZE + 5]
    view.add_notices([{"event": _event(PAGE_SIZE, score=0.95)}])
    assert _ids(view)[:3] == [PAGE_SIZE, 1, PAGE_SIZE + 5]
    assert [e.id for e in view._events][:3] == [PAGE_SIZE, 1, PAGE_SIZE + 5]
    # Back to newest first: day headings again.
    _choose(view._sort_filter, "time")
    view.stop()
    view._on_loaded({"events": [_event(2), _event(1, score=0.9)]})
    assert not model.by_score and model.rowCount() == 3
    assert view._older_btn.text() == "Load Older"


def test_score_rows_say_their_day_and_score(qtbot):
    from neurowatch.widgets.event_list import EventListModel

    model = EventListModel()
    model.by_score = True
    model.set_events([_parsed(_event(1, score=0.2)), _parsed(_event(2, score=0.8))])
    assert [model.event_at(row).id for row in range(model.rowCount())] == [2, 1]
    model.upsert(_parsed(_event(3, score=0.5)))
    assert [model.event_at(row).id for row in range(model.rowCount())] == [2, 3, 1]
    model.upsert(_parsed(_event(1, score=0.99)))
    assert [model.event_at(row).id for row in range(model.rowCount())] == [1, 2, 3]


def test_an_event_that_moves_by_score_gets_its_new_picture(qtbot, monkeypatch):
    from neurowatch.widgets.event_list import EventImageLoader

    refreshed: list[int] = []
    monkeypatch.setattr(
        EventImageLoader, "refresh", lambda self, event_id: refreshed.append(event_id)
    )
    view = _view(qtbot)
    view._on_sources(SOURCES)
    _choose(view._sort_filter, "score")
    view.stop()
    box = {"thumbnail": "1.jpg", "bbox": [0.1, 0.1, 0.2, 0.2]}
    view._on_loaded(
        {"events": [_event(2, score=0.8), _event(1, score=0.5, **box)], "boot": "b", "seq": 1}
    )
    assert [event.id for event in view._events] == [2, 1]
    # A better-scored picture: the event moves up, and its picture is asked for again.
    better = _event(1, score=0.9, **{**box, "bbox": [0.3, 0.3, 0.2, 0.2]})
    view.add_notices([{"seq": 2, "type": "update", "event": better}])
    assert [event.id for event in view._events] == [1, 2]
    assert refreshed == [1]
    # The same score with another box: it stays in place, with a new picture.
    view.add_notices(
        [{"seq": 3, "type": "update", "event": {**better, "bbox": [0.5, 0.5, 0.2, 0.2]}}]
    )
    assert [event.id for event in view._events] == [1, 2]
    assert refreshed == [1, 1]
