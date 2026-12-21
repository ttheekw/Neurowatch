"""The recorder's time zone, for every recorder time the app shows or picks.

The backend reports the zone its local times follow as ``timezone_effective``
in ``config.get`` and ``system.status``: the recorder's time zone setting
(``timezone``, an IANA name such as ``Asia/Tokyo``), else the system zone or
``TZ``. Recording day folders, schedules, alert texts and export file names
follow that zone, so the timeline, playback, events, bookmarks, alerts
history, audit log, export pickers, plugins view, failover status and the
``neurowatch`` commands show and pick times in it too, whatever this
process's own zone is.

Times are converted with :mod:`zoneinfo` (the ``tzdata`` package supplies the
database where the system has none, as on Windows). When no zone name is
known (an older backend, or a system zone without an IANA name, such as a
POSIX ``TZ`` rule) or the name cannot be loaded, times follow this process's
own local time zone, as they did before the setting existed.

Qt date-time pickers: a ``QDateTime`` in local time is converted with this
computer's zone, and Qt moves wall times that do not exist there. Pickers
therefore hold the recorder's wall time in UTC fields (:func:`use_recorder_zone`,
:func:`qdatetime_for`), which have no gaps, and :func:`ms_from_qdatetime` reads
those fields back as a wall time in the recorder's zone.

Cloud account and billing times are not recorder times: they stay in this
computer's time zone (``neurowatch.cloud.cloud_link``).

The zone is refreshed when the window loads the configuration (at startup,
after Settings are saved, when the configuration file changes) and from each
``system.status`` poll; listeners (:func:`add_listener`) repaint open views.

This module must not import Qt at module level: ``headless.py`` uses it.
"""

from __future__ import annotations

import datetime as _dt
import logging
import re
from collections.abc import Callable, Mapping
from dataclasses import dataclass
from functools import cache
from typing import TYPE_CHECKING, Any
from zoneinfo import ZoneInfo, ZoneInfoNotFoundError, available_timezones

if TYPE_CHECKING:
    from PySide6.QtCore import QDate, QDateTime
    from PySide6.QtWidgets import QDateTimeEdit

logger = logging.getLogger(__name__)

#: The longest time zone name the recorder takes.
MAX_ZONE_NAME_LEN = 64

_EPOCH = _dt.datetime(1970, 1, 1, tzinfo=_dt.UTC)
_NAIVE_EPOCH = _dt.datetime(1970, 1, 1)
_MS = _dt.timedelta(milliseconds=1)
_SOURCES = ("setting", "system", "tz", "utc")
# "+09:00", "-0330", "UTC+9", "GMT-05:00": a UTC offset written as a zone.
_OFFSET = re.compile(r"^(?:UTC|GMT|UT)?[+-][0-9:]+$", re.IGNORECASE)


@dataclass(frozen=True)
class EffectiveZone:
    """The zone the recorder's local times follow (``timezone_effective``)."""

    #: The IANA name, when one is known.
    name: str | None = None
    #: ``setting``, ``system``, ``tz`` or ``utc``; empty when the backend
    #: does not say (an older one).
    source: str = ""
    #: The offset from UTC when the backend reported it, in minutes east.
    utc_offset_minutes: int | None = None
    #: The zone's abbreviation when the backend reported it ("JST").
    abbreviation: str = ""

    @classmethod
    def from_json(cls, value: Any) -> EffectiveZone:
        if not isinstance(value, Mapping):
            return cls()
        name = value.get("name")
        source = value.get("source")
        offset = value.get("utc_offset_minutes")
        abbreviation = value.get("abbreviation")
        return cls(
            name=(name.strip() or None) if isinstance(name, str) else None,
            source=source if source in _SOURCES else "",
            utc_offset_minutes=offset
            if isinstance(offset, int) and not isinstance(offset, bool)
            else None,
            abbreviation=abbreviation if isinstance(abbreviation, str) else "",
        )

    @property
    def setting(self) -> str:
        """The recorder's time zone setting ("": the system default)."""
        return (self.name or "") if self.source == "setting" else ""


@dataclass(frozen=True)
class _State:
    effective: EffectiveZone
    #: The rules times are converted with; None: this process's local time.
    zone: _dt.tzinfo | None


_state = _State(EffectiveZone(), None)
_listeners: list[Callable[[], None]] = []


@cache
def _load(name: str) -> _dt.tzinfo | None:
    try:
        return ZoneInfo(name)
    except (ZoneInfoNotFoundError, ValueError, OSError):
        logger.warning("Time zone %r is not known here; showing this computer's local time", name)
        return None


# ---------------------------------------------------------------------------
# The effective zone
# ---------------------------------------------------------------------------


