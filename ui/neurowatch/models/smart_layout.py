"""Where the cameras of a SMARTV go when the app lays them out itself.

The same places as the recorder's picture (``restream/layout.rs``); both are
tested against ``restream/fixtures/smart_layout.json``.
"""

from __future__ import annotations

from collections.abc import Sequence

Rect = tuple[int, int, int, int]
MAX_TILES = 36
_AROUND_TWO = ((4, 4, 2), (6, 6, 3), (8, 8, 4), (10, 10, 5))
_AROUND = ((4, 3, 3), (8, 6, 6), (9, 6, 6))


def _even(value: int) -> int:
    return value & ~1


def grid(count: int, width: int, height: int) -> list[Rect]:
    """``count`` equal tiles row by row, a last row that is not full centred."""
    count = min(count, MAX_TILES)
    if count <= 0:
        return []
    cols = next(n for n in range(1, MAX_TILES + 1) if n * n >= count)
    rows = -(-count // cols)
    width, height = _even(width), _even(height)
    cell_w, cell_h = _even(width // cols), _even(height // rows)
    top = _even(max(0, height - cell_h * rows) // 2)
    places: list[Rect] = []
    for index in range(count):
        row, col = divmod(index, cols)
        in_row = min(count - row * cols, cols)
        left = _even(max(0, width - cell_w * in_row) // 2)
        places.append((left + cell_w * col, top + cell_h * row, cell_w, cell_h))
    return places


def focus(big: int, small: int, width: int, height: int) -> tuple[list[Rect], list[Rect]]:
    """``big`` large tiles from the top left and ``small`` ones around them."""
    width, height = _even(width), _even(height)
    if small == 0:
        return grid(big, width, height), []
    choices = _AROUND_TWO if big == 2 else _AROUND
    n, cols, rows = next(
        ((n, c, r) for n, c, r in choices if n * n - c * r >= small),
        (10, 5, 5),
    )
    cell_w, cell_h = _even(width // n), _even(height // n)
    if big == 2:
        side, tall = cell_w * (cols // 2), cell_h * rows
        large = [(0, 0, side, tall), (side, 0, side, tall)]
    else:
        large = grid(big, cell_w * cols, cell_h * rows)
    right = [(col, row) for row in range(rows) for col in range(cols, n)]
    bottom = [(col, row) for row in range(rows, n) for col in range(n)]
    cells = (right + bottom)[:small]
    used = max((row + 1 for _, row in cells), default=0)
    top = _even((n - max(used, rows)) * cell_h // 2)
    around = [(cell_w * col, top + cell_h * row, cell_w, cell_h) for col, row in cells]
    return [(x, y + top, w, h) for x, y, w, h in large], around


def places(cameras: Sequence[str], forward: Sequence[str], width: int, height: int) -> list[Rect]:
    """Each camera's place, in the order of ``cameras``; those ``forward``
    large, in the order they came forward."""
    ranks = {camera: rank for rank, camera in enumerate(i for i in forward if i in cameras)}
    if not ranks or len(ranks) == len(cameras):
        return grid(len(cameras), width, height)
    large, around = focus(len(ranks), len(cameras) - len(ranks), width, height)
    rest = iter(around)
    return [large[ranks[i]] if i in ranks else next(rest) for i in cameras]
