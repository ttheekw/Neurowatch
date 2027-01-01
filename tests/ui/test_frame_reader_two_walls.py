"""One camera on two walls of the app: its ring has room for one wish, and the
wall that asked last must not slow the other one down (2026-12-27: SMARTV open
large in one window fell from 15 to 2 pictures a second)."""

from __future__ import annotations

import struct
import threading

import pytest

from neurowatch.ipc import frame_reader as module


class _Ring(bytearray):
    def close(self) -> None:
        pass


@pytest.fixture
def ring(monkeypatch, tmp_path) -> _Ring:
    """The ring of "cam", without pictures."""
    ring = _Ring(64 + 8 * 24)
    (tmp_path / "cam").touch()
    monkeypatch.setattr(module, "SHM_PREFIX", str(tmp_path) + "/")
    monkeypatch.setattr(module.mmap, "mmap", lambda *_a, **_k: ring)
    return ring


def _asked(ring: _Ring) -> tuple[int, bool]:
    rate = struct.unpack_from("<I", ring, module.PREVIEW_RATE_OFFSET)[0]
    capability = struct.unpack_from("<I", ring, module.PREVIEW_FORMAT_OFFSET)[0]
    return rate, capability == module.NV12_CAPABILITY


class _Reading:
    """A reader on a thread of its own, as in the app."""

    def __init__(self, fps: float | None, nv12: bool = True) -> None:
        self.reader = module.FrameReaderThread("cam", max_emit_fps=fps)
        self.reader.set_accept_nv12(nv12)
        self.thread = threading.Thread(target=self.reader.run, daemon=True)
        self.thread.start()

    def stop(self) -> None:
        self.reader._stop_event.set()
        self.thread.join(5)
        assert not self.thread.is_alive()


@pytest.mark.parametrize("order", [(15, 2), (2, 15)])
def test_the_faster_of_two_walls_is_asked_for_whoever_came_last(qtbot, ring, order) -> None:
    first, second = (_Reading(fps) for fps in order)
    try:
        qtbot.waitUntil(lambda: _asked(ring) == (15_000, True))
        qtbot.wait(300)  # neither writes its own again
        assert _asked(ring) == (15_000, True)
        slow = first if order[0] == 2 else second
        fast = second if slow is first else first
        fast.reader.set_max_emit_fps(4)
        qtbot.waitUntil(lambda: _asked(ring) == (4_000, True))
    finally:
        first.stop()
        second.stop()
    assert _asked(ring) == (0, False), "nothing asked for once nobody reads"


def test_one_that_stops_leaves_the_others_wish(qtbot, ring) -> None:
    stays = _Reading(4)
    try:
        # It has asked before the other one comes: its thread may start late.
        qtbot.waitUntil(lambda: _asked(ring) == (4_000, True))
        goes = _Reading(15)
        qtbot.waitUntil(lambda: _asked(ring) == (15_000, True))
        goes.stop()
        assert _asked(ring) == (4_000, True), "not without a limit, and still NV12"
    finally:
        stays.stop()


def test_no_limit_and_rgb_win_over_the_other_walls_wish(qtbot, ring) -> None:
    plain, limited = _Reading(None, nv12=False), _Reading(4)
    try:
        qtbot.waitUntil(lambda: _asked(ring) == (0, False))
        qtbot.wait(300)
        assert _asked(ring) == (0, False)
        plain.stop()
        assert _asked(ring) == (4_000, True)
    finally:
        limited.stop()
