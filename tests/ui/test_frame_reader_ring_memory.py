"""Windows: a ring is read only once the recorder has given its pages memory.

The recorder creates a named SEC_RESERVE section and commits the header, each
slot's header and the identities a moment later. Reading a page without memory
is an access violation that ends the app (seen on a Windows PC: the app's
``mmap`` read of such a section exits with 0xC0000005), so a reader that opens a
ring in that instant must treat it as not created yet and retry.
"""

from __future__ import annotations

import ctypes
import struct

import pytest

from neurowatch.ipc import frame_reader as module

PAGE = 16  # a tiny page, so a small test ring has many


def _ring() -> bytearray:
    ring = bytearray(64 + 8 * 24)
    struct.pack_into("<I", ring, 0, 3)
    struct.pack_into("<III", ring, 64 + 3 * 24, 2, 2, 12)
    ring[64 + 3 * 24 + 12 : 64 + 4 * 24] = bytes(range(12))
    return ring


class _Closable(bytearray):
    closes = 0

    def close(self) -> None:
        type(self).closes += 1


def _query_for(ring: bytearray, without_memory: set[int]):
    """VirtualQuery over ``ring`` in PAGE-byte pages; pages listed have none."""
    base = ctypes.addressof(ctypes.c_char.from_buffer(ring))

    def query(address: int):
        page = (address - base) // PAGE
        if not 0 <= page * PAGE < len(ring):
            return None
        state = 0x2000 if page in without_memory else module._MEM_COMMIT
        return (base + page * PAGE, PAGE, state)

    return query


def test_the_ranges_read_before_any_picture() -> None:
    full = module._ring_read_ranges(module.TOTAL_BYTES)
    assert full[0] == (0, module.HEADER_BYTES)
    assert full[1:9] == [
        (
            module.HEADER_BYTES + slot * module.SLOT_SIZE,
            module.HEADER_BYTES + slot * module.SLOT_SIZE + module.SLOT_HEADER_BYTES,
        )
        for slot in range(module.SLOT_COUNT)
    ]
    assert full[9] == (module.FRAME_IDENTITIES_OFFSET, module.TOTAL_BYTES)
    # An older recorder's ring has no identities: nothing past its end is asked for.
    legacy = module._ring_read_ranges(module.LEGACY_TOTAL_BYTES)
    assert len(legacy) == 9
    assert all(end <= module.LEGACY_TOTAL_BYTES for _start, end in legacy)


@pytest.mark.parametrize(
    "missing",
    [
        {0},  # the header
        {(64 + 5 * 24) // PAGE},  # a slot's header
        {(64 + 5 * 24 + 11) // PAGE},  # the second page of a slot header across a page edge
    ],
)
def test_a_ring_without_memory_where_it_is_read_is_not_ready(monkeypatch, missing) -> None:
    monkeypatch.setattr(module, "SLOT_SIZE", 24)
    ring = _ring()
    assert not module.ring_has_memory(ring, _query_for(ring, missing))


def test_a_ring_with_its_memory_is_ready(monkeypatch) -> None:
    monkeypatch.setattr(module, "SLOT_SIZE", 64)
    ring = bytearray(64 + 8 * 64)
    assert module.ring_has_memory(ring, _query_for(ring, set()))
    # Picture bytes are not checked: a slot's pictures get memory before they are
    # published. A page holding only picture bytes may still have none.
    read = module._ring_read_ranges(len(ring))
    picture_only = [
        page
        for page in range(len(ring) // PAGE)
        if not any(start < (page + 1) * PAGE and page * PAGE < end for start, end in read)
    ]
    assert picture_only
    assert module.ring_has_memory(ring, _query_for(ring, set(picture_only)))


def test_an_unanswered_query_is_not_ready(monkeypatch) -> None:
    monkeypatch.setattr(module, "SLOT_SIZE", 24)
    assert not module.ring_has_memory(_ring(), lambda _address: None)


def test_a_section_view_is_checked_at_its_own_address(monkeypatch) -> None:
    monkeypatch.setattr(module, "SLOT_SIZE", 24)
    ring = _ring()
    buffer = (ctypes.c_char * len(ring)).from_buffer(ring)
    view = module.section_view(ctypes.addressof(buffer), len(ring), lambda: None)
    assert module.ring_has_memory(view, _query_for(ring, set()))
    assert not module.ring_has_memory(view, _query_for(ring, {0}))


def test_without_virtual_query_a_ring_has_its_memory(monkeypatch) -> None:
    monkeypatch.setattr(module, "_windows_region_query", lambda: None)
    assert module.ring_has_memory(_ring())


def test_the_reader_retries_a_ring_still_being_set_up(qtbot, monkeypatch) -> None:
    rings: list[_Closable] = []
    answers = iter([False, True])

    def fake_mmap(*_args, **_kwargs):
        rings.append(_Closable(_ring()))
        return rings[-1]

    monkeypatch.setattr(module, "_IS_WINDOWS", True)
    monkeypatch.setattr(module, "_windows_mapping_exists", lambda name: True)
    monkeypatch.setattr(module, "SLOT_SIZE", 24)
    monkeypatch.setattr(module.mmap, "mmap", fake_mmap)
    monkeypatch.setattr(module, "ring_has_memory", lambda ring: next(answers))
    _Closable.closes = 0
    reader = module.FrameReaderThread("cam-1")
    emitted: list[tuple[object, ...]] = []

    def on_frame(*args: object) -> None:
        emitted.append(args)
        reader._stop_event.set()

    reader.frame_ready.connect(on_frame)
    reader.run()

    assert len(rings) == 2, "the ring still being set up was opened again later"
    assert emitted == [("cam-1", bytes(range(12)), 2, 2, "rgb")]
    assert _Closable.closes == 2  # the one not ready, then the one read


def test_a_global_ring_still_being_set_up_is_closed_and_retried(qtbot, monkeypatch) -> None:
    ring = _ring()
    buffer = (ctypes.c_char * len(ring)).from_buffer(ring)
    released: list[bool] = []
    answers = iter([False, True])

    def open_global(name: str):
        return module.section_view(
            ctypes.addressof(buffer), len(ring), lambda: released.append(True)
        )

    monkeypatch.setattr(module, "_IS_WINDOWS", True)
    monkeypatch.setattr(module, "_windows_mapping_exists", lambda name: False)
    monkeypatch.setattr(module, "_open_global_section", open_global)
    monkeypatch.setattr(module, "SLOT_SIZE", 24)
    monkeypatch.setattr(module, "ring_has_memory", lambda ring: next(answers))
    reader = module.FrameReaderThread("cam-1")
    emitted: list[tuple[object, ...]] = []

    def on_frame(*args: object) -> None:
        emitted.append(args)
        reader._stop_event.set()

    reader.frame_ready.connect(on_frame)
    reader.run()

    assert emitted == [("cam-1", bytes(range(12)), 2, 2, "rgb")]
    assert released == [True, True]
