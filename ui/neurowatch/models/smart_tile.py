"""A SMARTV (a smart stream) shown on the video wall.

Not a camera, on purpose: it has no main and sub stream, no sound, recording,
PTZ or plugins, and the recorder knows no camera by its id. The wall keeps
these apart from its cameras, and a tile showing one has no camera
(``CellWidget.camera`` is None), so nothing meant for a camera can be sent for
it.
"""

from __future__ import annotations

from dataclasses import dataclass

from neurowatch.models.camera import WallPosition

#: What a tile's id starts with; no camera's id does.
SMART_PREFIX = "smart:"


@dataclass(frozen=True)
class SmartTile:
    """``key``: the frame ring with its picture while it is ``playing``: made
    by the recorder for a player, for the web, or for this tile when the user
    plays it here (``play``, kept by the recorder). ``position``: its (page,
    row, col, row span, col span); None: the first free place. ``cameras``: how
    many it shows."""

    stream_id: str
    name: str
    key: str
    position: tuple[int, int, int, int, int] | None = None
    playing: bool = False
    play: bool = False
    cameras: int = 0

    @property
    def tile_id(self) -> str:
        """Its id among the wall's tiles."""
        return SMART_PREFIX + self.stream_id

    @property
    def tile_span(self) -> tuple[int, int]:
        return (1, 1) if self.position is None else (self.position[3], self.position[4])

    @property
    def wall_position(self) -> WallPosition | None:
        return None if self.position is None else WallPosition(*self.position)


@dataclass(frozen=True)
class SmartScene:
    """What an opened SMARTV shows, for the app to lay out from its own camera
    tiles: its cameras in order, those ``forward`` (large, in the order they
    came), whether a large one shows its main stream, and whether the tiles
    show the cameras' names."""

    stream_id: str
    cameras: tuple[str, ...]
    forward: tuple[str, ...] = ()
    main_stream: bool = False
    show_names: bool = True


def smart_scene(reply: object) -> SmartScene | None:
    """The opened stream of a ``restream.watch`` answer, if there is one."""
    raw = reply.get("opened") if isinstance(reply, dict) else None
    if not isinstance(raw, dict) or not isinstance(raw.get("id"), str):
        return None
    cameras, forward = (
        tuple(i for i in raw.get(part) or () if isinstance(i, str))
        for part in ("cameras", "forward")
    )
    main_stream, show_names = raw.get("enlarged") == "main", raw.get("show_names") is not False
    return SmartScene(raw["id"], cameras, forward, main_stream, show_names)


def is_smart(tile_id: str) -> bool:
    return tile_id.startswith(SMART_PREFIX)


def tiles_text(cameras: int, smart: int) -> str:
    """What a page or window holds: "2 cameras · SMARTV"."""
    parts = [f"{cameras} camera{'s' if cameras != 1 else ''}"] if cameras or not smart else []
    if smart:
        parts.append("SMARTV" if smart == 1 else f"{smart} SMARTVs")
    return " · ".join(parts)


def smart_tiles(reply: object) -> list[SmartTile]:
    """The tiles of a ``restream.watch`` answer; what cannot be read is left out."""
    raw = reply.get("tiles") if isinstance(reply, dict) else None
    tiles: list[SmartTile] = []
    for entry in raw if isinstance(raw, list) else []:
        if not isinstance(entry, dict):
            continue
        stream_id, name, key, cameras = (
            entry.get(part) for part in ("id", "name", "key", "cameras")
        )
        if not (isinstance(stream_id, str) and stream_id and isinstance(key, str) and key):
            continue
        tiles.append(
            SmartTile(
                stream_id,
                str(name or "SMARTV"),
                key,
                _position(entry.get("position")),
                entry.get("playing") is True,
                entry.get("play") is True,
                cameras if isinstance(cameras, int) else 0,
            )
        )
    return tiles


def _position(raw: object) -> tuple[int, int, int, int, int] | None:
    if not isinstance(raw, dict):
        return None
    values = [raw.get(part) for part in ("page", "row", "col", "row_span", "col_span")]
    if not all(isinstance(v, int) and not isinstance(v, bool) and v >= 0 for v in values):
        return None
    page, row, col, row_span, col_span = (int(v) for v in values if isinstance(v, int))
    return (page, row, col, max(1, row_span), max(1, col_span))
