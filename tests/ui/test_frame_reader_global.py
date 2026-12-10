"""Windows: frame rings of a recorder started before sign-in (session 0).

Its ``Local\\`` names are global ones, so the desktop in the user's session
opens them as ``Global\\`` names when its own session has none.
"""

from __future__ import annotations

import ctypes
import struct

from neurowatch.ipc import frame_reader as module


def _ring() -> bytearray:
    ring = bytearray(64 + 8 * 24)
    struct.pack_into("<I", ring, 0, 3)
    struct.pack_into("<III", ring, 64 + 3 * 24, 2, 2, 12)
    ring[64 + 3 * 24 + 12 : 64 + 4 * 24] = bytes(range(12))
    return ring


def test_the_global_name_of_a_ring() -> None:
    assert module.global_mapping_name("Local\\neurowatch_cam-1") == "Global\\neurowatch_cam-1"
    assert module.global_mapping_name("Local\\neurowatch_pb_abc") == "Global\\neurowatch_pb_abc"


def test_a_ring_in_the_session_is_opened_as_before(qtbot, monkeypatch) -> None:
    ring = _ring()
    looked_global: list[str] = []
    monkeypatch.setattr(module, "_IS_WINDOWS", True)
    monkeypatch.setattr(module, "_windows_mapping_exists", lambda name: True)
    monkeypatch.setattr(module, "_open_global_section", looked_global.append)
    monkeypatch.setattr(module, "SLOT_SIZE", 24)
    monkeypatch.setattr(module.mmap, "mmap", lambda *_a, **_k: _Closable(ring))
    reader = module.FrameReaderThread("cam-1")
    reader.frame_ready.connect(lambda *_a: reader._stop_event.set())
    reader.run()
    assert looked_global == []


def test_a_ring_of_a_recorder_started_before_sign_in_is_read_globally(qtbot, monkeypatch) -> None:
    ring = _ring()
    buffer = (ctypes.c_char * len(ring)).from_buffer(ring)
    released: list[bool] = []
    opened: list[str] = []

    def open_global(name: str):
        opened.append(name)
        return module.section_view(
            ctypes.addressof(buffer), len(ring), lambda: released.append(True)
        )

    def no_mmap(*_args, **_kwargs):
        raise AssertionError("CreateFileMapping cannot open a global ring outside session 0")

    monkeypatch.setattr(module, "_IS_WINDOWS", True)
    monkeypatch.setattr(module, "_windows_mapping_exists", lambda name: False)
    monkeypatch.setattr(module, "_open_global_section", open_global)
    monkeypatch.setattr(module, "SLOT_SIZE", 24)
    monkeypatch.setattr(module.mmap, "mmap", no_mmap)
    reader = module.FrameReaderThread("cam-1", max_emit_fps=5.0)
    emitted: list[tuple[object, ...]] = []

    def on_frame(*args: object) -> None:
        emitted.append(args)
        reader._stop_event.set()

    reader.frame_ready.connect(on_frame)
    reader.run()

    assert opened == ["Global\\neurowatch_cam-1"]
    assert emitted == [("cam-1", bytes(range(12)), 2, 2, "rgb")]
    assert released == [True], "unmapped when the reader stops"
    # The reader withdrew its preview limit as it does for a session ring.
    assert struct.unpack_from("<I", ring, module.PREVIEW_RATE_OFFSET)[0] == 0


def test_no_ring_anywhere_waits_for_the_recorder(qtbot, monkeypatch) -> None:
    monkeypatch.setattr(module, "_IS_WINDOWS", True)
    monkeypatch.setattr(module, "_windows_mapping_exists", lambda name: False)
    monkeypatch.setattr(module, "_open_global_section", lambda name: None)
    reader = module.FrameReaderThread("offline")
    waits: list[float] = []

    def wait(timeout: float) -> bool:
        waits.append(timeout)
        reader._stop_event.set()
        return True

    monkeypatch.setattr(reader._stop_event, "wait", wait)
    reader.run()
    assert waits == [0.5]


def test_a_section_view_reads_and_writes_like_a_mapping() -> None:
    backing = ctypes.create_string_buffer(16)
    released: list[int] = []
    view = module.section_view(ctypes.addressof(backing), 16, lambda: released.append(1))
    struct.pack_into("<I", view, 4, 0xABCD)
    assert struct.unpack_from("<I", view, 4)[0] == 0xABCD
    assert backing.raw[4:8] == struct.pack("<I", 0xABCD)
    assert view[4:6] == b"\xcd\xab" and isinstance(view[4:6], bytes)
    assert len(view) == 16
    view.close()
    view.close()
    assert released == [1], "released once"


def test_outside_windows_there_is_no_global_ring() -> None:
    if hasattr(ctypes, "WinDLL"):
        return  # Windows: exercised for real by the desktop
    assert module._open_global_section("Global\\neurowatch_cam-1") is None


class _Closable(bytearray):
    def close(self) -> None:
        pass
