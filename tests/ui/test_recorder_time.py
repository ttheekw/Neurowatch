"""Recorder times follow the recorder's time zone (``timezone_effective``),
not this process's: conversions, clock changes, Qt pickers and fallbacks."""

from __future__ import annotations

import datetime as dt
import os
import time
from collections.abc import Callable, Iterator
from zoneinfo import ZoneInfo

import pytest

from neurowatch.utils import recorder_time

UTC = dt.UTC


def ms(text: str) -> int:
    """An ISO 8601 instant with its offset, in ms since 1970."""
    return int(dt.datetime.fromisoformat(text).timestamp() * 1000)


def use(
    name: str | None, source: str = "setting", minutes: int = 0, abbreviation: str = ""
) -> bool:
    return recorder_time.update(
        {
            "timezone": name if source == "setting" else "",
            "timezone_effective": {
                "name": name,
                "source": source,
                "utc_offset_minutes": minutes,
                "abbreviation": abbreviation,
            },
        }
    )


@pytest.fixture
def process_tz() -> Iterator[Callable[[str], None]]:
    """Set this process's own ``TZ`` (as a container's ``-e TZ=``), restored after."""
    if not hasattr(time, "tzset"):
        pytest.skip("TZ cannot be changed in a running process here")
    saved = os.environ.get("TZ")

    def set_tz(name: str) -> None:
        os.environ["TZ"] = name
        time.tzset()

    yield set_tz
    if saved is None:
        os.environ.pop("TZ", None)
    else:
        os.environ["TZ"] = saved
    time.tzset()


# ---------------------------------------------------------------------------
# Fixed zones
# ---------------------------------------------------------------------------


def test_tokyo_times_and_dates_whatever_the_process_zone(process_tz) -> None:
    process_tz("UTC")
    assert use("Asia/Tokyo", minutes=540, abbreviation="JST")
    at = ms("2026-12-20T15:30:00+00:00")  # 00:30 the next day in Tokyo
    local = recorder_time.to_local(at)
    assert (local.year, local.month, local.day, local.hour, local.minute) == (2026, 12, 21, 0, 30)
    assert recorder_time.offset_ms(at) == 9 * 3_600_000
    assert recorder_time.strftime("%Y-%m-%d %H:%M %Z", at) == "2026-12-21 00:30 JST"
    assert recorder_time.date_of(at) == dt.date(2026, 12, 21)
    assert recorder_time.today(at) == dt.date(2026, 12, 21)
    assert time.strftime("%d", time.localtime(at / 1000)) == "20", "the process says the 20th"
    assert recorder_time.local_midnight_ms(dt.date(2026, 12, 21)) == ms("2026-12-20T15:00:00+00:00")
    assert recorder_time.zone_name() == "Asia/Tokyo"
    assert recorder_time.zone_label(at) == "Asia/Tokyo (UTC+09:00)"
    assert recorder_time.abbreviation(at) == "JST"


def test_new_york_clock_changes_gap_and_repeated_hour(process_tz) -> None:
    process_tz("Asia/Tokyo")
    use("America/New_York")
    spring = dt.date(2026, 3, 8)
    assert recorder_time.offset_ms(ms("2026-03-08T06:59:00+00:00")) == -5 * 3_600_000
    assert recorder_time.offset_ms(ms("2026-03-08T07:00:00+00:00")) == -4 * 3_600_000
    # 02:30 does not happen that night: it reads as 02:30 EST, so 03:30 EDT.
    gap = recorder_time.from_wall(spring, dt.time(2, 30))
    assert gap == ms("2026-03-08T07:30:00+00:00")
    assert recorder_time.strftime("%H:%M %Z", gap) == "03:30 EDT"
    start, end = recorder_time.day_bounds_ms(spring)
    assert (start, end - start) == (ms("2026-03-08T05:00:00+00:00"), 23 * 3_600_000)

    autumn = dt.date(2026, 11, 1)
    first = recorder_time.from_wall(autumn, dt.time(1, 30))
    second = recorder_time.from_wall(autumn, dt.time(1, 30), fold=1)
    assert first == ms("2026-11-01T05:30:00+00:00")  # EDT
    assert second == ms("2026-11-01T06:30:00+00:00")  # EST, an hour later
    assert recorder_time.from_wall(autumn, dt.time(1, 30), near_ms=second + 60_000) == second
    assert recorder_time.from_wall(autumn, dt.time(1, 30), near_ms=first) == first
    assert [recorder_time.strftime("%H:%M %Z", t) for t in (first, second)] == [
        "01:30 EDT",
        "01:30 EST",
    ]
    start, end = recorder_time.day_bounds_ms(autumn)
    assert end - start == 25 * 3_600_000


