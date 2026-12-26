"""Optimization suggestions dismissed on each camera, kept in
``<state>/stream-suggestions.json``. No Qt here.

Like the first-run checklist's choice, this is the desktop's own, per user of
this computer; it is not part of the recorder's configuration and never
reaches the backend, live view or recording. A dismissal remembers the
suggestion and its stream (``high_frame_rate:main``), not its numbers.

Nothing here makes the window wait: the file is read once and written after
each change on a background thread, and the window only ever reads memory.
Every failure is logged and forgotten: a file that cannot be read means
nothing is dismissed yet, and a change that cannot be written is kept for
this session only.
"""

from __future__ import annotations

import json
import logging
import threading
from collections.abc import Callable
from pathlib import Path

logger = logging.getLogger(__name__)

_FILE = "stream-suggestions.json"
_VERSION = 1
#: Most cameras, and dismissals per camera, kept (far more than are used).
MAX_CAMERAS = 512
MAX_PER_CAMERA = 32
#: Longest camera id or suggestion key kept (characters).
_TEXT_LIMIT = 256


def _default_path() -> Path:
    # Imported here: finding the state folder makes it (disk access), which
    # happens on the background thread only.
    from neurowatch.service.paths import state_dir

    return state_dir() / _FILE


def _usable(text: object) -> bool:
    return isinstance(text, str) and 0 < len(text) <= _TEXT_LIMIT and text.isprintable()


def parse(raw: object) -> dict[str, set[str]]:
    """The dismissals in a file's JSON; anything not understood is skipped."""
    dismissed = raw.get("dismissed") if isinstance(raw, dict) else None
    parsed: dict[str, set[str]] = {}
    if not isinstance(dismissed, dict):
        return parsed
    for camera_id, keys in dismissed.items():
        if len(parsed) >= MAX_CAMERAS:
            break
        if not _usable(camera_id) or not isinstance(keys, list):
            continue
        kept = {key for key in keys if _usable(key)}
        if kept:
            parsed[camera_id] = set(sorted(kept)[:MAX_PER_CAMERA])
    return parsed


class SuggestionDismissals:
    """Each camera's dismissed suggestions: read from memory, saved behind.

    ``path`` finds the file (tests give their own); it is called on the
    background thread only."""

    def __init__(self, path: Callable[[], Path] | None = None) -> None:
        self._path = path or _default_path
        self._lock = threading.Lock()
        self._dismissed: dict[str, set[str]] = {}
        #: Cameras restored before the file was read: the file's old
        #: dismissals of them are not brought back.
        self._restored_early: set[str] = set()
        self._started = False
        self._loaded = threading.Event()
        self._dirty = False
        self._writing = False
        self._idle = threading.Event()
        self._idle.set()

    # Reading (the window: memory only, never waits).

    @property
    def loaded(self) -> bool:
        """The file was read (or could not be): what is dismissed is known."""
        return self._loaded.is_set()

    def dismissed(self, camera_id: str) -> frozenset[str]:
        with self._lock:
            return frozenset(self._dismissed.get(camera_id, ()))

    # Changing (memory now, the file behind).

    def dismiss(self, camera_id: str, key: str) -> None:
        if not _usable(camera_id) or not _usable(key):
            return
        with self._lock:
            keys = self._dismissed.get(camera_id)
            if keys is None:
                if len(self._dismissed) >= MAX_CAMERAS:
                    # The camera dismissed longest ago makes room.
                    self._dismissed.pop(next(iter(self._dismissed)))
                keys = self._dismissed[camera_id] = set()
            if key in keys or len(keys) >= MAX_PER_CAMERA:
                return
            keys.add(key)
        self._save()

    def restore(self, camera_id: str) -> None:
        """Bring back every suggestion dismissed on ``camera_id``."""
        with self._lock:
            had = self._dismissed.pop(camera_id, None) is not None
            if not self._loaded.is_set():
                self._restored_early.add(camera_id)
                had = True
        if had:
            self._save()

    # Background work.

    def start_loading(self) -> None:
        """Read the file on a background thread (once; later calls do nothing)."""
        with self._lock:
            if self._started:
                return
            self._started = True
        try:
            threading.Thread(target=self._load, name="nw-suggestions-load", daemon=True).start()
        except Exception as error:  # no thread: nothing was dismissed
            logger.debug("Dismissed suggestions not read: %s", error)
            self._loaded.set()

    def _load(self) -> None:
        parsed: dict[str, set[str]] = {}
        try:
            path = self._path()
            if path.exists():
                parsed = parse(json.loads(path.read_text(encoding="utf-8")))
        except Exception as error:
            logger.debug("Dismissed suggestions not read: %s", error)
        try:
            with self._lock:
                for camera_id, keys in parsed.items():
                    if camera_id in self._restored_early:
                        continue
                    if camera_id in self._dismissed or len(self._dismissed) < MAX_CAMERAS:
                        mine = self._dismissed.setdefault(camera_id, set())
                        mine.update(sorted(keys)[: max(0, MAX_PER_CAMERA - len(mine))])
                self._restored_early.clear()
        finally:
            self._loaded.set()

    def _save(self) -> None:
        """Write what is in memory, behind: changes made while a write runs
        go out together in the next one."""
        self.start_loading()
        with self._lock:
            self._dirty = True
            if self._writing:
                return
            self._writing = True
            self._idle.clear()
        try:
            threading.Thread(target=self._write, name="nw-suggestions-save", daemon=True).start()
        except Exception as error:  # kept for this session
            logger.debug("Dismissed suggestions not saved: %s", error)
            with self._lock:
                self._writing = False
                self._idle.set()

    def _write(self) -> None:
        # The file's own dismissals are merged in first, so none is lost.
        self._loaded.wait()
        while True:
            with self._lock:
                if not self._dirty:
                    self._writing = False
                    self._idle.set()
                    return
                self._dirty = False
                content = {
                    "version": _VERSION,
                    "dismissed": {
                        camera_id: sorted(keys)
                        for camera_id, keys in self._dismissed.items()
                        if keys
                    },
                }
            try:
                path = self._path()
                path.parent.mkdir(parents=True, exist_ok=True)
                temporary = path.with_suffix(".tmp")
                temporary.write_text(json.dumps(content, indent=2), encoding="utf-8")
                temporary.replace(path)
            except Exception as error:
                logger.debug("Dismissed suggestions not saved: %s", error)

    def wait_idle(self, timeout: float = 5.0) -> bool:
        """Wait until the file is read and written (tests). True when it is."""
        if self._started and not self._loaded.wait(timeout):
            return False
        return self._idle.wait(timeout)


_shared: SuggestionDismissals | None = None
_shared_lock = threading.Lock()


def shared_dismissals() -> SuggestionDismissals:
    """The desktop's one store, reading its file in the background from the
    first call."""
    global _shared
    with _shared_lock:
        if _shared is None:
            _shared = SuggestionDismissals()
            _shared.start_loading()
        return _shared
