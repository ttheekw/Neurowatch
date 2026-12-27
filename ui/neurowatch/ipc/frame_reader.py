"""Shared memory frame reader — runs in a QThread, emits frame_ready signal."""

from __future__ import annotations

import contextlib
import ctypes
import logging
import mmap
import os
import re
import struct
import sys
import threading
import time
from collections.abc import Callable, Iterator
from typing import Any

from PySide6.QtCore import Signal

from neurowatch.utils.threads import Worker

# Must match nw-core/src/frame.rs shm constants
SLOT_COUNT = 8
MAX_FRAME_BYTES = 3840 * 2160 * 3  # max raw RGB24 payload (3 bytes/pixel)
SLOT_HEADER_BYTES = 12  # width(4) + height(4) + data_len(4)
SLOT_SIZE = SLOT_HEADER_BYTES + MAX_FRAME_BYTES
HEADER_BYTES = 64
PREVIEW_RATE_OFFSET = 4  # optional u32 milli-FPS; 0 = unlimited
PREVIEW_FORMAT_OFFSET = 8
NV12_CAPABILITY = 0x31565559  # YUV1: explicitly negotiated, older backends ignore
NV12_SLOT_FLAG = 1 << 31
FRAME_IDENTITIES_OFFSET = HEADER_BYTES + SLOT_COUNT * SLOT_SIZE
FRAME_IDENTITY_BYTES = 16
LEGACY_TOTAL_BYTES = FRAME_IDENTITIES_OFFSET
IDENTIFIED_TOTAL_BYTES = FRAME_IDENTITIES_OFFSET + SLOT_COUNT * FRAME_IDENTITY_BYTES
FRAME_OBSERVED_OFFSET = IDENTIFIED_TOTAL_BYTES
TOTAL_BYTES = FRAME_OBSERVED_OFFSET + SLOT_COUNT * 8
DEFAULT_SHM_NAME_PREFIX = "neurowatch_"
# snapd's rules for SNAP_INSTANCE_NAME: a snap name, then an optional "_<key>".
_SNAP_NAME = re.compile(r"[a-z0-9]+(?:-[a-z0-9]+)*", re.ASCII)
_SNAP_INSTANCE_KEY = re.compile(r"[a-z0-9]{1,10}", re.ASCII)


def is_snap_instance_name(value: str) -> bool:
    """A snap name (2 to 40 of a-z, 0-9 and -, at least one letter, no hyphen at
    either end or twice in a row), optionally followed by ``_`` and an instance
    key (1 to 10 of a-z and 0-9)."""
    name, separator, key = value.partition("_")
    return (
        2 <= len(name) <= 40
        and _SNAP_NAME.fullmatch(name) is not None
        and any("a" <= char <= "z" for char in name)
        and (not separator or _SNAP_INSTANCE_KEY.fullmatch(key) is not None)
    )


def shm_name_prefix(snap_instance_name: str | None) -> str:
    """Prefix of the ring file names in /dev/shm, the same rule as the backend's
    (``nw_core::frame::shm::shm_name_prefix``).

    Strict snap confinement only allows shared memory named
    ``snap.<SNAP_INSTANCE_NAME>.*``. Not in a snap, or a malformed name: the usual
    ``neurowatch_``.
    """
    if snap_instance_name and is_snap_instance_name(snap_instance_name):
        return f"snap.{snap_instance_name}.{DEFAULT_SHM_NAME_PREFIX}"
    return DEFAULT_SHM_NAME_PREFIX


SHM_PREFIX = "/dev/shm/" + shm_name_prefix(os.environ.get("SNAP_INSTANCE_NAME"))
# Windows has no /dev/shm: the backend creates a named, pagefile-backed section.
WINDOWS_MAPPING_PREFIX = "Local\\neurowatch_"
_IS_WINDOWS = sys.platform == "win32"
logger = logging.getLogger(__name__)