def test_lord_howe_half_hour_clock_changes(process_tz) -> None:
    process_tz("UTC")
    use("Australia/Lord_Howe")
    assert recorder_time.offset_ms(ms("2026-04-04T14:59:00+00:00")) == 11 * 3_600_000
    assert recorder_time.offset_ms(ms("2026-04-04T15:00:00+00:00")) == 10 * 3_600_000 + 1_800_000
    # 01:30-02:00 happens twice on 5 April.
    day = dt.date(2026, 4, 5)
    first = recorder_time.from_wall(day, dt.time(1, 45))
    second = recorder_time.from_wall(day, dt.time(1, 45), fold=1)
    assert second - first == 1_800_000
    assert first == ms("2026-04-05T01:45:00+11:00")
    # 02:00-02:30 does not happen on 4 October.
    gap = recorder_time.from_wall(dt.date(2026, 10, 4), dt.time(2, 15))
    assert gap == ms("2026-10-04T02:45:00+11:00")
    assert recorder_time.strftime("%H:%M", gap) == "02:45"
    assert recorder_time.local_midnight_ms(dt.date(2026, 10, 4)) == ms("2026-10-04T00:00:00+10:30")


def test_wall_clock_and_back_round_trip() -> None:
    use("Australia/Lord_Howe")
    for text in ("2026-01-15T12:00:00+00:00", "2026-07-01T00:00:00+00:00"):
        at = ms(text)
        assert recorder_time.from_wall_ms(recorder_time.wall_ms(at)) == at


# ---------------------------------------------------------------------------
# System default, the setting, and falling back
# ---------------------------------------------------------------------------


def test_system_default_follows_its_named_zone_and_the_setting_overrides_it(process_tz) -> None:
    process_tz("UTC")
    use("Asia/Tokyo", source="system", minutes=540, abbreviation="JST")
    assert not recorder_time.is_override()
    assert recorder_time.setting() == ""
    assert recorder_time.zone_name() == "Asia/Tokyo"
    assert recorder_time.system_default_label() == "System default (Asia/Tokyo, UTC+09:00)"
    assert recorder_time.source_text() == "the system time zone"
    assert recorder_time.strftime("%H:%M", ms("2026-06-01T00:00:00+00:00")) == "09:00"

    use("America/New_York", minutes=-240, abbreviation="EDT")
    assert recorder_time.is_override()
    assert recorder_time.setting() == "America/New_York"
    assert recorder_time.system_default_label() == "System default", "the setting hides it"
    assert recorder_time.source_text() == "the recorder's time zone setting"
    assert recorder_time.strftime("%H:%M", ms("2026-06-01T00:00:00+00:00")) == "20:00"


@pytest.mark.parametrize(
    "payload",
    [
        {},  # an older backend: no timezone_effective at all
        {"timezone_effective": {"name": None, "source": "tz"}},  # a POSIX TZ rule
        {"timezone_effective": {"name": "Mars/Base", "source": "setting"}},  # not loadable
        {"timezone_effective": "Asia/Tokyo"},  # not the documented shape
    ],
)
def test_without_a_usable_zone_name_times_are_this_processs_local_time(process_tz, payload) -> None:
    process_tz("America/New_York")
    use("Asia/Tokyo")
    recorder_time.update(payload)
    at = ms("2026-07-04T16:00:00+00:00")
    assert recorder_time.zone() is None
    assert recorder_time.zone_name() is None
    assert recorder_time.strftime("%H:%M", at) == time.strftime("%H:%M", time.localtime(at / 1000))
    assert recorder_time.strftime("%H:%M", at) == "12:00"
    assert recorder_time.offset_ms(at) == -4 * 3_600_000
    assert recorder_time.from_wall(dt.date(2026, 7, 4), dt.time(12)) == at
    assert recorder_time.display_name() == "this computer's time zone"
    assert recorder_time.zone_label(at) == "this computer's time zone (UTC-04:00)"


