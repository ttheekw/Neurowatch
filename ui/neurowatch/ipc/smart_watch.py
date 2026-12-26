"""The smart streams on the video wall: which there are, and which to draw.

A stream being made for a player is shown as it is. One opened large that is
not is laid out by the app from its own camera tiles; the recorder says which
cameras are forward. It is asked while a desktop shows them (``restream.watch``),
as the view lease does for cameras (``view_lease.py``), but apart from it: a
smart stream is no camera, and a problem with one must not cost a camera its
picture.
"""

from __future__ import annotations

import logging
import threading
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


class SmartWatchWorker(Worker):
    """Asks for the wall's smart streams, from a background thread."""

    #: (every tile switched on, the ``generation`` they are of)
    tiles = Signal(object, int)
    #: the :class:`SmartScene` of the one opened large
    scene = Signal(object)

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
        self._shown: tuple[str, ...] = ()
        self._open: str | None = None
        self._places: dict[str, tuple[int, ...]] = {}
        self._generation = 0
        self._wake = threading.Event()

    @property
    def generation(self) -> int:
        """Changes with every :meth:`place`: tiles of an earlier one say where
        they were before."""
        with self._lock:
            return self._generation

    @property
    def shown(self) -> tuple[str, ...]:
        with self._lock:
            return self._shown

    def set_shown(self, stream_ids: Iterable[str], opened: str | None = None) -> None:
        """Exactly these are on screen, and ``opened`` is laid out large; sent
        at once. Safe from any thread."""
        shown = tuple(sorted(set(stream_ids)))
        with self._lock:
            if (shown, opened) == (self._shown, self._open):
                return
            self._shown, self._open = shown, opened
        self._wake.set()

    def place(self, places: Mapping[str, tuple[int, ...]]) -> None:
        """Save where tiles are now: stream id -> its position."""
        if not places:
            return
        with self._lock:
            self._places.update(places)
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
        while not self.isInterruptionRequested():
            self._wake.clear()
            self._wake.wait(self._turn())
        self._call("restream.watch", {"client_id": self._client_id, "ids": [], "ttl_ms": 0})

    def _turn(self) -> float:
        """Ask once; how long until the next time."""
        with self._lock:
            places, self._places = self._places, {}
            generation, shown, opened = self._generation, self._shown, self._open
        if places:
            tiles = [
                {"id": stream_id, "position": dict(zip(_PLACE_KEYS, place, strict=True))}
                for stream_id, place in places.items()
            ]
            self._call("restream.place_tiles", {"tiles": tiles})
        reply = self._call(
            "restream.watch",
            {
                "client_id": self._client_id,
                "ids": list(shown),
                "open": opened,
                "ttl_ms": LEASE_TTL_MS,
            },
        )
        if reply is not None:
            self.tiles.emit(smart_tiles(reply), generation)
            scene = smart_scene(reply)
            if scene is not None:
                self.scene.emit(scene)
        if opened is not None:
            return OPEN_INTERVAL_S
        return RENEW_INTERVAL_S if shown else IDLE_INTERVAL_S

    def _call(self, method: str, params: dict[str, object]) -> object | None:
        try:
            reply: object = self._client_factory().call(method, params)
            return reply
        except Exception as error:
            # The recorder is away or busy: asked again on the next turn.
            logger.debug("%s failed: %s", method, error)
            return None
