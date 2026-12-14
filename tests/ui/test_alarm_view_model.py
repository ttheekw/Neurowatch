"""The alarm view's state machine (``models.alarm_view``), without Qt."""

from __future__ import annotations

from neurowatch.models.alarm_view import (
    DEFAULT_ALARM_KINDS,
    HOLD_S,
    MAX_START_AGE_MS,
    AlarmViewSettings,
    AlarmViewState,
    Restore,
    Show,
)
from neurowatch.models.events import Event

NOW_MS = 1_800_000_000_000


def _event(
    event_id: int,
    camera: str | None = "cam-1",
    kind: str = "intrusion",
    *,
    start_ms: int = NOW_MS,
    detection: bool = False,
) -> Event:
    return Event(
        id=event_id,
        kind=kind,
        camera_id=camera,
        start_ms=start_ms,
        end_ms=None,
        detection=detection,
    )


def _armed() -> AlarmViewState:
    state = AlarmViewState(AlarmViewSettings(enabled=True))
    state.arm([], 0.0)
    return state


def test_settings_defaults_and_round_trip() -> None:
    assert AlarmViewSettings() == AlarmViewSettings(False, DEFAULT_ALARM_KINDS)
    assert "motion" not in DEFAULT_ALARM_KINDS
    settings = AlarmViewSettings(enabled=True, kinds=frozenset({"motion", "tamper"}))
    data = settings.to_dict()
    assert data == {"enabled": True, "kinds": ["tamper", "motion"]}
    assert AlarmViewSettings.from_dict(data) == settings


def test_settings_from_dict_is_lenient() -> None:
    assert AlarmViewSettings.from_dict(None) == AlarmViewSettings()
    assert AlarmViewSettings.from_dict({"enabled": "yes"}).enabled is False
    assert AlarmViewSettings.from_dict({"enabled": True}).kinds == DEFAULT_ALARM_KINDS
    odd = AlarmViewSettings.from_dict({"enabled": True, "kinds": ["tamper", "laser", 3]})
    assert odd.kinds == frozenset({"tamper"})
    assert AlarmViewSettings.from_dict({"kinds": []}).kinds == frozenset()


def test_nothing_triggers_before_the_feed_connects() -> None:
    state = AlarmViewState(AlarmViewSettings(enabled=True))
    assert state.on_event("start", _event(1), "main", 0.0, NOW_MS) == []
    assert state.showing is None


def test_switched_off_never_triggers() -> None:
    state = AlarmViewState()
    state.arm([], 0.0)
    assert state.on_event("start", _event(1), "main", 0.0, NOW_MS) == []


def test_a_chosen_kind_shows_the_camera() -> None:
    state = _armed()
    assert state.on_event("start", _event(1), "main", 0.0, NOW_MS) == [Show("main", "cam-1")]
    assert state.showing == ("main", "cam-1")
    assert state.phase == "active"


def test_unchosen_kind_detection_no_camera_or_holder_never_trigger() -> None:
    state = _armed()
    assert state.on_event("start", _event(1, kind="motion"), "main", 0.0, NOW_MS) == []
    assert state.on_event("start", _event(2, detection=True), "main", 0.0, NOW_MS) == []
    assert state.on_event("start", _event(3, camera=None), "main", 0.0, NOW_MS) == []
    assert state.on_event("start", _event(4), None, 0.0, NOW_MS) == []
    assert state.showing is None


def test_events_open_at_connect_and_stale_starts_never_trigger() -> None:
    state = AlarmViewState(AlarmViewSettings(enabled=True))
    state.arm([7], 0.0)
    assert state.on_event("start", _event(7), "main", 0.0, NOW_MS) == []
    stale = _event(8, start_ms=NOW_MS - MAX_START_AGE_MS - 1)
    assert state.on_event("start", stale, "main", 0.0, NOW_MS) == []
    fresh = _event(9, start_ms=NOW_MS - MAX_START_AGE_MS)
    assert state.on_event("start", fresh, "main", 0.0, NOW_MS) == [Show("main", "cam-1")]


