"""After a stream switch a tile keeps the old picture until its reader finds the new ring."""

from __future__ import annotations

import os
import struct
import sys
import time
from pathlib import Path

import pytest

from neurowatch.ipc import frame_reader
from neurowatch.ipc.frame_reader import FrameReaderThread

pytestmark = pytest.mark.skipif(
    sys.platform == "win32", reason="a named section is reused, not replaced"
)


def _ring(path: Path, width: int, slot: int) -> None:
    """A new ring file at ``path`` (another inode), its newest picture in ``slot``."""
    new = path.with_suffix(".new")
    with new.open("wb") as ring:
        ring.truncate(frame_reader.TOTAL_BYTES)
        ring.write(struct.pack("<I", slot))
        ring.seek(frame_reader.HEADER_BYTES + slot * frame_reader.SLOT_SIZE)
        ring.write(struct.pack("<III", width, 2, width * 2 * 3))
    os.replace(new, path)


def test_a_replaced_ring_is_read_at_once(qtbot, monkeypatch, tmp_path) -> None:
    monkeypatch.setattr(frame_reader, "SHM_PREFIX", f"{tmp_path}/ring_")
    path = tmp_path / "ring_cam"
    _ring(path, 4, 0)
    reader = FrameReaderThread("cam", max_emit_fps=25)
    seen: list[tuple[int, float]] = []
    reader.frame_ready.connect(lambda _c, _d, w, _h, _f: seen.append((w, time.monotonic())))
    reader.start()
    try:
        qtbot.waitUntil(lambda: bool(seen), timeout=5000)
        assert seen[0][0] == 4
        switched = time.monotonic()
        _ring(path, 8, 1)
        qtbot.waitUntil(lambda: seen[-1][0] == 8, timeout=5000)
        assert seen[-1][1] - switched < 1.0
    finally:
        reader.stop()