class _RingWishes:
    """What the readers of one ring want of it. A ring has room for one wish,
    and a camera can be on two walls of the app: they ask for the fastest rate
    any of them wants (each keeps to its own), and for NV12 only if all of
    them read it. One that stops takes only its own wish along."""

    def __init__(self) -> None:
        self._lock = threading.Lock()
        self._by_ring: dict[str, dict[object, tuple[int, bool]]] = {}

    def ask(self, ring: str, reader: object, rate: int, nv12: bool) -> tuple[int, int]:
        """``reader``'s wish now; what the ring is to say for all of them."""
        with self._lock:
            wishes = self._by_ring.setdefault(ring, {})
            wishes[reader] = (rate, nv12)
            return self._together(wishes)

    def withdraw(self, ring: str, reader: object) -> tuple[int, int]:
        with self._lock:
            wishes = self._by_ring.get(ring, {})
            wishes.pop(reader, None)
            if not wishes:
                self._by_ring.pop(ring, None)
            return self._together(wishes)

    @staticmethod
    def _together(wishes: dict[object, tuple[int, bool]]) -> tuple[int, int]:
        if not wishes:
            return 0, 0
        rates = [rate for rate, _nv12 in wishes.values()]
        fastest = 0 if 0 in rates else max(rates)  # 0: no limit
        return fastest, NV12_CAPABILITY if all(nv12 for _rate, nv12 in wishes.values()) else 0


_wishes = _RingWishes()


def frame_identity(ring: mmap.mmap | bytes | bytearray, slot: int) -> tuple[int, int]:
    """Read an optional per-slot identity; older rings have no trailer."""
    at = FRAME_IDENTITIES_OFFSET + slot * FRAME_IDENTITY_BYTES
    if slot < 0 or slot >= SLOT_COUNT or len(ring) < at + FRAME_IDENTITY_BYTES:
        return (0, 0)
    return struct.unpack_from("<Qq", ring, at)


def frame_observed_us(ring: mmap.mmap | bytes | bytearray, slot: int) -> int:
    """Optional node receipt clock; legacy and playback rings use zero."""
    at = FRAME_OBSERVED_OFFSET + slot * 8
    if slot < 0 or slot >= SLOT_COUNT or len(ring) < at + 8:
        return 0
    return int(struct.unpack_from("<q", ring, at)[0])


def windows_mapping_name(key: str) -> str:
    """Kernel object name of a backend frame ring on Windows."""
    return f"{WINDOWS_MAPPING_PREFIX}{key}"


def _windows_mapping_exists(name: str) -> bool:
    """True when the backend has created the named section.

    ``mmap.mmap(-1, ..., tagname=...)`` creates a missing section, so probe with
    ``OpenFileMappingW`` first to keep "backend not streaming yet" distinguishable.
    """
    import ctypes
    from ctypes import wintypes

    kernel32 = ctypes.WinDLL("kernel32", use_last_error=True)  # type: ignore[attr-defined,unused-ignore]
    kernel32.OpenFileMappingW.argtypes = [wintypes.DWORD, wintypes.BOOL, wintypes.LPCWSTR]
    kernel32.OpenFileMappingW.restype = wintypes.HANDLE
    kernel32.CloseHandle.argtypes = [wintypes.HANDLE]
    file_map_read = 0x0004
    handle = kernel32.OpenFileMappingW(file_map_read, False, name)
    if not handle:
        return False
    kernel32.CloseHandle(handle)
    return True


def global_mapping_name(name: str) -> str:
    """The same ring in the global namespace (``Global\\neurowatch_{key}``).

    A recorder started by Windows before anyone signed in ("Record from boot")
    runs in session 0, whose ``Local\\`` names are global ones: the desktop app
    in the user's session finds its rings there.
    """
    return "Global\\" + name.removeprefix("Local\\")


def section_view(address: int, length: int, release: Callable[[], None]) -> Any:
    """``length`` bytes of mapped memory at ``address`` read and written as an
    ``mmap`` is (``struct`` packing, slices as bytes, ``len``); ``close()``
    calls ``release`` once, after which the view must not be used."""

    class _SectionView(ctypes.c_char * length):  # type: ignore[misc]
        _release: Callable[[], None] | None = None

        def close(self) -> None:
            done, self._release = self._release, None
            if done is not None:
                done()

    view = _SectionView.from_address(address)
    view._release = release
    return view


