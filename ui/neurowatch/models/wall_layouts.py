"""Saved wall layouts: the whole desktop wall under a name (``wall-layouts.json``).

A layout holds the main wall (its grid, every tile's place and size, the page
shown, auto-scroll) and every extra window (as ``desktop.windows`` keeps one:
grid, tiles, page, cycling, screen, place, size and state). The file also
keeps which layout was applied or saved last (``current``) and the alarm view
settings (``alarm_view``, see ``models.alarm_view``).

The desktop app owns this file; the recorder never reads it, and
``config.json`` gains nothing. It lives beside ``config.json``
(``layouts_path``) and is written atomically, readable by its owner only.

Reading is lenient, so a hand-edited, damaged or newer file never stops the
app: a layout that is not understood is left out, and a file written by a
newer NeuroWatch (``version`` above ``FILE_VERSION``) can be used but not
changed here (``read_only``), so this version never drops what it does not
know. A file that cannot be read at all is kept aside as ``.bad`` by the next
save.

``plan_apply`` turns a layout and today's cameras and windows into an
``ApplyPlan``: which wall or window shows each camera, and where. No Qt here.
"""

from __future__ import annotations

import json
import logging
import math
import os
import unicodedata
from collections.abc import Iterable, Mapping, Sequence
from dataclasses import dataclass, field, replace
from pathlib import Path
from typing import Any

from neurowatch.models.alarm_view import AlarmViewSettings
from neurowatch.models.wall_layout import Placement, Span, page_count, restore, square_grid
from neurowatch.models.window_session import SavedTile, SavedWindow

logger = logging.getLogger(__name__)

FILE_NAME = "wall-layouts.json"
FILE_VERSION = 1
MAX_LAYOUTS = 50
MAX_NAME = 80
#: The recorder's own limits for ``desktop.windows``.
MAX_WINDOWS = 16
MAX_WINDOW_TILES = 1024
#: A bound for a hand-edited file.
MAX_MAIN_TILES = 4096
MAX_FILE_BYTES = 4 * 1024 * 1024
#: A tile's row and column stay below this, and its size at most this (an
#: extra window's grid is at most 16x16, the main wall's 8x8); a tile placed
#: beyond it is left out.
MAX_TILE_CELL = 16
#: The toolbar's auto-scroll range, seconds (0 = off).
MAX_PAGE_INTERVAL = 300

READ_ONLY_NOTE = "Saved by a newer NeuroWatch: these layouts can be used here but not changed."


def layouts_path() -> Path:
    """``wall-layouts.json`` in the recorder's configuration folder, beside
    ``config.json``."""
    from neurowatch.cloud.key_handover import config_dir

    return config_dir() / FILE_NAME


def _int(value: object, default: int = 0) -> int:
    if isinstance(value, bool) or not isinstance(value, int | float):
        return default
    if isinstance(value, float) and not math.isfinite(value):
        return default
    return int(value)


def _tiles_in_range(tiles: Iterable[SavedTile], max_page: int) -> list[SavedTile]:
    """``tiles`` without those placed past ``max_page`` or outside a 16x16
    grid, each tile at most 16 cells high and wide: a hand-edited place far
    away must not make a wall build that many pages."""
    kept: list[SavedTile] = []
    for tile in tiles:
        if tile.page > max_page or tile.row >= MAX_TILE_CELL or tile.col >= MAX_TILE_CELL:
            continue
        kept.append(
            replace(
                tile,
                row_span=min(tile.row_span, MAX_TILE_CELL),
                col_span=min(tile.col_span, MAX_TILE_CELL),
            )
        )
    return kept


class LayoutNameError(ValueError):
    """A name that cannot be used; the message is shown to the user."""


@dataclass(frozen=True)
class MainWallSnapshot:
    """The main wall: its square grid, tiles, page and auto-scroll."""

    rows: int
    cols: int
    page: int = 0
    #: ``wall.page_interval_sec``: 0 = auto-scroll off.
    page_interval_sec: int = 0
    tiles: tuple[SavedTile, ...] = ()

    def to_dict(self) -> dict[str, Any]:
        return {
            "rows": self.rows,
            "cols": self.cols,
            "page": self.page,
            "page_interval_sec": self.page_interval_sec,
            "tiles": [tile.to_dict() for tile in self.tiles],
        }

    @classmethod
    def from_dict(cls, value: object) -> MainWallSnapshot | None:
        if not isinstance(value, dict):
            return None
        rows, cols = _int(value.get("rows")), _int(value.get("cols"))
        if rows < 1 or cols < 1:
            return None
        rows, cols = square_grid(rows, cols)
        raw = value.get("tiles")
        tiles: list[SavedTile] = []
        seen: set[str] = set()
        parsed = (SavedTile.from_dict(entry) for entry in (raw if isinstance(raw, list) else []))
        for tile in _tiles_in_range((t for t in parsed if t is not None), MAX_MAIN_TILES):
            if tile.camera_id in seen:
                continue
            seen.add(tile.camera_id)
            tiles.append(tile)
            if len(tiles) >= MAX_MAIN_TILES:
                break
        return cls(
            rows=rows,
            cols=cols,
            page=max(0, min(MAX_MAIN_TILES, _int(value.get("page")))),
            page_interval_sec=max(0, min(MAX_PAGE_INTERVAL, _int(value.get("page_interval_sec")))),
            tiles=tuple(tiles),
        )