def update(payload: Any) -> bool:
    """Follow the ``timezone_effective`` of a ``config.get`` or
    ``system.status`` answer. True when anything changed (listeners were told).

    An answer without it (an older backend) goes back to this process's local
    time; anything that is not an answer (None: the backend was not reachable)
    changes nothing.
    """
    if not isinstance(payload, Mapping):
        return False
    return set_effective(EffectiveZone.from_json(payload.get("timezone_effective")))


def set_effective(effective: EffectiveZone) -> bool:
    """Use ``effective``; True when anything changed (listeners were told)."""
    global _state
    zone = _load(effective.name) if effective.name else None
    state = _State(effective, zone)
    if state == _state:
        return False
    before = _state
    _state = state
    if before.zone != zone:
        logger.info(
            "Recorder times shown in %s",
            effective.name if zone is not None else "this computer's local time zone",
        )
    for listener in list(_listeners):
        try:
            listener()
        except Exception:
            logger.exception("Repainting for the recorder's time zone failed")
    return True


def reset() -> None:
    """Back to this process's local time (no zone known)."""
    set_effective(EffectiveZone())


def add_listener(callback: Callable[[], None]) -> None:
    """Call ``callback`` after the effective zone changes."""
    if callback not in _listeners:
        _listeners.append(callback)


def remove_listener(callback: Callable[[], None]) -> None:
    if callback in _listeners:
        _listeners.remove(callback)


def effective() -> EffectiveZone:
    """What the backend last reported."""
    return _state.effective


def zone() -> _dt.tzinfo | None:
    """The rules recorder times are converted with (None: local time)."""
    return _state.zone


def zone_name() -> str | None:
    """The IANA name times are shown in, or None for this process's local time."""
    return _state.effective.name if _state.zone is not None else None


def setting() -> str:
    """The recorder's time zone setting ("": the system default)."""
    return _state.effective.setting


def is_override() -> bool:
    """True while the recorder's own time zone setting is in force."""
    return _state.effective.source == "setting"


# ---------------------------------------------------------------------------
# Conversions
# ---------------------------------------------------------------------------


def to_local(ms: float) -> _dt.datetime:
    """The instant ``ms`` (milliseconds since 1970, UTC) as an aware datetime
    in the recorder's zone. Raises ``ValueError``/``OverflowError``/``OSError``
    for instants ``datetime`` cannot hold, like ``datetime.fromtimestamp``."""
    instant = _dt.datetime.fromtimestamp(ms / 1000, tz=_dt.UTC)
    zone = _state.zone
    return instant.astimezone(zone) if zone is not None else instant.astimezone()


def _ms_of(aware: _dt.datetime) -> int:
    return (aware - _EPOCH) // _MS


def offset_ms(ms: float) -> int:
    """The recorder zone's offset from UTC at ``ms``, in milliseconds (0 when
    the instant cannot be converted)."""
    try:
        offset = to_local(ms).utcoffset()
    except (OverflowError, OSError, ValueError):
        return 0
    return offset // _MS if offset else 0


def wall_ms(ms: float) -> int:
    """``ms`` as the recorder's wall clock, counted from 1970-01-01 00:00."""
    return int(ms) + offset_ms(ms)


def _resolve(naive: _dt.datetime) -> int:
    zone = _state.zone
    aware = naive.replace(tzinfo=zone) if zone is not None else naive.astimezone()
    return _ms_of(aware)


def from_wall(
    day: _dt.date,
    wall: _dt.time | None = None,
    *,
    fold: int = 0,
    near_ms: float | None = None,
) -> int:
    """The instant (ms since 1970) the recorder's clock shows ``day`` ``wall``.

    A wall time that happens twice (clocks going back) is its first
    occurrence (``fold=1``: the second), or with ``near_ms`` whichever is
    closer to it. A wall time that does not happen (clocks going forward) is
    read with the offset before the change, so it lands just after the gap.
    """
    wall = (wall or _dt.time()).replace(tzinfo=None)
    naive = _dt.datetime.combine(day, wall)
    first = _resolve(naive.replace(fold=0))
    second = _resolve(naive.replace(fold=1))
    if first == second:
        return first
    ambiguous = all(_wall_of(at) == naive for at in (first, second))
    if not ambiguous:
        return first
    if near_ms is not None:
        return min((first, second), key=lambda at: abs(at - near_ms))
    return second if fold else first


def _wall_of(ms: int) -> _dt.datetime:
    return to_local(ms).replace(tzinfo=None, fold=0)


def from_wall_ms(wall: int) -> int:
    """The instant for a recorder wall clock counted from 1970-01-01 00:00
    (the inverse of :func:`wall_ms`)."""
    naive = _NAIVE_EPOCH + _dt.timedelta(milliseconds=wall)
    return from_wall(naive.date(), naive.time())


