"""Symbols of the Floor plans page, painted as strokes.

Drawn like the event symbols (``event_icons``): a 24×24 design box, round
strokes in one colour, so they are sharp at any size and follow the theme.
"""

from __future__ import annotations

from collections.abc import Callable

from PySide6.QtCore import QPointF, QRectF, Qt
from PySide6.QtGui import QColor, QIcon, QPainter, QPainterPath, QPen, QPixmap

_Glyph = Callable[[QPainter], None]


def _line(p: QPainter, *points: tuple[float, float], close: bool = False) -> None:
    path = QPainterPath(QPointF(*points[0]))
    for point in points[1:]:
        path.lineTo(*point)
    if close:
        path.closeSubpath()
    p.drawPath(path)


def _plan(p: QPainter) -> None:
    """Rooms seen from above, with a door left open."""
    p.drawRoundedRect(QRectF(3.0, 3.5, 18.0, 17.0), 2.0, 2.0)
    _line(p, (11.5, 3.5), (11.5, 9.0))
    _line(p, (11.5, 13.0), (11.5, 20.5))
    _line(p, (11.5, 13.0), (15.0, 13.0))
    _line(p, (18.5, 13.0), (21.0, 13.0))


def _plus(p: QPainter) -> None:
    _line(p, (12.0, 5.0), (12.0, 19.0))
    _line(p, (5.0, 12.0), (19.0, 12.0))


def _minus(p: QPainter) -> None:
    _line(p, (5.0, 12.0), (19.0, 12.0))


def _fit(p: QPainter) -> None:
    """The corners of a frame: all of the plan."""
    _line(p, (4.0, 9.0), (4.0, 4.0), (9.0, 4.0))
    _line(p, (15.0, 4.0), (20.0, 4.0), (20.0, 9.0))
    _line(p, (20.0, 15.0), (20.0, 20.0), (15.0, 20.0))
    _line(p, (9.0, 20.0), (4.0, 20.0), (4.0, 15.0))


def _pencil(p: QPainter) -> None:
    _line(p, (4.5, 19.5), (5.5, 15.0), (15.5, 5.0), (19.0, 8.5), (9.0, 18.5), close=True)
    _line(p, (13.0, 7.5), (16.5, 11.0))


def _trash(p: QPainter) -> None:
    _line(p, (4.5, 6.5), (19.5, 6.5))
    _line(p, (9.0, 6.5), (9.5, 4.0), (14.5, 4.0), (15.0, 6.5))
    _line(p, (6.5, 6.5), (7.5, 20.0), (16.5, 20.0), (17.5, 6.5))
    _line(p, (10.3, 10.5), (10.6, 16.0))
    _line(p, (13.7, 10.5), (13.4, 16.0))


def _pin(p: QPainter) -> None:
    """A place on a map."""
    path = QPainterPath(QPointF(12.0, 21.0))
    path.cubicTo(7.5, 16.0, 5.0, 13.0, 5.0, 9.8)
    path.cubicTo(5.0, 5.9, 8.1, 3.0, 12.0, 3.0)
    path.cubicTo(15.9, 3.0, 19.0, 5.9, 19.0, 9.8)
    path.cubicTo(19.0, 13.0, 16.5, 16.0, 12.0, 21.0)
    p.drawPath(path)
    p.drawEllipse(QPointF(12.0, 9.8), 2.6, 2.6)


def _check(p: QPainter) -> None:
    _line(p, (5.0, 12.5), (10.0, 17.5), (19.5, 7.0))


def _camera(p: QPainter) -> None:
    p.drawRoundedRect(QRectF(2.5, 7.0, 13.5, 10.0), 2.0, 2.0)
    _line(p, (16.0, 10.5), (21.5, 7.5), (21.5, 16.5), (16.0, 13.5))


def _camera_off(p: QPainter) -> None:
    _camera(p)
    _line(p, (3.5, 3.5), (20.5, 20.5))


def _move(p: QPainter) -> None:
    _line(p, (12.0, 3.0), (12.0, 21.0))
    _line(p, (3.0, 12.0), (21.0, 12.0))
    _line(p, (9.5, 5.5), (12.0, 3.0), (14.5, 5.5))
    _line(p, (9.5, 18.5), (12.0, 21.0), (14.5, 18.5))
    _line(p, (5.5, 9.5), (3.0, 12.0), (5.5, 14.5))
    _line(p, (18.5, 9.5), (21.0, 12.0), (18.5, 14.5))