def _windows_from(raw: object) -> tuple[SavedWindow, ...]:
    """Saved windows: each number once (the first wins), at most
    ``MAX_WINDOWS``, at most ``MAX_WINDOW_TILES`` tiles each."""
    windows: dict[int, SavedWindow] = {}
    for entry in raw if isinstance(raw, list) else []:
        window = SavedWindow.from_dict(entry)
        if window is None or window.number in windows:
            continue
        tiles = _tiles_in_range(window.tiles, MAX_WINDOW_TILES)[:MAX_WINDOW_TILES]
        page = max(0, min(MAX_WINDOW_TILES, window.page))
        windows[window.number] = replace(window, tiles=tiles, page=page)
        if len(windows) >= MAX_WINDOWS:
            break
    return tuple(windows[number] for number in sorted(windows))


@dataclass(frozen=True)
class WallLayout:
    """The whole desktop wall under a name."""

    name: str
    saved_at_ms: int
    main: MainWallSnapshot
    windows: tuple[SavedWindow, ...] = ()

    def to_dict(self) -> dict[str, Any]:
        return {
            "name": self.name,
            "saved_at_ms": self.saved_at_ms,
            "main": self.main.to_dict(),
            "windows": [window.to_dict() for window in self.windows],
        }

    @classmethod
    def from_dict(cls, value: object) -> WallLayout | None:
        if not isinstance(value, dict) or not isinstance(value.get("name"), str):
            return None
        try:
            name = validate_name(value["name"], ())
        except LayoutNameError:
            return None
        main = MainWallSnapshot.from_dict(value.get("main"))
        if main is None:
            return None
        return cls(
            name=name,
            saved_at_ms=max(0, _int(value.get("saved_at_ms"))),
            main=main,
            windows=_windows_from(value.get("windows")),
        )


@dataclass(frozen=True)
class WallLayoutsFile:
    """Everything ``wall-layouts.json`` holds, as this version understands it."""

    layouts: tuple[WallLayout, ...] = ()
    #: The layout applied or saved last: ticked in the menu.
    current: str | None = None
    alarm: AlarmViewSettings = field(default_factory=AlarmViewSettings)
    #: Written by a newer NeuroWatch: used here, never written.
    read_only: bool = False
    #: The file was there but could not be read (damaged or too large).
    unreadable: bool = False

    @property
    def names(self) -> list[str]:
        return [layout.name for layout in self.layouts]

    def get(self, name: str) -> WallLayout | None:
        key = name.casefold()
        return next((x for x in self.layouts if x.name.casefold() == key), None)

    def to_dict(self) -> dict[str, Any]:
        return {
            "version": FILE_VERSION,
            "current": self.current,
            "layouts": [layout.to_dict() for layout in self.layouts],
            "alarm_view": self.alarm.to_dict(),
        }


# ---------------------------------------------------------------------------
# Names
# ---------------------------------------------------------------------------


def normalize_name(name: str) -> str:
    """Spaces trimmed, and runs of whitespace inside made one space."""
    return " ".join(name.split())


def validate_name(name: str, existing: Iterable[str], *, renaming: str | None = None) -> str:
    """``name`` as it is saved, or ``LayoutNameError`` saying why it cannot be.
    ``renaming``: the layout being renamed, which may keep its own name (in
    another case)."""
    cleaned = normalize_name(name)
    if any(unicodedata.category(c) == "Cc" for c in cleaned):
        raise LayoutNameError("Names cannot contain control characters.")
    if not cleaned:
        raise LayoutNameError("Give the layout a name.")
    if len(cleaned) > MAX_NAME:
        raise LayoutNameError(f"A layout name can be at most {MAX_NAME} characters.")
    own = renaming.casefold() if renaming is not None else None
    key = cleaned.casefold()
    for other in existing:
        folded = other.casefold()
        if folded == key and folded != own:
            raise LayoutNameError(f"A layout named “{other}” already exists.")
    return cleaned


