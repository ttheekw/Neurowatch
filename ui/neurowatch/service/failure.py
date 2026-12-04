"""Why the recorder could not start, as it recorded it for the user.

The backend writes ``<state dir>/start-failure.json`` (``{"reason": "...",
"at_ms": ...}``) when it cannot start (a corrupt settings file or database)
and deletes it after a successful start. No Qt here.
"""

from __future__ import annotations

import json
import logging
import time
from collections.abc import Callable
from pathlib import Path

from neurowatch.service.paths import state_dir

logger = logging.getLogger(__name__)

FILE_NAME = "start-failure.json"
#: A failure older than this is history, not news.
MAX_AGE_S = 24 * 3600


def failure_path() -> Path:
    return state_dir() / FILE_NAME


def start_failure(clock: Callable[[], float] = time.time) -> str | None:
    """The recorded reason the recorder could not start, or None (no file, not
    valid, or older than 24 hours)."""
    try:
        data = json.loads(failure_path().read_text(encoding="utf-8"))
    except (OSError, ValueError):
        return None
    if not isinstance(data, dict):
        return None
    reason = data.get("reason")
    at_ms = data.get("at_ms")
    if not isinstance(reason, str) or not reason.strip():
        return None
    if isinstance(at_ms, bool) or not isinstance(at_ms, (int, float)):
        return None
    if clock() - at_ms / 1000.0 > MAX_AGE_S:
        return None
    return reason.strip()


def with_reason(message: str) -> str:
    """``message`` followed by the recorded start failure, when there is one."""
    reason = start_failure()
    return f"{message} Reason: {reason}" if reason else message
