"""Whether the desktop window checks neurowatch.app for a newer release.

The user's choice (Settings > General > Updates) lives in
``<state>/updates.json``; ``NW_UPDATE_CHECK=0`` (or ``false``, ``no``, ``off``,
in any case) turns the check off whatever was saved, and leaves the saved
choice as it is. With no file and no variable the check is on. No Qt here.
"""

from __future__ import annotations

import json
import logging
import os
from collections.abc import Mapping

from neurowatch.service.paths import state_dir

logger = logging.getLogger(__name__)

ENV_VAR = "NW_UPDATE_CHECK"
_FILE = "updates.json"
_KEY = "check_for_updates"
_OFF = frozenset({"0", "false", "no", "off"})


def load_update_check() -> bool:
    """The saved choice; missing, unreadable or not a true/false value: on."""
    try:
        raw = json.loads((state_dir() / _FILE).read_text(encoding="utf-8"))
    except (OSError, ValueError):
        return True
    if not isinstance(raw, dict):
        return True
    value = raw.get(_KEY)
    return value if isinstance(value, bool) else True


def save_update_check(on: bool) -> None:
    """Keep the choice: written to a temporary file, then moved into place.
    A failure (including a state folder that cannot be made) is logged."""
    try:
        path = state_dir() / _FILE
        path.parent.mkdir(parents=True, exist_ok=True)
        temporary = path.with_suffix(".tmp")
        temporary.write_text(json.dumps({_KEY: bool(on)}, indent=2), encoding="utf-8")
        temporary.replace(path)
    except OSError as error:
        logger.warning("Could not save the update check choice: %s", error)


def update_check_forced_off(environ: Mapping[str, str] | None = None) -> bool:
    """``NW_UPDATE_CHECK`` turns the check off; any other value (or none)
    leaves it to the saved choice."""
    env = os.environ if environ is None else environ
    return env.get(ENV_VAR, "").strip().lower() in _OFF


def update_check_enabled() -> bool:
    """Whether the window checks for updates: not turned off by
    ``NW_UPDATE_CHECK`` and not switched off in Settings."""
    return not update_check_forced_off() and load_update_check()