# ---------------------------------------------------------------------------
# Changes (each returns a new file; nothing is written here)
# ---------------------------------------------------------------------------


def with_saved(file: WallLayoutsFile, layout: WallLayout) -> WallLayoutsFile:
    """``layout`` added under a new name, and current."""
    name = validate_name(layout.name, file.names)
    if len(file.layouts) >= MAX_LAYOUTS:
        raise LayoutNameError(
            f"You can keep up to {MAX_LAYOUTS} layouts. Delete one to save another."
        )
    layout = replace(layout, name=name)
    return replace(file, layouts=(*file.layouts, layout), current=name)


def with_replaced(file: WallLayoutsFile, layout: WallLayout) -> WallLayoutsFile:
    """The layout of the same name (any case) replaced by ``layout``, in its
    place, and current; added when there is none."""
    existing = file.get(layout.name)
    if existing is None:
        return with_saved(file, layout)
    layout = replace(layout, name=existing.name)
    layouts = tuple(layout if x is existing else x for x in file.layouts)
    return replace(file, layouts=layouts, current=existing.name)


def with_renamed(file: WallLayoutsFile, old: str, new: str) -> WallLayoutsFile:
    existing = file.get(old)
    if existing is None:
        raise LayoutNameError(f"There is no layout named “{old}”.")
    name = validate_name(new, file.names, renaming=existing.name)
    renamed = replace(existing, name=name)
    layouts = tuple(renamed if x is existing else x for x in file.layouts)
    current = name if file.current == existing.name else file.current
    return replace(file, layouts=layouts, current=current)


def with_deleted(file: WallLayoutsFile, name: str) -> WallLayoutsFile:
    existing = file.get(name)
    if existing is None:
        return file
    layouts = tuple(x for x in file.layouts if x is not existing)
    current = None if file.current == existing.name else file.current
    return replace(file, layouts=layouts, current=current)


def with_current(file: WallLayoutsFile, name: str | None) -> WallLayoutsFile:
    layout = file.get(name) if name is not None else None
    return replace(file, current=layout.name if layout is not None else None)


def with_alarm(file: WallLayoutsFile, alarm: AlarmViewSettings) -> WallLayoutsFile:
    return replace(file, alarm=alarm)


# ---------------------------------------------------------------------------
# Reading and writing
# ---------------------------------------------------------------------------


def parse_layouts(data: object) -> WallLayoutsFile:
    """The file's JSON object, leniently (see the module text)."""
    if not isinstance(data, dict):
        return WallLayoutsFile(unreadable=True)
    version = _int(data.get("version"), FILE_VERSION)
    layouts: list[WallLayout] = []
    seen: set[str] = set()
    raw = data.get("layouts")
    for entry in raw if isinstance(raw, list) else []:
        layout = WallLayout.from_dict(entry)
        if layout is None:
            logger.warning("A saved wall layout could not be read; it is left out")
            continue
        if layout.name.casefold() in seen:
            continue
        seen.add(layout.name.casefold())
        layouts.append(layout)
        if len(layouts) >= MAX_LAYOUTS:
            break
    file = WallLayoutsFile(
        layouts=tuple(layouts),
        alarm=AlarmViewSettings.from_dict(data.get("alarm_view")),
        read_only=version > FILE_VERSION,
    )
    current = data.get("current")
    return with_current(file, current) if isinstance(current, str) else file


def load_layouts(path: Path) -> WallLayoutsFile:
    """The saved layouts; defaults when there is no file. Never raises: a file
    that cannot be read or understood (damaged, too large, nested too deeply,
    a number out of range) comes back ``unreadable``."""
    try:
        if path.stat().st_size > MAX_FILE_BYTES:
            logger.warning("The wall layouts file is too large to read: %s", path)
            return WallLayoutsFile(unreadable=True)
        data = json.loads(path.read_bytes().decode("utf-8"))
        file = parse_layouts(data)
    except FileNotFoundError:
        return WallLayoutsFile()
    except Exception as exc:  # reading must never stop the app
        logger.warning("The wall layouts file could not be read (%s): %s", exc, path)
        return WallLayoutsFile(unreadable=True)
    if file.unreadable:
        logger.warning("The wall layouts file is not a JSON object: %s", path)
    return file