def test_an_unreachable_backend_changes_nothing_and_listeners_hear_only_changes() -> None:
    heard: list[str | None] = []

    def listener() -> None:
        heard.append(recorder_time.zone_name())

    recorder_time.add_listener(listener)
    try:
        assert use("Asia/Tokyo")
        assert not use("Asia/Tokyo"), "the same zone again is no change"
        assert not recorder_time.update(None)
        assert recorder_time.zone_name() == "Asia/Tokyo"
        assert use("Europe/Berlin")
        recorder_time.reset()
    finally:
        recorder_time.remove_listener(listener)
    assert heard == ["Asia/Tokyo", "Europe/Berlin", None]


def test_a_failing_listener_does_not_stop_the_others() -> None:
    heard: list[bool] = []

    def broken() -> None:
        raise RuntimeError("deleted widget")

    recorder_time.add_listener(broken)
    recorder_time.add_listener(lambda: heard.append(True))
    try:
        use("Asia/Tokyo")
    finally:
        recorder_time._listeners.clear()
    assert heard == [True]


def test_format_ms_falls_back_for_what_is_not_a_time() -> None:
    use("Asia/Tokyo")
    assert recorder_time.format_ms(None, "%H:%M") == "?"
    assert recorder_time.format_ms("12", "%H:%M", "") == ""
    assert recorder_time.format_ms(True, "%H:%M") == "?"
    assert recorder_time.format_ms(10**20, "%H:%M", "--") == "--"
    assert recorder_time.offset_ms(10**20) == 0


# ---------------------------------------------------------------------------
# Names: only IANA zones
# ---------------------------------------------------------------------------


@pytest.mark.parametrize(
    "name", ["Asia/Tokyo", " America/Argentina/Buenos_Aires ", "UTC", "Etc/GMT+5", "asia/tokyo"]
)
def test_zone_names_are_taken(name: str) -> None:
    assert recorder_time.check_zone_name(name) == name.strip()


@pytest.mark.parametrize(
    ("name", "reason"),
    [
        ("+09:00", "UTC offset"),
        ("-0330", "UTC offset"),
        ("UTC+9", "UTC offset"),
        ("GMT-05:00", "UTC offset"),
        ("EST5EDT", "POSIX TZ rule"),
        ("JST-9", "POSIX TZ rule"),
        ("EST5EDT,M3.2.0/2,M11.1.0/2", "POSIX TZ rule"),
        ("<+09>-9", "POSIX TZ rule"),
        ("   ", "blank"),
        ("Europe/" + "x" * 70, "longer than 64"),
        ("Asia/Tōkyō", "not a time zone name"),
    ],
)
def test_offsets_posix_rules_and_other_text_are_refused(name: str, reason: str) -> None:
    with pytest.raises(recorder_time.ZoneNameError, match=reason):
        recorder_time.check_zone_name(name)


def test_the_list_holds_iana_zones_only() -> None:
    names = recorder_time.available_zone_names()
    assert names[0] == "UTC"
    assert {"Asia/Tokyo", "America/New_York", "Australia/Lord_Howe", "Europe/Berlin"} <= set(names)
    assert not [n for n in names if n.startswith("Etc/") or n in ("EST5EDT", "GMT0", "Factory")]
    assert list(names[1:]) == sorted(names[1:])
    for name in names:
        ZoneInfo(name)  # every one loads


def test_offset_texts() -> None:
    assert recorder_time.offset_text(540) == "UTC+09:00"
    assert recorder_time.offset_text(-210) == "UTC-03:30"
    assert recorder_time.offset_text(0) == "UTC+00:00"
    assert recorder_time.offset_text(345) == "UTC+05:45"
    assert recorder_time.offset_minutes_in("Asia/Kathmandu") == 345
    assert recorder_time.offset_minutes_in("Mars/Base") is None


