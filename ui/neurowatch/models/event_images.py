"""Bounded saved-image replies, and what a saved event picture shows. No Qt,
filesystem paths or live capture."""

from __future__ import annotations

import base64
import binascii
import math
from dataclasses import dataclass

from neurowatch.models.events import Event

MAX_JPEG_BYTES = 128 * 1024


def decode_saved_image(reply: object) -> bytes | None:
    if not isinstance(reply, dict):
        raise ValueError("Invalid image reply")
    if reply.get("available") is False:
        return None
    encoded = reply.get("jpeg_b64")
    if (
        reply.get("available") is not True
        or reply.get("mime") != "image/jpeg"
        or not isinstance(encoded, str)
    ):
        raise ValueError("Invalid image reply")
    if len(encoded) > 4 * ((MAX_JPEG_BYTES + 2) // 3):
        raise ValueError("Image is too large")
    try:
        data = base64.b64decode(encoded, validate=True)
    except (binascii.Error, ValueError) as error:
        raise ValueError("Invalid image encoding") from error
    if not 4 <= len(data) <= MAX_JPEG_BYTES or not data.startswith(b"\xff\xd8"):
        raise ValueError("Invalid JPEG")
    return data


# ----------------------------------------------------------------------
# What a saved picture shows
# ----------------------------------------------------------------------

#: Starts the JPEG comment the recorder writes into event pictures.
NOTE_PREFIX = "NeuroWatch event picture"

Rect = tuple[float, float, float, float]


@dataclass(frozen=True)
class PictureNote:
    """What a saved event picture shows, from its JPEG comment.

    ``aspect``: the camera picture's shape in it (it sits between black bars
    when not 16:9); ``region``: the part of the camera picture shown when it
    was cropped to the object (normalised ``x, y, width, height``);
    ``boxed``: the event's box is drawn on it already; ``box_elsewhere``: that
    box is of another moment than this picture, so it is not outlined.
    """

    aspect: float | None = None
    region: Rect | None = None
    boxed: bool = False
    box_elsewhere: bool = False


def _usable(rect: Rect) -> bool:
    x, y, w, h = rect
    return (
        all(math.isfinite(v) and 0.0 <= v <= 1.0 for v in rect)
        and w > 0
        and h > 0
        and x + w <= 1.001
        and y + h <= 1.001
    )


def parse_note(text: str) -> PictureNote | None:
    """The note ``text`` gives, or None when it is not one; parts that do
    not read are left out."""
    parts = [part.strip() for part in text.split(";")]
    if not parts or parts[0] != NOTE_PREFIX:
        return None
    aspect: float | None = None
    region: Rect | None = None
    boxed = False
    elsewhere = False
    for part in parts[1:]:
        name, _, value = part.partition("=")
        if name == "aspect":
            try:
                number = float(value)
            except ValueError:
                continue
            if math.isfinite(number) and number > 0:
                aspect = number
        elif name == "region":
            try:
                values = [float(v) for v in value.split(",")]
            except ValueError:
                continue
            if len(values) == 4:
                rect = (values[0], values[1], values[2], values[3])
                region = rect if _usable(rect) else None
        elif name == "box" and value == "drawn":
            boxed = True
        elif name == "box" and value == "elsewhere":
            elsewhere = True
    return PictureNote(aspect=aspect, region=region, boxed=boxed, box_elsewhere=elsewhere)


def picture_note(data: bytes) -> PictureNote | None:
    """The note in a JPEG's comments (read up to its image data), if any."""
    if not data.startswith(b"\xff\xd8"):
        return None
    at = 2
    while at + 4 <= len(data):
        if data[at] != 0xFF:
            return None
        marker = data[at + 1]
        if marker in (0xDA, 0xD9):  # image data, or the end: no more headers
            return None
        length = int.from_bytes(data[at + 2 : at + 4], "big")
        if length < 2 or at + 2 + length > len(data):
            return None
        if marker == 0xFE:
            note = parse_note(data[at + 4 : at + 2 + length].decode("utf-8", "replace"))
            if note is not None:
                return note
        at += 2 + length
    return None


def box_on_picture(
    bbox: Rect | None, note: PictureNote | None, size: tuple[int, int]
) -> Rect | None:
    """Where the event's ``bbox`` (normalised to the camera picture) is on
    its saved picture of ``size`` (width, height), normalised to that
    picture; None when there is nothing to outline: no box, a box drawn in
    the picture already, one of another moment, or one outside a cropped
    picture.

    Without a note (a picture saved by an older recorder) the camera picture
    is taken to fill the saved one, as before.
    """
    width, height = size
    if bbox is None or width <= 0 or height <= 0:
        return None
    if note is not None and (note.boxed or note.box_elsewhere):
        return None
    shape = width / height
    aspect = note.aspect if note is not None and note.aspect else shape
    if aspect >= shape:
        shown_w, shown_h = 1.0, shape / aspect
    else:
        shown_w, shown_h = aspect / shape, 1.0
    left, top = (1.0 - shown_w) / 2, (1.0 - shown_h) / 2
    rx, ry, rw, rh = note.region if note is not None and note.region else (0.0, 0.0, 1.0, 1.0)
    x, y, w, h = bbox
    x0 = max(0.0, min(1.0, (x - rx) / rw))
    y0 = max(0.0, min(1.0, (y - ry) / rh))
    x1 = max(0.0, min(1.0, (x + w - rx) / rw))
    y1 = max(0.0, min(1.0, (y + h - ry) / rh))
    if x1 - x0 <= 0 or y1 - y0 <= 0:
        return None
    return (
        left + x0 * shown_w,
        top + y0 * shown_h,
        (x1 - x0) * shown_w,
        (y1 - y0) * shown_h,
    )


def picture_replaced(old: Event, new: Event) -> bool:
    """Whether ``new`` (a change of ``old``) may come with another saved
    picture: the recorder saved its first one, a better-scored one with its
    own box, or a last one as the event ended. Only then is a picture asked
    for again."""
    if not new.has_image:
        return False
    return not old.has_image or old.bbox != new.bbox or (old.going_on and not new.going_on)
