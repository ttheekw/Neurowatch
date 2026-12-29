"""The times of the week a plugin runs for a camera (``nw:week`` settings):
windows of days, start and end, as in a camera's recording schedule. None at
all: always. No Qt, RPC or I/O."""

from __future__ import annotations

from typing import Any

from neurowatch.models.recording_policy import paint_windows, policy_problem

#: The recording schedule's name for the painted state; paused is its "off".
RUNS, PAUSED = "continuous", "off"
MAX_WINDOWS = 64
NEW_WINDOW = {"days": [0, 1, 2, 3, 4], "start": "18:00", "end": "08:00"}


def week_rules(windows: object) -> list[dict[str, Any]]:
    """The windows as rules of a recording schedule."""
    if not isinstance(windows, list):
        return []
    return [{**w, "mode": RUNS} for w in windows if isinstance(w, dict)]


def week_windows(rules: list[dict[str, Any]]) -> list[dict[str, Any]]:
    """The rules as the plugin saves them."""
    return [{key: rule.get(key) for key in ("days", "start", "end")} for rule in rules]


def week_problem(windows: object) -> str | None:
    return policy_problem({"weekly_rules": week_rules(windows)})


def paint_week(
    windows: list[dict[str, Any]], first_day: int, last_day: int, start: int, end: int, runs: bool
) -> list[dict[str, Any]]:
    """Paint days × [start, end) minutes; raises ``ValueError`` when it cannot."""
    mode = RUNS if runs else None
    return week_windows(paint_windows(week_rules(windows), first_day, last_day, start, end, mode))