def _open_global_section(name: str) -> Any | None:
    """Map a ring in the global namespace for reading and writing; None when
    there is none (or this is not Windows).

    ``mmap(tagname=...)`` cannot open it: it calls ``CreateFileMappingW``, which
    outside session 0 needs a privilege for a global name even when the
    section exists. ``OpenFileMappingW`` does not.
    """
    if not hasattr(ctypes, "WinDLL"):
        return None
    from ctypes import wintypes

    kernel32 = ctypes.WinDLL("kernel32", use_last_error=True)  # type: ignore[attr-defined,unused-ignore]
    kernel32.OpenFileMappingW.argtypes = [wintypes.DWORD, wintypes.BOOL, wintypes.LPCWSTR]
    kernel32.OpenFileMappingW.restype = wintypes.HANDLE
    kernel32.MapViewOfFile.argtypes = [
        wintypes.HANDLE,
        wintypes.DWORD,
        wintypes.DWORD,
        wintypes.DWORD,
        ctypes.c_size_t,
    ]
    kernel32.MapViewOfFile.restype = ctypes.c_void_p
    kernel32.UnmapViewOfFile.argtypes = [ctypes.c_void_p]
    kernel32.CloseHandle.argtypes = [wintypes.HANDLE]
    access = 0x0004 | 0x0002  # FILE_MAP_READ | FILE_MAP_WRITE
    handle = kernel32.OpenFileMappingW(access, False, name)
    if not handle:
        error = ctypes.get_last_error()  # type: ignore[attr-defined,unused-ignore]
        if error == 2:  # ERROR_FILE_NOT_FOUND
            return None
        raise OSError(f"{name} could not be opened (Windows error {error})")
    for length in (TOTAL_BYTES, IDENTIFIED_TOTAL_BYTES, LEGACY_TOTAL_BYTES):
        address = kernel32.MapViewOfFile(handle, access, 0, 0, length)
        if address:

            def release(address: int = address) -> None:
                kernel32.UnmapViewOfFile(address)
                kernel32.CloseHandle(handle)

            return section_view(address, length, release)
    kernel32.CloseHandle(handle)
    raise OSError(f"{name} could not be mapped")


# A Windows ring is a SEC_RESERVE section: the recorder creates the named section,
# then gives memory (commits) to the header, each slot's header and the identities
# at the end, in that order (``shm/ring_buffer.rs`` ``ShmRingBufferWriter::create``).
# Reading a page that has no memory yet is an access violation that ends the whole
# app, not a Python exception, and a reader waiting for a camera can open the
# section in that instant. A ring is therefore read only once those pages have
# memory; until then it counts as not created yet. Memory once given stays for the
# section's life, and a slot's pictures get theirs before they are published.
_MEM_COMMIT = 0x1000


class _RegionInfo(ctypes.Structure):
    """``MEMORY_BASIC_INFORMATION`` (64-bit layout)."""

    _fields_ = [
        ("BaseAddress", ctypes.c_void_p),
        ("AllocationBase", ctypes.c_void_p),
        ("AllocationProtect", ctypes.c_uint32),
        ("PartitionId", ctypes.c_uint16),
        ("RegionSize", ctypes.c_size_t),
        ("State", ctypes.c_uint32),
        ("Protect", ctypes.c_uint32),
        ("Type", ctypes.c_uint32),
    ]


RegionQuery = Callable[[int], tuple[int, int, int] | None]


def _windows_region_query() -> RegionQuery | None:
    """``VirtualQuery`` as ``address -> (region start, region size, state)``;
    None where there is none (not Windows)."""
    if not hasattr(ctypes, "WinDLL"):
        return None
    kernel32 = ctypes.WinDLL("kernel32", use_last_error=True)  # type: ignore[attr-defined,unused-ignore]
    kernel32.VirtualQuery.argtypes = [
        ctypes.c_void_p,
        ctypes.POINTER(_RegionInfo),
        ctypes.c_size_t,
    ]
    kernel32.VirtualQuery.restype = ctypes.c_size_t

    def query(address: int) -> tuple[int, int, int] | None:
        info = _RegionInfo()
        if not kernel32.VirtualQuery(address, ctypes.byref(info), ctypes.sizeof(info)):
            return None
        return (info.BaseAddress or 0, info.RegionSize, info.State)

    return query