def _direction(p: QPainter) -> None:
    """What a camera sees: a wedge from a point."""
    p.drawEllipse(QPointF(12.0, 18.5), 2.0, 2.0)
    path = QPainterPath(QPointF(10.5, 15.5))
    path.lineTo(5.0, 6.5)
    path.quadTo(12.0, 1.5, 19.0, 6.5)
    path.lineTo(13.5, 15.5)
    p.drawPath(path)


def _arrow(p: QPainter) -> None:
    """Up; ``angle`` turns it."""
    _line(p, (12.0, 20.0), (12.0, 4.5))
    _line(p, (6.0, 10.5), (12.0, 4.5), (18.0, 10.5))


def _none(p: QPainter) -> None:
    p.drawEllipse(QPointF(12.0, 12.0), 8.0, 8.0)
    _line(p, (6.5, 17.5), (17.5, 6.5))


def _image(p: QPainter) -> None:
    p.drawRoundedRect(QRectF(3.0, 4.5, 18.0, 15.0), 2.0, 2.0)
    p.drawEllipse(QPointF(8.3, 9.5), 1.6, 1.6)
    _line(p, (3.5, 17.5), (9.5, 12.5), (13.0, 16.0), (16.0, 13.0), (20.5, 17.0))


def _warning(p: QPainter) -> None:
    _line(p, (12.0, 3.5), (21.0, 19.5), (3.0, 19.5), close=True)
    _line(p, (12.0, 9.5), (12.0, 14.0))
    p.drawPoint(QPointF(12.0, 16.8))


def _refresh(p: QPainter) -> None:
    p.drawArc(QRectF(4.0, 4.0, 16.0, 16.0), 40 * 16, 290 * 16)
    _line(p, (18.8, 2.8), (18.3, 7.2), (13.9, 6.6))


_GLYPHS: dict[str, _Glyph] = {
    "plan": _plan,
    "plus": _plus,
    "minus": _minus,
    "fit": _fit,
    "pencil": _pencil,
    "trash": _trash,
    "pin": _pin,
    "check": _check,
    "camera": _camera,
    "camera_off": _camera_off,
    "move": _move,
    "direction": _direction,
    "arrow": _arrow,
    "none": _none,
    "image": _image,
    "warning": _warning,
    "refresh": _refresh,
}
NAMES = tuple(_GLYPHS)


def paint_plan_icon(
    painter: QPainter,
    rect: QRectF,
    name: str,
    color: QColor,
    *,
    angle: float = 0.0,
    stroke: float = 1.8,
) -> None:
    """Draw ``name`` centred in ``rect``, turned ``angle`` degrees clockwise."""
    side = min(rect.width(), rect.height())
    if side <= 0:
        return
    painter.save()
    painter.setRenderHint(QPainter.RenderHint.Antialiasing, True)
    painter.translate(rect.center())
    painter.rotate(angle)
    painter.scale(side / 24.0, side / 24.0)
    painter.translate(-12.0, -12.0)
    pen = QPen(color, stroke)
    pen.setCapStyle(Qt.PenCapStyle.RoundCap)
    pen.setJoinStyle(Qt.PenJoinStyle.RoundJoin)
    painter.setPen(pen)
    painter.setBrush(Qt.BrushStyle.NoBrush)
    _GLYPHS[name](painter)
    painter.restore()


def plan_pixmap(
    name: str, color: str, size: int, *, angle: float = 0.0, ratio: float = 2.0
) -> QPixmap:
    """``name`` as a ``size``-pixel picture, sharp on high-density screens."""
    pixmap = QPixmap(round(size * ratio), round(size * ratio))
    pixmap.setDevicePixelRatio(ratio)
    pixmap.fill(Qt.GlobalColor.transparent)
    painter = QPainter(pixmap)
    paint_plan_icon(painter, QRectF(0, 0, size, size), name, QColor(color), angle=angle)
    painter.end()
    return pixmap


def plan_icon(
    name: str, color: str, *, disabled: str | None = None, size: int = 18, angle: float = 0.0
) -> QIcon:
    """``name`` as an icon for a button, a list or a menu."""
    icon = QIcon()
    for ratio in (1.0, 2.0, 3.0):
        pixmap = plan_pixmap(name, color, size, angle=angle, ratio=ratio)
        icon.addPixmap(pixmap)
        # The same when its row is selected: Qt would tint it.
        icon.addPixmap(pixmap, QIcon.Mode.Selected)
        if disabled:
            icon.addPixmap(
                plan_pixmap(name, disabled, size, angle=angle, ratio=ratio),
                QIcon.Mode.Disabled,
            )
    return icon
