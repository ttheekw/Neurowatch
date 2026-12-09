"""Privacy masks: areas blacked out of a camera's picture before anything sees
or records them. The recorder's rules (``nw_core::privacy``), so the dialog
refuses what the recorder would.

A mask is ``{"shape": "rect", "points": [[x0, y0], [x1, y1]]}`` (two opposite
corners) or ``{"shape": "polygon", "points": [[x, y], ...]}`` (three or more
corners), with an optional ``"name"``; coordinates are 0..1 of the picture's
width and height.
"""

from __future__ import annotations

import math
from typing import Any

MAX_MASKS = 32
MAX_POINTS = 64
MAX_NAME = 64
#: A rectangle narrower or lower than this share of the picture is a click,
#: not a drag.
MIN_RECT_SIDE = 0.005


def clamp(value: float) -> float:
    return max(0.0, min(1.0, float(value)))


def rect_mask(start: tuple[float, float], end: tuple[float, float]) -> dict[str, Any] | None:
    """The rectangle between two corners dragged out, or None when too small."""
    x0, y0 = clamp(start[0]), clamp(start[1])
    x1, y1 = clamp(end[0]), clamp(end[1])
    if abs(x1 - x0) < MIN_RECT_SIDE or abs(y1 - y0) < MIN_RECT_SIDE:
        return None
    return {
        "shape": "rect",
        "points": [[min(x0, x1), min(y0, y1)], [max(x0, x1), max(y0, y1)]],
    }


def polygon_mask(points: list[list[float]]) -> dict[str, Any]:
    return {"shape": "polygon", "points": [[clamp(x), clamp(y)] for x, y in points]}


def corners(mask: dict[str, Any]) -> list[tuple[float, float]]:
    """The outline of a mask, as points to draw (a rectangle's four corners)."""
    points = [(float(x), float(y)) for x, y in mask.get("points", [])]
    if mask.get("shape") == "rect" and len(points) == 2:
        (x0, y0), (x1, y1) = points
        return [(x0, y0), (x1, y0), (x1, y1), (x0, y1)]
    return points


def _encloses_area(points: list[tuple[float, float]]) -> bool:
    """Whether the corners are not all on one line (not the signed area: the
    halves of a symmetric bow tie cancel out, though both are masked)."""
    x0, y0 = points[0]
    other = next((point for point in points if point != (x0, y0)), None)
    if other is None:
        return False
    dx, dy = other[0] - x0, other[1] - y0
    return any(dx * (y - y0) - dy * (x - x0) != 0 for x, y in points)


def picture_area(width: int, height: int, aspect: Any) -> tuple[int, int, int, int]:
    """Where the camera's picture is in a snapshot ``width`` × ``height``: x,
    y, width and height. The recorder centres a picture whose shape
    (``aspect``, width / height) differs from the snapshot's between black
    bars; masks are fractions of the picture, not of the bars. The whole
    snapshot when the shape is unknown."""
    if (
        isinstance(aspect, bool)
        or not isinstance(aspect, (int, float))
        or not math.isfinite(aspect)
        or aspect <= 0
        or width <= 0
        or height <= 0
    ):
        return 0, 0, width, height
    if aspect >= width / height:
        inner = min(height, round(width / aspect))
        return 0, (height - inner) // 2, width, inner
    inner = min(width, round(height * aspect))
    return (width - inner) // 2, 0, inner, height


def mask_problem(mask: Any) -> str | None:
    """Why the recorder would refuse this mask, or None."""
    if not isinstance(mask, dict):
        return "a mask must be an object"
    name = mask.get("name", "")
    if not isinstance(name, str) or len(name) > MAX_NAME:
        return f"a mask name is longer than {MAX_NAME} characters"
    points = mask.get("points")
    if not isinstance(points, list) or not all(
        isinstance(point, (list, tuple))
        and len(point) == 2
        and all(
            isinstance(value, (int, float))
            and not isinstance(value, bool)
            and math.isfinite(value)
            and 0.0 <= value <= 1.0
            for value in point
        )
        for point in points
    ):
        return "every mask point must be inside the picture (0 to 1)"
    shape = mask.get("shape")
    if shape == "rect":
        if len(points) != 2:
            return "a rectangle mask has exactly two corners"
        (x0, y0), (x1, y1) = points
        if x0 == x1 or y0 == y1:
            return "a rectangle mask must have a width and a height"
    elif shape == "polygon":
        if len(points) < 3:
            return "a polygon mask needs at least three points"
        if len(points) > MAX_POINTS:
            return f"a polygon mask has at most {MAX_POINTS} points"
        if not _encloses_area([(float(x), float(y)) for x, y in points]):
            return "a polygon mask must cover an area"
    else:
        return "a mask is a rectangle or a polygon"
    return None


def masks_problem(masks: list[Any]) -> str | None:
    """Why the recorder would refuse this list of masks, or None."""
    if len(masks) > MAX_MASKS:
        return f"a camera has at most {MAX_MASKS} privacy masks"
    for index, mask in enumerate(masks):
        problem = mask_problem(mask)
        if problem:
            return f"privacy mask {index + 1}: {problem}"
    return None


def valid_masks(value: Any) -> list[dict[str, Any]]:
    """The masks of a camera as the recorder sent them (a copy)."""
    if not isinstance(value, list):
        return []
    return [
        {
            **({"name": str(mask["name"])} if mask.get("name") else {}),
            "shape": mask.get("shape"),
            "points": [[float(x), float(y)] for x, y in mask.get("points", [])],
        }
        for mask in value
        if isinstance(mask, dict)
        and mask.get("shape") in ("rect", "polygon")
        and isinstance(mask.get("points"), list)
        and all(isinstance(p, (list, tuple)) and len(p) == 2 for p in mask["points"])
    ]
