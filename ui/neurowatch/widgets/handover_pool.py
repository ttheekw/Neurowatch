"""Running readers of cameras on their way to another wall.

Applying a saved layout moves many cameras between the main wall and the
extra windows at once. Each wall first hands over the cameras that leave it
(``VideoWallWidget.hand_over``) into one pool; each wall then takes the
cameras it gets (``take``) right before it lists them (``adopt``). So every
moving camera's reader and last picture is in exactly one place at a time,
and no tile opens blank.
"""

from __future__ import annotations

import logging
from collections.abc import Iterable

from neurowatch.widgets.video_wall import CameraHandover

logger = logging.getLogger(__name__)


def stop_readers(handover: CameraHandover) -> list[str]:
    """Stop the readers of ``handover`` after the wall it went to failed to
    take it. Returns their cameras; whichever wall lists them next starts a
    fresh reader."""
    stopped = sorted(handover.readers)
    for cam_id in stopped:
        handover.readers[cam_id].stop()
    if stopped:
        logger.warning("Stopping readers no wall took: %s", ", ".join(stopped))
    return stopped


class HandoverPool:
    """Readers, last pictures and states handed over, by camera."""

    def __init__(self) -> None:
        self._pool = CameraHandover()

    def add(self, handover: CameraHandover) -> None:
        pool = self._pool
        for cam_id, reader in handover.readers.items():
            previous = pool.readers.get(cam_id)
            if previous is not None and previous is not reader:
                previous.stop()  # never two readers for one camera
            pool.readers[cam_id] = reader
        pool.frames.update(handover.frames)
        pool.statuses.update(handover.statuses)
        pool.identities.update(handover.identities)

    def take(self, cam_ids: Iterable[str]) -> CameraHandover:
        """What the pool holds of ``cam_ids``, taken out of it."""
        pool = self._pool
        taken = CameraHandover()
        for cam_id in set(cam_ids):
            if (reader := pool.readers.pop(cam_id, None)) is not None:
                taken.readers[cam_id] = reader
            if (frame := pool.frames.pop(cam_id, None)) is not None:
                taken.frames[cam_id] = frame
            if (status := pool.statuses.pop(cam_id, None)) is not None:
                taken.statuses[cam_id] = status
            if (identity := pool.identities.pop(cam_id, None)) is not None:
                taken.identities[cam_id] = identity
        return taken

    @property
    def camera_ids(self) -> set[str]:
        """Cameras whose reader is still in the pool."""
        return set(self._pool.readers)

    def stop_rest(self) -> list[str]:
        """Stop the readers nobody took (there should be none) and empty the pool."""
        left = sorted(self._pool.readers)
        if left:
            logger.warning("Stopping readers no wall took: %s", ", ".join(left))
        for reader in self._pool.readers.values():
            reader.stop()
        self._pool = CameraHandover()
        return left