def local_midnight_ms(day: _dt.date) -> int:
    """When ``day`` begins on the recorder's clock (its first instant, also
    where midnight falls in a clock change)."""
    return from_wall(day, _dt.time())


def day_bounds_ms(day: _dt.date) -> tuple[int, int]:
    """``day`` on the recorder's clock: its first instant and the next day's."""
    return local_midnight_ms(day), local_midnight_ms(day + _dt.timedelta(days=1))


def date_of(ms: float) -> _dt.date:
    """The recorder's calendar date at ``ms``."""
    return to_local(ms).date()


def today(now_ms: float | None = None) -> _dt.date:
    """Today's date on the recorder's clock."""
    if now_ms is None:
        return _dt.datetime.now(_dt.UTC).astimezone(_state.zone).date()
    return date_of(now_ms)


def now_ms() -> int:
    return _ms_of(_dt.datetime.now(_dt.UTC))


def strftime(fmt: str, ms: float) -> str:
    """``time.strftime(fmt)`` of ``ms`` in the recorder's zone (``%Z`` is its
    abbreviation). Raises like :func:`to_local`."""
    return to_local(ms).strftime(fmt)


def format_ms(ms: Any, fmt: str, fallback: str = "?") -> str:
    """:func:`strftime`, with ``fallback`` for anything that is not a time
    ``datetime`` can show."""
    if not isinstance(ms, (int, float)) or isinstance(ms, bool):
        return fallback
    try:
        return strftime(fmt, ms)
    except (OverflowError, OSError, ValueError):
        return fallback


# ---------------------------------------------------------------------------
# Qt pickers (Qt is imported only when they are used)
# ---------------------------------------------------------------------------


