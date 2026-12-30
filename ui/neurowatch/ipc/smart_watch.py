"""The smart streams on the video wall: which there are, and which to draw.

A stream being made anyway, or that the user plays in its tile, is shown as it
is. One opened large is laid out by the app from its own camera tiles, the
recorder saying which cameras are forward, or shown as one video, which the
recorder then makes for as long (the setting ``ui.smartv_large``). One that is
played goes on while its page is hidden, so that it is whole when the page comes
back. It is asked while a desktop shows them (``restream.watch``), as the view
lease does for cameras (``view_lease.py``), but apart from it: a smart stream is
no camera, and a problem with one must not cost a camera its picture.
"""

from __future__ import annotations

import logging
import math
import threading
import time
from collections.abc import Callable, Iterable, Mapping

from PySide6.QtCore import Signal
from PySide6.QtWidgets import QWidget

from neurowatch.ipc.sync_client import SyncIpcClient
from neurowatch.ipc.view_lease import CLIENT_ID, LEASE_TTL_MS, RENEW_INTERVAL_S
from neurowatch.models.smart_tile import smart_scene, smart_tiles
from neurowatch.utils.threads import Worker

logger = logging.getLogger(__name__)

#: With none on screen, only to notice one another desktop switched on.
IDLE_INTERVAL_S = 10.0
#: With one opened large: how soon a camera comes forward.
OPEN_INTERVAL_S = 0.5
_PLACE_KEYS = ("page", "row", "col", "row_span", "col_span")


#: The main window among the windows asked for.
_MAIN = "main"
_View = tuple[tuple[str, ...], str | None]


def _interval(shown: tuple[str, ...], opened: str | None) -> float:
    if opened is not None:
        return OPEN_INTERVAL_S
    return RENEW_INTERVAL_S if shown else IDLE_INTERVAL_S