# ---------------------------------------------------------------------------
# Qt pickers
# ---------------------------------------------------------------------------


@pytest.mark.parametrize(
    ("zone", "instants"),
    [
        ("Asia/Tokyo", ["2026-12-20T15:00:00+00:00", "2026-12-21T14:59:59+00:00"]),
        (
            "America/New_York",
            [
                "2026-03-08T06:59:00+00:00",
                "2026-03-08T07:00:00+00:00",
                "2026-11-01T05:30:00+00:00",  # 01:30 EDT
                "2026-11-01T06:30:00+00:00",  # 01:30 EST, the same wall time
            ],
        ),
        ("Australia/Lord_Howe", ["2026-04-04T14:45:00+00:00", "2026-04-04T15:15:00+00:00"]),
    ],
)
def test_pickers_round_trip_through_the_recorder_zone(qapp, process_tz, zone, instants) -> None:
    process_tz("UTC")
    use(zone)
    for text in instants:
        at = ms(text)
        value = recorder_time.qdatetime_for(at)
        wall = recorder_time.to_local(at)
        assert (value.date().day(), value.time().hour(), value.time().minute()) == (
            wall.day,
            wall.hour,
            wall.minute,
        )
        assert recorder_time.ms_from_qdatetime(value, near_ms=at) == at


def test_a_picker_shows_recorder_wall_times_this_computer_skips(qapp, process_tz) -> None:
    """02:30 on 8 March does not exist in New York; a Tokyo recorder's picker
    still shows and takes it."""
    from PySide6.QtCore import QDate, QDateTime, QTime, QTimeZone

    process_tz("America/New_York")
    use("Asia/Tokyo")
    at = ms("2026-03-08T02:30:00+09:00")
    edit = recorder_time.datetime_edit(at)
    edit.setDisplayFormat("yyyy-MM-dd HH:mm")
    assert edit.text() == "2026-03-08 02:30"
    assert recorder_time.ms_from_qdatetime(edit.dateTime()) == at
    typed = QDateTime(QDate(2026, 3, 8), QTime(2, 45), QTimeZone.utc())
    edit.setDateTime(typed)
    assert edit.text() == "2026-03-08 02:45"
    assert recorder_time.ms_from_qdatetime(edit.dateTime()) == at + 15 * 60_000


def test_a_picker_set_up_later_keeps_the_instant_it_showed(qapp, process_tz) -> None:
    from PySide6.QtCore import QDateTime
    from PySide6.QtWidgets import QDateTimeEdit

    process_tz("UTC")
    use("America/New_York")
    at = ms("2026-07-04T16:00:00+00:00")
    edit = QDateTimeEdit(QDateTime.fromMSecsSinceEpoch(at))
    recorder_time.use_recorder_zone(edit)
    recorder_time.use_recorder_zone(edit)  # twice changes nothing
    edit.setDisplayFormat("HH:mm")
    assert edit.text() == "12:00"
    assert recorder_time.ms_from_qdatetime(edit.dateTime()) == at


def test_pickers_follow_local_time_without_a_zone(qapp, process_tz) -> None:
    process_tz("Europe/Berlin")
    at = ms("2026-07-04T16:00:00+00:00")
    edit = recorder_time.datetime_edit(at)
    edit.setDisplayFormat("HH:mm")
    assert edit.text() == "18:00"
    assert recorder_time.ms_from_qdatetime(edit.dateTime()) == at


def test_date_pickers_get_the_recorders_today(qapp) -> None:
    use("Pacific/Kiritimati")  # UTC+14: often a day ahead of everyone
    now = recorder_time.now_ms()
    today = recorder_time.qdate_today()
    expected = dt.datetime.now(ZoneInfo("Pacific/Kiritimati")).date()
    assert recorder_time.date_from_qdate(today) == expected
    assert recorder_time.today(now) == expected
    assert recorder_time.qdate_for(expected) == today