def _ring_address(ring: Any) -> int:
    """Address of a mapped ring: a section view (ctypes array) or an ``mmap``."""
    if isinstance(ring, ctypes.Array):
        return ctypes.addressof(ring)
    holder = ctypes.c_char.from_buffer(ring)
    try:
        return ctypes.addressof(holder)
    finally:
        del holder  # release the export, or closing the mmap would fail


def _ring_read_ranges(length: int) -> list[tuple[int, int]]:
    """Byte ranges of a ``length``-byte ring that a reader touches before any
    picture: the header, each slot's header, and the identities at the end."""
    ranges = [(0, HEADER_BYTES)]
    ranges += [
        (HEADER_BYTES + slot * SLOT_SIZE, HEADER_BYTES + slot * SLOT_SIZE + SLOT_HEADER_BYTES)
        for slot in range(SLOT_COUNT)
    ]
    if length > FRAME_IDENTITIES_OFFSET:
        ranges.append((FRAME_IDENTITIES_OFFSET, length))
    return [(start, min(end, length)) for start, end in ranges if start < length]


def ring_has_memory(ring: Any, query: RegionQuery | None = None) -> bool:
    """True when every page a reader touches before any picture has memory.

    ``query`` defaults to ``VirtualQuery``; where there is none (not Windows) a
    ring always has its memory."""
    query = query or _windows_region_query()
    if query is None:
        return True
    address = _ring_address(ring)
    for start, end in _ring_read_ranges(len(ring)):
        at, stop = address + start, address + end
        while at < stop:
            region = query(at)
            if region is None:
                return False
            base, size, state = region
            if state != _MEM_COMMIT or size <= 0:
                return False
            at = base + size
    return True