def save_layouts(path: Path, file: WallLayoutsFile) -> Path | None:
    """Write ``file`` to ``path`` atomically, owner-only. A file that could
    not be read (``unreadable``) is first kept as ``<name>.bad``, whose path is
    returned. Raises ``OSError``, leaving the file as it was."""
    from neurowatch.utils.private_files import copy_private, private_dir

    if file.read_only:
        raise PermissionError(READ_ONLY_NOTE)
    private_dir(path.parent)
    kept: Path | None = None
    if file.unreadable and path.exists():
        kept = path.with_name(path.name + ".bad")
        copy_private(path, kept)
    text = json.dumps(file.to_dict(), indent=2, ensure_ascii=False) + "\n"
    temporary = path.with_name(path.name + ".tmp")
    flags = os.O_WRONLY | os.O_CREAT | os.O_TRUNC | getattr(os, "O_NOFOLLOW", 0)
    try:
        fd = os.open(os.fspath(temporary), flags, 0o600)
        with open(fd, "wb") as out:
            if os.name != "nt":
                os.fchmod(out.fileno(), 0o600)
            out.write(text.encode("utf-8"))
            out.flush()
            os.fsync(out.fileno())
        os.replace(temporary, path)
    except BaseException:
        try:
            temporary.unlink()
        except OSError:
            pass
        raise
    return kept


# ---------------------------------------------------------------------------
# Applying a layout
# ---------------------------------------------------------------------------


@dataclass(frozen=True)
class ApplyPlan:
    """What applying a layout does with today's cameras and windows."""

    rows: int
    cols: int
    #: The main wall's page to show (within its pages).
    page: int
    page_interval_sec: int
    #: Every main-wall camera in the layout's grid, cameras new since included.
    main: tuple[Placement, ...]
    #: The windows to have, their tiles filtered to cameras that exist; in
    #: number order. Windows left with no camera are not here.
    windows: tuple[SavedWindow, ...]
    #: Camera id -> the window number showing it; None = the main wall.
    holders: dict[str, int | None]
    #: Open windows the layout does not have: they close.
    close: frozenset[int]
    #: Camera ids the layout names that do not exist (any more).
    skipped: tuple[str, ...]


def plan_apply(
    layout: WallLayout,
    camera_ids: Sequence[str],
    open_windows: Iterable[int],
    spans: Mapping[str, Span] | None = None,
) -> ApplyPlan:
    """Where every camera of ``camera_ids`` (today's, in wall order) goes.

    Windows take their cameras first, in number order; a camera named twice
    stays with its first claim. Cameras the layout does not name go to the
    main wall, after its own tiles, taking its first free cells (their tile
    size from ``spans``). The main wall keeps the layout's exact places when
    they still fit without gaps (``wall_layout.restore``), else it is packed
    in the layout's order.
    """
    known = list(dict.fromkeys(camera_ids))
    known_set = set(known)
    taken: set[str] = set()
    named: list[str] = []
    windows: list[SavedWindow] = []
    for window in sorted(layout.windows, key=lambda w: w.number)[:MAX_WINDOWS]:
        tiles: list[SavedTile] = []
        for tile in window.tiles[:MAX_WINDOW_TILES]:
            named.append(tile.camera_id)
            if tile.camera_id in known_set and tile.camera_id not in taken:
                taken.add(tile.camera_id)
                tiles.append(tile)
        if tiles:
            rows, cols = square_grid(window.rows, window.cols)
            windows.append(replace(window, rows=rows, cols=cols, tiles=tiles))
    holders: dict[str, int | None] = {
        tile.camera_id: window.number for window in windows for tile in window.tiles
    }

    main_tiles: list[SavedTile] = []
    for tile in layout.main.tiles:
        named.append(tile.camera_id)
        if tile.camera_id in known_set and tile.camera_id not in taken:
            taken.add(tile.camera_id)
            main_tiles.append(tile)
    main_tiles.sort(key=lambda t: (t.page, t.row, t.col))
    rows, cols = square_grid(layout.main.rows, layout.main.cols)
    order = [t.camera_id for t in main_tiles] + [c for c in known if c not in taken]
    saved = {t.camera_id: (t.page, t.row, t.col) for t in main_tiles}
    tile_spans: dict[str, Span] = {c: (spans or {}).get(c, (1, 1)) for c in order}
    tile_spans.update({t.camera_id: (t.row_span, t.col_span) for t in main_tiles})
    main = restore(order, saved, tile_spans, rows, cols)
    holders.update({p.cam_id: None for p in main})
    page = min(layout.main.page, page_count(main) - 1) if main else 0
    kept = {window.number for window in windows}
    return ApplyPlan(
        rows=rows,
        cols=cols,
        page=max(0, page),
        page_interval_sec=max(0, min(MAX_PAGE_INTERVAL, layout.main.page_interval_sec)),
        main=tuple(main),
        windows=tuple(windows),
        holders=holders,
        close=frozenset(number for number in open_windows if number not in kept),
        skipped=tuple(c for c in dict.fromkeys(named) if c not in known_set),
    )