def qdatetime_for(ms: float) -> QDateTime:
    """A ``QDateTime`` holding the recorder's wall time at ``ms`` in UTC fields,
    for a picker set up with :func:`use_recorder_zone`."""
    from PySide6.QtCore import QDate, QDateTime, QTime, QTimeZone

    local = to_local(ms)
    return QDateTime(
        QDate(local.year, local.month, local.day),
        QTime(local.hour, local.minute, local.second, local.microsecond // 1000),
        QTimeZone.utc(),
    )


def ms_from_qdatetime(value: QDateTime, *, near_ms: float | None = None) -> int:
    """The instant a picker's date and time fields name on the recorder's
    clock (see :func:`from_wall` for clock changes)."""
    day, wall = value.date(), value.time()
    return from_wall(
        _dt.date(day.year(), day.month(), day.day()),
        _dt.time(wall.hour(), wall.minute(), wall.second(), wall.msec() * 1000),
        near_ms=near_ms,
    )


def qdate_for(day: _dt.date) -> QDate:
    from PySide6.QtCore import QDate

    return QDate(day.year, day.month, day.day)


def date_from_qdate(value: QDate) -> _dt.date:
    return _dt.date(value.year(), value.month(), value.day())


def qdate_today() -> QDate:
    """Today on the recorder's clock, for date pickers."""
    return qdate_for(today())


def use_recorder_zone(edit: QDateTimeEdit) -> None:
    """Make ``edit`` show and take the recorder's wall times (held in UTC
    fields), keeping the instant it shows. Its values are then read with
    :func:`ms_from_qdatetime` and set with :func:`qdatetime_for`."""
    from PySide6.QtCore import QTimeZone

    utc = QTimeZone.utc()
    if edit.timeZone() == utc:
        return
    current = edit.dateTime()
    instant = current.toMSecsSinceEpoch() if current.isValid() else None
    edit.setTimeZone(utc)
    if instant is not None:
        try:
            edit.setDateTime(qdatetime_for(instant))
        except (OverflowError, OSError, ValueError):
            pass


def datetime_edit(ms: float | None = None) -> QDateTimeEdit:
    """A new date-time picker in the recorder's time zone (see
    :func:`use_recorder_zone`), showing ``ms`` when given."""
    from PySide6.QtWidgets import QDateTimeEdit

    edit = QDateTimeEdit()
    use_recorder_zone(edit)
    if ms is not None:
        edit.setDateTime(qdatetime_for(ms))
    return edit


def to_minute(value: QDateTime) -> QDateTime:
    """A picker's ``value`` without seconds and milliseconds (its fields, in
    its own time representation)."""
    from PySide6.QtCore import QDateTime, QTime

    wall = value.time()
    return QDateTime(value.date(), QTime(wall.hour(), wall.minute()), value.timeZone())


# ---------------------------------------------------------------------------
# Names and labels
# ---------------------------------------------------------------------------


def offset_text(minutes: int) -> str:
    """``UTC+09:00``, ``UTC-03:30``, ``UTC+00:00``."""
    sign = "-" if minutes < 0 else "+"
    hours, rest = divmod(abs(minutes), 60)
    return f"UTC{sign}{hours:02d}:{rest:02d}"


def utc_offset_minutes(ms: float | None = None) -> int:
    """The recorder zone's offset from UTC at ``ms`` (default: now), in minutes."""
    return offset_ms(now_ms() if ms is None else ms) // 60_000


def offset_minutes_in(name: str, ms: float | None = None) -> int | None:
    """The offset from UTC of the zone ``name`` at ``ms`` (default: now), in
    minutes; None when that zone cannot be loaded here."""
    other = _load(name)
    if other is None:
        return None
    instant = _dt.datetime.fromtimestamp((now_ms() if ms is None else ms) / 1000, tz=_dt.UTC)
    offset = instant.astimezone(other).utcoffset()
    return offset // _dt.timedelta(minutes=1) if offset is not None else None


def abbreviation(ms: float | None = None) -> str:
    """The zone's abbreviation at ``ms`` (default: now): ``JST``, ``EDT``, ``+1030``."""
    try:
        name = to_local(now_ms() if ms is None else ms).tzname()
    except (OverflowError, OSError, ValueError):
        name = None
    return name or _state.effective.abbreviation


def display_name() -> str:
    """``Asia/Tokyo``, or ``this computer's time zone`` when no name is known."""
    return zone_name() or "this computer's time zone"


def zone_label(ms: float | None = None) -> str:
    """``Asia/Tokyo (UTC+09:00)``, or ``this computer's time zone (UTC+09:00)``."""
    return f"{display_name()} ({offset_text(utc_offset_minutes(ms))})"


def shown_in_text() -> str:
    """The note beside recorder time pickers."""
    return f"Times are shown in the recorder's time zone: {zone_label()}"


def source_text(effective: EffectiveZone | None = None) -> str:
    """Where the effective zone comes from, in words."""
    source = (effective or _state.effective).source
    return {
        "setting": "the recorder's time zone setting",
        "system": "the system time zone",
        "tz": "the TZ environment variable",
        "utc": "no time zone set (UTC)",
    }.get(source, "this computer's time zone")


def system_default_label(effective: EffectiveZone | None = None) -> str:
    """``System default (Asia/Tokyo, UTC+09:00)`` while the system zone is in
    force; just ``System default`` while a setting hides it."""
    effective = effective or _state.effective
    if effective.source in ("", "setting"):
        return "System default"
    name = effective.name or "unnamed zone"
    minutes = effective.utc_offset_minutes
    if minutes is None:
        return f"System default ({name})"
    return f"System default ({name}, {offset_text(minutes)})"


class ZoneNameError(ValueError):
    """A time zone setting that is not an IANA zone name."""


def check_zone_name(raw: str) -> str:
    """``raw`` trimmed, when it can be an IANA zone name; else ZoneNameError
    with the reason. UTC offsets (``+09:00``, ``UTC+9``) and POSIX ``TZ`` rules
    (``EST5EDT``, ``JST-9``) are refused, as the recorder refuses them; whether
    the name is a known zone is the recorder's to say."""
    name = raw.strip()
    if not name:
        raise ZoneNameError("the time zone is blank; use 'system' for the system time zone")
    if len(name) > MAX_ZONE_NAME_LEN:
        raise ZoneNameError(f"the time zone name is longer than {MAX_ZONE_NAME_LEN} characters")
    if _OFFSET.match(name):
        raise ZoneNameError(
            f'"{name}" is a UTC offset, not a time zone; choose a time zone by its name,'
            " such as Asia/Tokyo"
        )
    has_rule_syntax = any(c in name for c in ",<>")
    if has_rule_syntax or ("/" not in name and any(c.isdigit() for c in name)):
        raise ZoneNameError(
            f'"{name}" is a POSIX TZ rule, not a time zone name; choose a time zone by its'
            " name, such as America/New_York"
        )
    if not all(c.isascii() and (c.isalnum() or c in "/_+-") for c in name):
        raise ZoneNameError(
            f'"{name}" is not a time zone name; use a name such as Asia/Tokyo or Europe/Berlin'
        )
    return name


_HIDDEN_PREFIXES = ("Etc/", "posix/", "right/", "SystemV/")


@cache
def available_zone_names() -> tuple[str, ...]:
    """The IANA zones to choose from: ``Area/Location`` names and ``UTC``.
    Fixed-offset ``Etc/GMT±N`` zones, POSIX-style legacy names (``EST5EDT``)
    and database internals are left out."""
    try:
        names = available_timezones()
    except (OSError, ValueError):
        names = set()
    shown = {
        name
        for name in names
        if "/" in name and not name.startswith(_HIDDEN_PREFIXES) and _is_listable(name)
    }
    return ("UTC", *sorted(shown))


def _is_listable(name: str) -> bool:
    try:
        check_zone_name(name)
    except ZoneNameError:
        return False
    return True