class FrameReaderThread(Worker):
    """Copy the latest negotiated RGB24/NV12 frame from shared memory.

    RGB remains the default. Only a GPU-capable wall requests NV12, whose
    colour descriptor travels with each frame so queued format changes are safe.
    """

    # cam_id, pixel_data, width, height, format ("rgb" or "nv12:<descriptor>")
    frame_ready = Signal(str, bytes, int, int, str)
    # Same atomic delivery, plus the shared stream sequence and UTC capture time.
    identified_frame_ready = Signal(str, bytes, int, int, str, object, object, object)

    def __init__(self, cam_id: str, max_emit_fps: float | None = None, parent=None) -> None:
        super().__init__(parent)
        self._cam_id = cam_id
        self._stop_event = threading.Event()
        self._had_error = False
        self._accept_nv12 = False
        self._max_emit_fps = max_emit_fps
        self._emit_interval = 0.0
        self._poll_interval_ms = 16
        self._next_emit_ts = 0.0
        self.set_max_emit_fps(max_emit_fps)

    # How often (seconds) to check whether the SHM file has been replaced
    # by the backend restarting a pipeline: a camera made full screen shows
    # its old picture until this notices. One os.stat (about 2 us).
    _INODE_CHECK_INTERVAL = 0.1

    def run(self) -> None:
        shm_path = (
            windows_mapping_name(self._cam_id) if _IS_WINDOWS else f"{SHM_PREFIX}{self._cam_id}"
        )
        last_slot = -1
        _first_frame = True
        _shm_was_open = False

        logger.debug("Frame reader thread starting for cam_id=%s", self._cam_id)

        while not self._stop_event.is_set():
            try:
                with self._open_ring(shm_path) as (mm, our_ino):
                    _next_inode_check = time.monotonic() + self._INODE_CHECK_INTERVAL
                    requested_preview_rate = None
                    requested_format = None
                    if not _shm_was_open:
                        logger.debug(
                            "SHM opened successfully for cam_id=%s at %s",
                            self._cam_id,
                            shm_path,
                        )
                        _shm_was_open = True
                    try:
                        while not self._stop_event.is_set():
                            # Periodically check if the backend has replaced the
                            # SHM file (new pipeline = new inode).  If so, exit
                            # the inner loop so the outer loop re-opens the file.
                            now = time.monotonic()
                            if our_ino is not None and now >= _next_inode_check:
                                _next_inode_check = now + self._INODE_CHECK_INTERVAL
                                try:
                                    if os.stat(shm_path).st_ino != our_ino:
                                        logger.debug(
                                            "SHM replaced for cam_id=%s, reopening",
                                            self._cam_id,
                                        )
                                        break  # exit inner loop → outer loop reopens
                                except OSError:
                                    break  # path gone, let outer loop handle it

                            # Update from the reader thread, including after a
                            # ring replacement. The backend can skip RGB conversion
                            # and SHM copies before an off-page frame is produced.
                            fps = self._max_emit_fps
                            preview_rate = (
                                0
                                if fps is None or fps <= 0
                                else min(120_000, max(1, round(fps * 1000)))
                            )
                            preview_rate, capability = _wishes.ask(
                                shm_path, self, preview_rate, self._accept_nv12
                            )
                            if preview_rate != requested_preview_rate:
                                struct.pack_into("<I", mm, PREVIEW_RATE_OFFSET, preview_rate)
                                requested_preview_rate = preview_rate
                            if capability != requested_format:
                                struct.pack_into("<I", mm, PREVIEW_FORMAT_OFFSET, capability)
                                requested_format = capability
                            write_idx = struct.unpack_from("<I", mm, 0)[0]
                            if write_idx != last_slot:
                                slot_offset = HEADER_BYTES + write_idx * SLOT_SIZE
                                width = struct.unpack_from("<I", mm, slot_offset)[0]
                                height = struct.unpack_from("<I", mm, slot_offset + 4)[0]
                                data_len = struct.unpack_from("<I", mm, slot_offset + 8)[0]
                                nv12 = bool(data_len & NV12_SLOT_FLAG)
                                data_len &= ~NV12_SLOT_FLAG

                                if (
                                    data_len > 0
                                    and data_len <= MAX_FRAME_BYTES
                                    and width > 0
                                    and height > 0
                                ):
                                    now_emit = time.monotonic()
                                    if self._emit_interval > 0.0 and now_emit < self._next_emit_ts:
                                        self._stop_event.wait(self._poll_interval_ms / 1000)
                                        continue
                                    data_start = slot_offset + SLOT_HEADER_BYTES
                                    # Own one packed frame independently of the ring.
                                    # NV12 stays YUV until the GPU texture shader.
                                    pixel_format = "rgb"
                                    if nv12:
                                        expected = width * height + 2 * ((width + 1) // 2) * (
                                            (height + 1) // 2
                                        )
                                        descriptor = struct.unpack_from("<I", mm, data_start)[0]
                                        if (
                                            not self._accept_nv12
                                            or data_len != expected + 4
                                            or descriptor & ~0x73
                                            or descriptor & 3 not in (1, 2, 3)
                                        ):
                                            last_slot = write_idx
                                            self._stop_event.wait(self._poll_interval_ms / 1000)
                                            continue
                                        pixel_format = f"nv12:{descriptor}"
                                        data_start += 4
                                        data_len -= 4
                                    elif data_len != width * height * 3:
                                        last_slot = write_idx
                                        self._stop_event.wait(self._poll_interval_ms / 1000)
                                        continue
                                    raw = mm[data_start : data_start + data_len]
                                    if _first_frame:
                                        logger.info(
                                            "First frame received for cam_id=%s (%dx%d)",
                                            self._cam_id,
                                            width,
                                            height,
                                        )
                                        _first_frame = False
                                    # Do not consume a slot until it is emitted.
                                    # Keep a cadence rather than adding polling
                                    # jitter to every frame's throttle deadline.
                                    last_slot = write_idx
                                    if self._next_emit_ts == 0.0:
                                        self._next_emit_ts = now_emit + self._emit_interval
                                    else:
                                        self._next_emit_ts = max(
                                            now_emit,
                                            self._next_emit_ts + self._emit_interval,
                                        )
                                    self.frame_ready.emit(
                                        self._cam_id, raw, width, height, pixel_format
                                    )
                                    seq, capture_us = frame_identity(mm, write_idx)
                                    self.identified_frame_ready.emit(
                                        self._cam_id,
                                        raw,
                                        width,
                                        height,
                                        pixel_format,
                                        seq,
                                        capture_us,
                                        frame_observed_us(mm, write_idx),
                                    )
                            self._stop_event.wait(self._poll_interval_ms / 1000)
                    finally:
                        # Release the request if the reader stops or changes rings.
                        preview_rate, capability = _wishes.withdraw(shm_path, self)
                        struct.pack_into("<I", mm, PREVIEW_RATE_OFFSET, preview_rate)
                        struct.pack_into("<I", mm, PREVIEW_FORMAT_OFFSET, capability)
                        mm.close()
                        self._had_error = False
            except FileNotFoundError:
                if _shm_was_open:
                    logger.info(
                        "SHM file unavailable for cam_id=%s (pipeline stopped/restarting)",
                        self._cam_id,
                    )
                    _shm_was_open = False
                self._stop_event.wait(0.5)  # pipeline not started yet — retry
            except Exception as e:
                if not self._had_error:
                    logger.warning(
                        "Frame reader error for %s: %s; retrying",
                        self._cam_id,
                        e,
                    )
                    self._had_error = True
                self._stop_event.wait(0.25)

        logger.debug("Frame reader thread stopping for cam_id=%s", self._cam_id)

    @staticmethod
    @contextlib.contextmanager
    def _open_ring(path: str) -> Iterator[tuple[mmap.mmap, int | None]]:
        """Map a frame ring; yields the mapping and its inode (``None`` on Windows).

        A Windows named section is shared by every writer for the same key, so a
        restarted pipeline reuses it and no replacement check is needed.
        """
        if _IS_WINDOWS:
            if not _windows_mapping_exists(path):
                # The recorder may run in session 0 (started before sign-in).
                section = _open_global_section(global_mapping_name(path))
                if section is None:
                    raise FileNotFoundError(path)
                if not ring_has_memory(section):
                    section.close()
                    raise FileNotFoundError(path)  # still being set up: retry
                yield section, None
                return
            # ``tagname`` exists only in the Windows stubs.
            try:
                ring = mmap.mmap(-1, TOTAL_BYTES, tagname=path)  # type: ignore[call-arg,unused-ignore]
            except OSError:
                try:
                    ring = mmap.mmap(-1, IDENTIFIED_TOTAL_BYTES, tagname=path)  # type: ignore[call-arg,unused-ignore]
                except OSError:
                    ring = mmap.mmap(-1, LEGACY_TOTAL_BYTES, tagname=path)  # type: ignore[call-arg,unused-ignore]
            if not ring_has_memory(ring):
                ring.close()
                raise FileNotFoundError(path)  # still being set up: retry
            yield ring, None
            return
        with open(path, "r+b") as f:
            stat = os.fstat(f.fileno())
            length = (
                min(stat.st_size, TOTAL_BYTES)
                if stat.st_size >= LEGACY_TOTAL_BYTES
                else TOTAL_BYTES
            )
            yield mmap.mmap(f.fileno(), length), stat.st_ino

    def stop(self) -> None:
        # A stop immediately after start() must not be undone by run() starting.
        self._stop_event.set()
        self.wait()

    def set_accept_nv12(self, enabled: bool) -> None:
        """Enable only after the GUI has validated its GPU rendering support."""
        self._accept_nv12 = enabled

    def set_max_emit_fps(self, value: float | None) -> None:
        self._max_emit_fps = value
        self._next_emit_ts = 0.0
        if value is None or value <= 0:
            self._emit_interval = 0.0
            self._poll_interval_ms = 16
            return
        self._emit_interval = 1.0 / value
        # Poll around 2x target FPS for responsiveness without busy looping.
        self._poll_interval_ms = max(8, min(120, int(500.0 / value)))