class SmartWatchWorker(Worker):
    """Asks for the wall's smart streams, from a background thread."""

    #: (every tile switched on, the ``generation`` they are of)
    tiles = Signal(object, int)
    #: the :class:`SmartScene` of the one opened large in the main window
    scene = Signal(object)
    #: (the same for an extra window, that window's key)
    window_scene = Signal(object, str)

    def __init__(
        self,
        endpoint: str | None,
        parent: QWidget | None = None,
        *,
        client_id: str = CLIENT_ID,
        client_factory: Callable[[], SyncIpcClient] | None = None,
    ) -> None:
        super().__init__(parent)
        self._client_id = client_id
        self._client_factory = client_factory or (lambda: SyncIpcClient(endpoint=endpoint))
        self._lock = threading.Lock()
        #: Window key -> (what is on screen there, the one laid out large). The
        #: recorder keeps one large one per client, so each window is its own.
        self._views: dict[str, _View] = {_MAIN: ((), None)}
        #: Those on screen to make a picture of though they are not played.
        self._make: frozenset[str] = frozenset()
        #: Those played in a tile, on screen or not: they go on.
        self._keep: frozenset[str] = frozenset()
        self._places: dict[str, tuple[int, ...]] = {}
        self._plays: dict[str, bool] = {}
        self._generation = 0
        self._wake = threading.Event()
        #: The worker's own: when each window was last asked for.
        self._asked: dict[str, float] = {}

    @property
    def generation(self) -> int:
        """Changes with every :meth:`place` and :meth:`play`: tiles of an
        earlier one say how they were before."""
        with self._lock:
            return self._generation

    @property
    def shown(self) -> tuple[str, ...]:
        """On screen in the main window."""
        with self._lock:
            return self._views[_MAIN][0]

    def set_shown(
        self,
        stream_ids: Iterable[str],
        opened: str | None = None,
        windows: Mapping[str, tuple[Iterable[str], str | None]] | None = None,
        make: Iterable[str] = (),
        keep: Iterable[str] = (),
    ) -> None:
        """Exactly these are on screen in the main window, and ``opened`` is
        laid out large; ``windows``: the same for each extra window with any.
        ``make``: those of them all shown large as one video. ``keep``: those
        played in a tile of any window, also of a page that is not shown.
        Sent at once. Safe from any thread."""
        views: dict[str, _View] = {_MAIN: (tuple(sorted(set(stream_ids))), opened)}
        for key, (ids, large) in (windows or {}).items():
            shown = tuple(sorted(set(ids)))
            if shown or large is not None:
                views[key] = (shown, large)
        made, kept = frozenset(make), frozenset(keep)
        with self._lock:
            if (views, made, kept) == (self._views, self._make, self._keep):
                return
            self._views, self._make, self._keep = views, made, kept
        self._wake.set()

    def place(self, places: Mapping[str, tuple[int, ...]]) -> None:
        """Save where tiles are now: stream id -> its position."""
        if not places:
            return
        with self._lock:
            self._places.update(places)
            self._generation += 1
        self._wake.set()

    def play(self, stream_id: str, on: bool) -> None:
        """Play this one in its tile from now on, or stop."""
        with self._lock:
            self._plays[stream_id] = on
            self._generation += 1
        self._wake.set()

    def refresh(self) -> None:
        """Smart streams were changed: read them now."""
        self._wake.set()

    def stop(self) -> None:
        self.requestInterruption()
        self._wake.set()
        self.wait(3000)

    def run(self) -> None:
        woken = True
        while not self.isInterruptionRequested():
            self._wake.clear()
            woken = self._wake.wait(self._turn(everything=woken))
        for key in list(self._asked):
            self._let_go(key)

    def _client(self, key: str) -> str:
        return self._client_id if key == _MAIN else f"{self._client_id}-{key}"

    def _let_go(self, key: str) -> None:
        self._asked.pop(key, None)
        self._call("restream.watch", {"client_id": self._client(key), "ids": [], "ttl_ms": 0})

    def _turn(self, *, everything: bool = True) -> float:
        """Ask for each window that is due (``everything``: for all); how long
        until the next is."""
        with self._lock:
            places, self._places = self._places, {}
            plays, self._plays = self._plays, {}
            generation, views, make = self._generation, dict(self._views), self._make
            # Asked for with the main window's, whichever window has them.
            shown, opened = views[_MAIN]
            views[_MAIN] = (tuple(sorted(self._keep.union(shown))), opened)
        if places:
            tiles = [
                {"id": stream_id, "position": dict(zip(_PLACE_KEYS, place, strict=True))}
                for stream_id, place in places.items()
            ]
            self._call("restream.place_tiles", {"tiles": tiles})
        for stream_id, on in plays.items():
            self._call("restream.play_tile", {"id": stream_id, "play": on})
        for key in self._asked.keys() - views.keys():
            self._let_go(key)  # closed, or none on screen there any more
        wait = IDLE_INTERVAL_S
        for key, (shown, opened) in views.items():
            interval = _interval(shown, opened)
            left = self._asked.get(key, -math.inf) + interval - time.monotonic()
            if everything or left <= 0:
                self._asked[key] = time.monotonic()
                self._ask(key, shown, opened, sorted(make.intersection(shown)), generation)
                left = interval
            wait = min(wait, left)
        return wait

    def _ask(
        self,
        key: str,
        shown: tuple[str, ...],
        opened: str | None,
        make: list[str],
        generation: int,
    ) -> None:
        reply = self._call(
            "restream.watch",
            {
                "client_id": self._client(key),
                "ids": list(shown),
                "open": opened,
                "make": make,
                "ttl_ms": LEASE_TTL_MS,
            },
        )
        if reply is None:
            return
        self.tiles.emit(smart_tiles(reply), generation)
        scene = smart_scene(reply)
        if scene is not None and key == _MAIN:
            self.scene.emit(scene)
        elif scene is not None:
            self.window_scene.emit(scene, key)

    def _call(self, method: str, params: dict[str, object]) -> object | None:
        try:
            reply: object = self._client_factory().call(method, params)
            return reply
        except Exception as error:
            # The recorder is away or busy: asked again on the next turn.
            logger.debug("%s failed: %s", method, error)
            return None