def test_restores_after_the_hold_once_every_event_ended() -> None:
    state = _armed()
    state.on_event("start", _event(1), "main", 0.0, NOW_MS)
    assert state.on_event("start", _event(2), "main", 1.0, NOW_MS) == []
    assert state.on_event("end", _event(1), None, 2.0, NOW_MS) == []
    assert state.phase == "active"
    state.on_event("end", _event(2), None, 3.0, NOW_MS)
    assert state.phase == "holding"
    assert state.deadline == 3.0 + HOLD_S
    assert state.due(3.0 + HOLD_S - 0.1) == []
    assert state.due(3.0 + HOLD_S) == [Restore("main", "cam-1")]
    assert state.showing is None
    assert state.due(100.0) == []


def test_update_notices_change_nothing() -> None:
    state = _armed()
    assert state.on_event("update", _event(1), "main", 0.0, NOW_MS) == []
    assert state.showing is None
    state.on_event("start", _event(2), "main", 0.0, NOW_MS)
    assert state.on_event("update", _event(2), "main", 1.0, NOW_MS) == []
    assert state.phase == "active"


def test_an_instant_event_shows_then_holds() -> None:
    state = _armed()
    assert state.on_event("start", _event(1), "main", 5.0, NOW_MS) == [Show("main", "cam-1")]
    assert state.on_event("end", _event(1), None, 5.0, NOW_MS) == []
    assert state.phase == "holding"
    assert state.due(5.0 + HOLD_S) == [Restore("main", "cam-1")]


def test_a_new_start_while_holding_keeps_the_view() -> None:
    state = _armed()
    state.on_event("start", _event(1), "main", 0.0, NOW_MS)
    state.on_event("end", _event(1), None, 1.0, NOW_MS)
    assert state.on_event("start", _event(2), "main", 2.0, NOW_MS) == []
    assert state.phase == "active"
    assert state.deadline is None


def test_another_camera_in_the_same_window_replaces_it() -> None:
    state = _armed()
    state.on_event("start", _event(1), "main", 0.0, NOW_MS)
    actions = state.on_event("start", _event(2, camera="cam-2"), "main", 1.0, NOW_MS)
    assert actions == [Show("main", "cam-2")]
    assert state.open_ids == {2}
    # The first camera's end no longer counts.
    state.on_event("end", _event(1), None, 2.0, NOW_MS)
    assert state.phase == "active"


def test_another_window_restores_the_first() -> None:
    state = _armed()
    state.on_event("start", _event(1), "main", 0.0, NOW_MS)
    actions = state.on_event("start", _event(2, camera="cam-2"), "window-2", 1.0, NOW_MS)
    assert actions == [Restore("main", "cam-1"), Show("window-2", "cam-2")]
    assert state.showing == ("window-2", "cam-2")


def test_reconnect_holds_when_the_events_ended_meanwhile() -> None:
    state = _armed()
    state.on_event("start", _event(1), "main", 0.0, NOW_MS)
    state.arm([], 5.0)
    assert state.phase == "holding"
    assert state.deadline == 5.0 + HOLD_S


def test_reconnect_keeps_an_alarm_still_going_on() -> None:
    state = _armed()
    state.on_event("start", _event(1), "main", 0.0, NOW_MS)
    state.arm([1], 5.0)
    assert state.phase == "active"
    # Still open, so its start is not news when it is announced again.
    assert state.on_event("start", _event(1), "main", 6.0, NOW_MS) == []


def test_cancel_and_changed_settings_forget_the_alarm() -> None:
    state = _armed()
    state.on_event("start", _event(1), "main", 0.0, NOW_MS)
    state.cancel()
    assert state.showing is None
    state.on_event("start", _event(2), "main", 0.0, NOW_MS)
    state.set_settings(AlarmViewSettings(enabled=True))  # unchanged: stays
    assert state.showing == ("main", "cam-1")
    state.set_settings(AlarmViewSettings(enabled=False))
    assert state.showing is None
