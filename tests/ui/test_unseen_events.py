"""The Events tab's orange count: what is new since the tab was last open,
restarts of the app included."""

from __future__ import annotations

import time

import pytest
from tests.ui.test_alarm_view_window import make_win  # noqa: F401  (the main window's fixture)

from neurowatch.models.events import Event
from neurowatch.models.unseen_events import SAVE_EVERY_MS, UnseenEvents
from neurowatch.service.paths import state_dir

T = 1_000_000


def _raw(id_: int, start_ms: int, kind: str = "motion", **extra: object) -> dict:
    return {"id": id_, "kind": kind, "camera_id": "cam-1", "start_ms": start_ms, **extra}


def _event(id_: int, start_ms: int, kind: str = "motion", **extra: object) -> Event:
    event = Event.from_dict(_raw(id_, start_ms, kind, **extra))
    assert event is not None
    return event


def _at(ms: int) -> UnseenEvents:
    return UnseenEvents(lambda: ms)


def test_events_from_before_a_restart_are_new_and_seen_ones_are_not() -> None:
    _at(T).seen()
    after = _at(T + 500)  # the app starts again
    after.restore(
        [
            _event(1, T - 10),
            _event(2, T + 10),
            _event(3, T + 20, acknowledged=True),
            _event(4, T + 30, detection=True),
        ]
    )
    assert after.count == 2, "2 and 4: after the tab was last open, and not reviewed"
    assert _at(T + 600).count == 0
    after.seen()
    assert after.count == 0


def test_an_event_reported_twice_counts_once() -> None:
    unseen = _at(T)
    event = _event(7, T + 5)
    unseen.started(event)
    unseen.restore([event])  # the recorder restarted: the list is read again
    assert unseen.count == 1


def test_recorder_problems_count_and_its_own_start_does_not() -> None:
    unseen = _at(T)
    unseen.started(_event(1, T, "camera_offline"))
    unseen.started(_event(2, T, "backend_started"))
    assert unseen.count == 1


@pytest.mark.parametrize("text", [None, "", "{", "[]", '{"seen_ms": "x"}', '{"seen_ms": true}'])
def test_a_missing_or_damaged_file_starts_at_zero(text: str | None) -> None:
    if text is not None:
        (state_dir() / "events-seen.json").write_text(text)
    unseen = _at(T)
    unseen.restore([_event(1, T - 10)])
    assert unseen.count == 0
    again = _at(T + 100)  # that first start is remembered, tab opened or not
    again.restore([_event(2, T + 10)])
    assert again.count == 1


def test_a_moment_in_the_future_does_not_hide_new_events() -> None:
    _at(T * 5).seen()
    unseen = _at(T)
    unseen.restore([_event(1, T + 10)])
    assert unseen.count == 1


def test_a_folder_that_cannot_be_written_is_only_logged(monkeypatch) -> None:
    def refuse(*_a: object, **_k: object) -> None:
        raise PermissionError("read-only")

    monkeypatch.setattr("pathlib.Path.write_text", refuse)
    unseen = _at(T)
    unseen.started(_event(1, T))
    assert unseen.count == 1
    unseen.seen()
    assert unseen.count == 0


def test_events_arriving_while_the_tab_is_open_do_not_write_each_time(monkeypatch) -> None:
    now = [T]
    unseen = UnseenEvents(lambda: now[0])
    saves: list[int] = []
    monkeypatch.setattr(unseen, "save", lambda: saves.append(now[0]))
    for _ in range(50):
        now[0] += 1000
        unseen.seen(save=False)
    assert saves == []
    now[0] = T + SAVE_EVERY_MS
    unseen.seen(save=False)
    assert saves == [T + SAVE_EVERY_MS]


def test_the_window_shows_overnight_events_after_a_restart(make_win) -> None:  # noqa: F811
    now = int(time.time() * 1000)
    first = make_win()
    badge = first._title_bar._tab_btns["events"]
    first._on_event_notices([{"phase": "start", "event": _raw(1, now + 1)}])
    assert badge.badge_text() == "1"
    first._title_bar.show_tab("events")
    assert badge.badge_text() == ""
    first._on_event_notices([{"phase": "start", "event": _raw(2, now + 2)}])
    assert badge.badge_text() == "", "the user is looking at it"
    first._title_bar.show_tab("live")
    first.close()

    later = int(time.time() * 1000) + 60_000
    second = make_win()
    second._on_pending_events([_raw(1, now - 5), _raw(3, later), _raw(4, later + 1)])
    badge = second._title_bar._tab_btns["events"]
    assert badge.badge_text() == "2"
    second._title_bar.show_tab("events")
    second._on_pending_events([_raw(3, later), _raw(4, later + 1)])
    assert badge.badge_text() == "", "a reconnect while the tab is open brings nothing back"


def test_closing_the_app_on_the_events_tab_counts_as_seen(make_win) -> None:  # noqa: F811
    window = make_win()
    window._title_bar.show_tab("events")
    window._unseen_events._now_ms = lambda: T  # the moment it closes
    window.close()
    unseen = _at(T + 1)
    unseen.restore([_event(1, T - 1), _event(2, T + 1)])
    assert unseen.count == 1
