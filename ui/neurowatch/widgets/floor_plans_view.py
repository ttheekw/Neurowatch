"""The Floor plans tab: a site's floor plans with its cameras placed on them.

Clicking a camera opens it live (``camera_opened``; the window shows it on its
own on the Live tab). Administrators add, rename and remove plans and, in
**Place cameras**, place a camera by choosing it and clicking the plan, drag a
camera to move it and right-click it for its direction or to take it off.

The page shows no video: while it is shown the wall decodes nothing. Every
recorder call runs on a worker thread.
"""

from __future__ import annotations

import base64
import logging
import math
from collections.abc import Callable, Iterable
from typing import Any

from PySide6.QtCore import (
    QBuffer,
    QByteArray,
    QEvent,
    QIODevice,
    QPoint,
    QPointF,
    QRectF,
    QSize,
    Qt,
    QTimer,
    Signal,
)
from PySide6.QtGui import (
    QColor,
    QFont,
    QFontMetricsF,
    QImage,
    QImageReader,
    QMouseEvent,
    QPainter,
    QPainterPath,
    QPaintEvent,
    QPen,
    QPixmap,
    QRadialGradient,
    QResizeEvent,
)
from PySide6.QtWidgets import (
    QComboBox,
    QFrame,
    QHBoxLayout,
    QLabel,
    QListWidget,
    QListWidgetItem,
    QPushButton,
    QSizePolicy,
    QStackedWidget,
    QVBoxLayout,
    QWidget,
)

from neurowatch.dialogs.confirm import confirm_action
from neurowatch.dialogs.floor_plan_dialog import FloorPlanDialog, Job, Rpc, client_rpc
from neurowatch.ipc.sync_client import BackendOfflineError, IpcError
from neurowatch.models.floor_plans import (
    DIRECTIONS,
    MAX_MARKERS,
    METHOD_NOT_FOUND,
    OLDER_RECORDER,
    FloorPlan,
    PlanMarker,
    clamp,
    marker_state,
    markers_params,
    plans_from_result,
)
from neurowatch.theme import (
    ColorTokens,
    active_colors,
    contrast_ratio,
    floor_plans_stylesheet,
    set_button_variant,
    set_label_role,
    set_status_tone,
    themed_menu,
    ui_font,
)
from neurowatch.utils.dialogs import run_dialog
from neurowatch.widgets.plan_icons import paint_plan_icon, plan_icon, plan_pixmap

logger = logging.getLogger(__name__)

#: Marker sizes in pixels.
MARKER_RADIUS = 15.0
HIT_RADIUS = 18.0
EVENT_RING_RADIUS = 21.0
GLYPH_SIZE = 18.0
RECORDING_DOT_RADIUS = 4.5
#: Longest camera name shown under a marker.
LABEL_MAX_WIDTH = 150.0
#: The direction a camera faces: a cone this long and this wide.
WEDGE_RADIUS = 78.0
WEDGE_DEGREES = 60.0
#: A press that moves less than this is a click, not a drag.
DRAG_THRESHOLD = 4
MARGIN = 16
#: Space between the dots behind the plan.
GRID = 22
#: How long "Saved" stays.
SAVED_MS = 4000
#: Largest side, in pixels, a plan's image is kept at for showing.
DISPLAY_MAX_SIDE = 4096

_STATE_TEXT = {
    "online": "Online",
    "starting": "Connecting",
    "offline": "Offline",
    "unknown": "Status not known yet",
}


def state_colour(state: str, c: ColorTokens) -> str:
    """The colour of a camera that is ``state`` (``marker_state``)."""
    return {"online": c.success, "starting": c.warning, "offline": c.error}.get(state, c.text_muted)


EMPTY_ADMIN = "No floor plans yet. Choose Add plan… to add a plan of your site."
EMPTY_VIEWER = "No floor plans yet. An administrator can add them."
#: What can be done while placing cameras: (symbol, text).
PLACE_HINTS = (
    ("pin", "Choose a camera, then click the plan where it is."),
    ("move", "Drag a camera to move it."),
    ("direction", "Right-click a camera for its direction or to take it off."),
)


def decode_image(data: bytes) -> QImage:
    """A plan's image, at most ``DISPLAY_MAX_SIDE`` pixels a side (a large
    scan is decoded smaller, so it does not take hundreds of megabytes)."""
    buffer = QBuffer()
    buffer.setData(QByteArray(data))
    buffer.open(QIODevice.OpenModeFlag.ReadOnly)
    reader = QImageReader(buffer)
    size = reader.size()
    if size.isValid() and max(size.width(), size.height()) > DISPLAY_MAX_SIDE:
        reader.setScaledSize(
            size.scaled(DISPLAY_MAX_SIDE, DISPLAY_MAX_SIDE, Qt.AspectRatioMode.KeepAspectRatio)
        )
    image = reader.read()
    if image.isNull():
        raise ValueError(f"The floor plan's image could not be shown ({reader.errorString()}).")
    return image


def error_text(error: BaseException) -> str:
    """What a failed recorder call means, in a sentence."""
    if isinstance(error, IpcError) and error.code == METHOD_NOT_FOUND:
        return OLDER_RECORDER
    if isinstance(error, BackendOfflineError):
        return "The recorder is not reachable."
    return str(error) or type(error).__name__


class FloorPlanCanvas(QWidget):
    """One plan's image, scaled to fit, with its cameras drawn on it."""

    camera_opened = Signal(str)
    #: A camera dragged to a new place (camera id, x, y as fractions).
    marker_moved = Signal(str, float, float)
    #: Placing mode: the plan was clicked here (x, y as fractions).
    plan_clicked = Signal(float, float)
    #: Placing mode: a camera was right-clicked (camera id, global position).
    marker_menu_requested = Signal(str, QPoint)

    def __init__(self, parent: QWidget | None = None) -> None:
        super().__init__(parent)
        self.setMouseTracking(True)
        self.setMinimumSize(QSize(240, 180))
        self.setSizePolicy(QSizePolicy.Policy.Expanding, QSizePolicy.Policy.Expanding)
        self.setAccessibleName("Floor plan")
        self._pixmap: QPixmap | None = None
        self._scaled: QPixmap | None = None
        self._markers: list[PlanMarker] = []
        self._names: dict[str, str] = {}
        self._statuses: dict[str, str] = {}
        self._events: frozenset[str] = frozenset()
        self._recording: set[str] = set()
        self._editing = False
        self._message = ""
        self._pressed: str | None = None
        self._press_pos: QPointF | None = None
        self._dragging = False
        self._hover: str | None = None
        # Placing mode: the chosen camera follows the pointer until placed.
        self._ghost: str | None = None
        self._pointer: QPointF | None = None
        self._colors = active_colors()

    def set_colors(self, colors: ColorTokens) -> None:
        self._colors = colors
        self.update()

    # -- state --------------------------------------------------------

    def set_pixmap(self, pixmap: QPixmap | None) -> None:
        self._pixmap = pixmap
        self._scaled = None
        self.update()

    def has_image(self) -> bool:
        return self._pixmap is not None and not self._pixmap.isNull()

    def set_markers(self, markers: list[PlanMarker]) -> None:
        self._markers = [PlanMarker(m.camera_id, m.x, m.y, m.angle) for m in markers]
        self._pressed = None
        self._dragging = False
        self.update()

    def markers(self) -> list[PlanMarker]:
        return [PlanMarker(m.camera_id, m.x, m.y, m.angle) for m in self._markers]

    def is_dragging(self) -> bool:
        return self._dragging

    def set_names(self, names: dict[str, str]) -> None:
        self._names = dict(names)
        self.update()

    def set_status(self, camera_id: str, status: str) -> None:
        if self._statuses.get(camera_id) != status:
            self._statuses[camera_id] = status
            self.update()

    def set_recording(self, camera_id: str, recording: bool) -> None:
        if recording != (camera_id in self._recording):
            if recording:
                self._recording.add(camera_id)
            else:
                self._recording.discard(camera_id)
            self.update()

    def set_events(self, camera_ids: Iterable[str]) -> None:
        events = frozenset(camera_ids)
        if events != self._events:
            self._events = events
            self.update()

    def set_editing(self, editing: bool) -> None:
        self._editing = editing
        self._pressed = None
        self._dragging = False
        self.update()

    def set_ghost(self, camera_id: str | None) -> None:
        """Placing mode: the camera a click on the plan would place."""
        if camera_id != self._ghost:
            self._ghost = camera_id
            self.update()

    def state_of(self, camera_id: str) -> str:
        return marker_state(self._statuses.get(camera_id))

    def set_message(self, text: str) -> None:
        """Text shown instead of a plan (none: the plan)."""
        self._message = text
        self.update()

    def visible_markers(self) -> list[PlanMarker]:
        """Markers of cameras this app knows (a removed camera is not drawn)."""
        return [m for m in self._markers if m.camera_id in self._names]

    # -- geometry -----------------------------------------------------

    def image_rect(self) -> QRectF:
        """Where the image is drawn: as large as fits, centred."""
        if not self.has_image() or self._pixmap is None:
            return QRectF()
        area = QRectF(self.rect()).adjusted(MARGIN, MARGIN, -MARGIN, -MARGIN)
        width, height = self._pixmap.width(), self._pixmap.height()
        if area.width() <= 0 or area.height() <= 0 or width <= 0 or height <= 0:
            return QRectF()
        scale = min(area.width() / width, area.height() / height)
        size_w, size_h = width * scale, height * scale
        return QRectF(
            area.x() + (area.width() - size_w) / 2,
            area.y() + (area.height() - size_h) / 2,
            size_w,
            size_h,
        )

    def point_of(self, marker: PlanMarker) -> QPointF:
        rect = self.image_rect()
        return QPointF(rect.x() + marker.x * rect.width(), rect.y() + marker.y * rect.height())

    def fraction_at(self, pos: QPointF) -> tuple[float, float] | None:
        """``pos`` as fractions of the image, or None outside it."""
        rect = self.image_rect()
        if rect.isEmpty() or not rect.contains(pos):
            return None
        return (
            clamp((pos.x() - rect.x()) / rect.width()),
            clamp((pos.y() - rect.y()) / rect.height()),
        )

    def marker_at(self, pos: QPointF) -> str | None:
        """The camera drawn at ``pos`` (the topmost one)."""
        for marker in reversed(self.visible_markers()):
            point = self.point_of(marker)
            if math.hypot(point.x() - pos.x(), point.y() - pos.y()) <= HIT_RADIUS:
                return marker.camera_id
        return None

    # -- painting -----------------------------------------------------

    def resizeEvent(self, event: QResizeEvent) -> None:
        self._scaled = None
        super().resizeEvent(event)

    def paintEvent(self, _event: QPaintEvent) -> None:
        c = self._colors
        painter = QPainter(self)
        painter.setRenderHint(QPainter.RenderHint.Antialiasing)
        self._paint_backdrop(painter)
        rect = self.image_rect()
        if self._message or rect.isEmpty() or self._pixmap is None:
            painter.setPen(QColor(c.text_muted))
            painter.drawText(
                QRectF(self.rect()).adjusted(24, 24, -24, -24),
                Qt.AlignmentFlag.AlignCenter | Qt.TextFlag.TextWordWrap,
                self._message or "Loading the floor plan…",
            )
            painter.end()
            return
        self._paint_plan(painter, rect, self._pixmap)
        painter.setFont(ui_font(9.0, QFont.Weight.DemiBold))
        markers = self.visible_markers()
        # Every cone lies under every camera, and the one pointed at on top.
        for marker in markers:
            self._paint_cone(painter, marker)
        for marker in sorted(markers, key=lambda m: m.camera_id == self._hover):
            self._paint_marker(painter, marker)
        self._paint_ghost(painter)
        painter.end()

    def _paint_backdrop(self, painter: QPainter) -> None:
        painter.fillRect(self.rect(), QColor(self._colors.surface_sunken))
        painter.setPen(QPen(QColor(self._colors.border), 1.5))
        for x in range(GRID // 2, self.width(), GRID):
            for y in range(GRID // 2, self.height(), GRID):
                painter.drawPoint(x, y)

    def _paint_plan(self, painter: QPainter, rect: QRectF, pixmap: QPixmap) -> None:
        c = self._colors
        ratio = self.devicePixelRatioF()
        size = (rect.size() * ratio).toSize()
        if self._scaled is None or self._scaled.size() != size:
            self._scaled = pixmap.scaled(
                size,
                Qt.AspectRatioMode.IgnoreAspectRatio,
                Qt.TransformationMode.SmoothTransformation,
            )
            self._scaled.setDevicePixelRatio(ratio)
        painter.setPen(Qt.PenStyle.NoPen)
        for spread in (6, 4, 2):
            painter.setBrush(QColor(0, 0, 0, 22))
            painter.drawRoundedRect(
                rect.adjusted(-spread, -spread + 2, spread, spread + 2), 8 + spread, 8 + spread
            )
        painter.setBrush(Qt.BrushStyle.NoBrush)
        corners = QPainterPath()
        corners.addRoundedRect(rect, 8, 8)
        painter.save()
        painter.setClipPath(corners)
        painter.drawPixmap(rect.topLeft(), self._scaled)
        painter.restore()
        edge = QPen(QColor(c.accent if self._editing else c.border_strong), 1)
        if self._editing:
            edge.setWidth(2)
            edge.setStyle(Qt.PenStyle.DashLine)
        painter.setPen(edge)
        painter.drawPath(corners)

    def _paint_cone(self, painter: QPainter, marker: PlanMarker) -> None:
        """The way the camera faces, fading with distance."""
        if marker.angle is None:
            return
        centre = self.point_of(marker)
        colour = QColor(state_colour(self.state_of(marker.camera_id), self._colors))
        fade = QRadialGradient(centre, WEDGE_RADIUS)
        for at, alpha in ((0.0, 190), (0.35, 130), (1.0, 12)):
            stop = QColor(colour)
            stop.setAlpha(alpha)
            fade.setColorAt(at, stop)
        edge = QColor(colour)
        edge.setAlpha(150)
        painter.setPen(QPen(edge, 1))
        painter.setBrush(fade)
        reach = QRectF(
            centre.x() - WEDGE_RADIUS,
            centre.y() - WEDGE_RADIUS,
            WEDGE_RADIUS * 2,
            WEDGE_RADIUS * 2,
        )
        # Qt's angles start at 3 o'clock and turn anticlockwise; a marker's
        # start at 12 and turn clockwise.
        start = 90 - marker.angle - WEDGE_DEGREES / 2
        painter.drawPie(reach, round(start * 16), round(WEDGE_DEGREES * 16))

    def _paint_marker(self, painter: QPainter, marker: PlanMarker) -> None:
        self._paint_camera(
            painter,
            self.point_of(marker),
            marker.camera_id,
            state_colour(self.state_of(marker.camera_id), self._colors),
            hover=marker.camera_id == self._hover,
        )

    def _paint_camera(
        self, painter: QPainter, centre: QPointF, camera_id: str, fill: str, *, hover: bool = False
    ) -> None:
        """A camera's badge (its colour and symbol say its state), the marks
        for recording and for something going on, and its name."""
        c = self._colors
        if camera_id in self._events:
            halo = QColor(c.warning)
            halo.setAlpha(70)
            painter.setPen(QPen(halo, 7))
            painter.setBrush(Qt.BrushStyle.NoBrush)
            painter.drawEllipse(centre, EVENT_RING_RADIUS, EVENT_RING_RADIUS)
            painter.setPen(QPen(QColor(c.warning), 2.5))
            painter.drawEllipse(centre, EVENT_RING_RADIUS, EVENT_RING_RADIUS)
        painter.setPen(Qt.PenStyle.NoPen)
        painter.setBrush(QColor(0, 0, 0, 70))
        painter.drawEllipse(centre + QPointF(0, 1.5), MARKER_RADIUS + 1.5, MARKER_RADIUS + 1.5)
        painter.setPen(QPen(QColor(c.accent if hover else "#ffffff"), 3 if hover else 2))
        painter.setBrush(QColor(fill))
        painter.drawEllipse(centre, MARKER_RADIUS, MARKER_RADIUS)
        offline = self.state_of(camera_id) == "offline"
        glyph = QRectF(0, 0, GLYPH_SIZE, GLYPH_SIZE)
        glyph.moveCenter(centre)
        dark, light = "#0b0f17", "#ffffff"
        ink = dark if contrast_ratio(dark, fill) >= contrast_ratio(light, fill) else light
        paint_plan_icon(
            painter, glyph, "camera_off" if offline else "camera", QColor(ink), stroke=2.2
        )
        if camera_id in self._recording:
            dot = centre + QPointF(MARKER_RADIUS * 0.78, -MARKER_RADIUS * 0.78)
            painter.setPen(QPen(QColor("#ffffff"), 1.5))
            painter.setBrush(QColor(c.danger))
            painter.drawEllipse(dot, RECORDING_DOT_RADIUS, RECORDING_DOT_RADIUS)
        self._paint_name(painter, centre, self._names.get(camera_id, camera_id), hover)

    def _paint_name(self, painter: QPainter, centre: QPointF, name: str, hover: bool) -> None:
        c = self._colors
        metrics = QFontMetricsF(painter.font())
        text = metrics.elidedText(name, Qt.TextElideMode.ElideRight, LABEL_MAX_WIDTH)
        width, height = metrics.horizontalAdvance(text) + 16, metrics.height() + 6
        # Clear of the ring around the camera, and never cut off at the edge.
        left = max(4.0, min(centre.x() - width / 2, self.width() - width - 4))
        top = centre.y() + EVENT_RING_RADIUS + 4
        if top + height > self.height() - 2:
            top = centre.y() - EVENT_RING_RADIUS - 4 - height
        label = QRectF(left, top, width, height)
        back = QColor(c.surface)
        back.setAlpha(240)
        painter.setPen(QPen(QColor(c.accent if hover else c.border_strong), 1))
        painter.setBrush(back)
        painter.drawRoundedRect(label, height / 2, height / 2)
        painter.setPen(QColor(c.text))
        painter.drawText(label, Qt.AlignmentFlag.AlignCenter, text)

    def _paint_ghost(self, painter: QPainter) -> None:
        """The chosen camera under the pointer, before it is placed."""
        if (
            not self._editing
            or self._ghost not in self._names
            or self._pointer is None
            or self._hover is not None
            or self._dragging
            or self.fraction_at(self._pointer) is None
        ):
            return
        painter.setOpacity(0.65)
        self._paint_camera(painter, self._pointer, str(self._ghost), self._colors.info)
        painter.setOpacity(1.0)

    # -- mouse --------------------------------------------------------

    def mousePressEvent(self, event: QMouseEvent) -> None:
        pos = event.position()
        hit = self.marker_at(pos)
        if event.button() == Qt.MouseButton.RightButton:
            if self._editing and hit is not None:
                self.marker_menu_requested.emit(hit, event.globalPosition().toPoint())
            return
        if event.button() != Qt.MouseButton.LeftButton:
            return
        self._pressed = hit
        self._press_pos = pos
        self._dragging = False

    def leaveEvent(self, event: QEvent) -> None:
        self._pointer = None
        self._hover = None
        self.update()
        super().leaveEvent(event)

    def mouseMoveEvent(self, event: QMouseEvent) -> None:
        pos = event.position()
        self._pointer = pos
        if self._editing and self._ghost is not None:
            self.update()
        if self._pressed is not None and self._editing and self._press_pos is not None:
            moved = pos - self._press_pos
            if self._dragging or abs(moved.x()) + abs(moved.y()) >= DRAG_THRESHOLD:
                self._dragging = True
                self._move_marker(self._pressed, pos)
            return
        hover = self.marker_at(pos)
        if hover != self._hover:
            self._hover = hover
            self.setCursor(
                Qt.CursorShape.PointingHandCursor
                if hover is not None or (self._editing and self.fraction_at(pos) is not None)
                else Qt.CursorShape.ArrowCursor
            )
            self.setToolTip(self._tooltip(hover) if hover else "")
            self.update()

    def mouseReleaseEvent(self, event: QMouseEvent) -> None:
        if event.button() != Qt.MouseButton.LeftButton:
            return
        pressed, dragging = self._pressed, self._dragging
        self._pressed, self._dragging, self._press_pos = None, False, None
        pos = event.position()
        if self._editing:
            if pressed is not None and dragging:
                marker = next((m for m in self._markers if m.camera_id == pressed), None)
                if marker is not None:
                    self.marker_moved.emit(pressed, marker.x, marker.y)
            elif pressed is None and (spot := self.fraction_at(pos)) is not None:
                self.plan_clicked.emit(*spot)
            return
        if pressed is not None and self.marker_at(pos) == pressed:
            self.camera_opened.emit(pressed)

    def _move_marker(self, camera_id: str, pos: QPointF) -> None:
        rect = self.image_rect()
        if rect.isEmpty():
            return
        for marker in self._markers:
            if marker.camera_id == camera_id:
                marker.x = clamp((pos.x() - rect.x()) / rect.width())
                marker.y = clamp((pos.y() - rect.y()) / rect.height())
        self.update()

    def _tooltip(self, camera_id: str) -> str:
        name = self._names.get(camera_id, camera_id)
        state = _STATE_TEXT[marker_state(self._statuses.get(camera_id))]
        if camera_id in self._recording:
            state += ", recording"
        action = "" if self._editing else "\nClick to watch live"
        return f"{name}: {state}{action}"


class _Legend(QWidget):
    """What the marks on a plan mean, with how many of its cameras are in
    each state."""

    _STATES = ("online", "starting", "offline", "unknown")

    def __init__(self, parent: QWidget | None = None) -> None:
        super().__init__(parent)
        self.setObjectName("floorPlansLegend")
        self.setAttribute(Qt.WidgetAttribute.WA_StyledBackground, True)
        self._colors = active_colors()
        row = QHBoxLayout(self)
        row.setContentsMargins(16, 8, 16, 8)
        row.setSpacing(6)
        self._icons: dict[str, QLabel] = {}
        self._texts: dict[str, QLabel] = {}
        for key in self._STATES:
            self._entry(row, key, "")
        row.addStretch(1)
        self._entry(row, "recording", "Recording")
        self._entry(row, "event", "Activity now")
        self._paint_icons()

    def _entry(self, row: QHBoxLayout, key: str, text: str) -> None:
        icon, label = QLabel(), QLabel(text)
        set_label_role(label, "muted")
        row.addWidget(icon)
        row.addWidget(label)
        row.addSpacing(12)
        self._icons[key], self._texts[key] = icon, label

    def set_colors(self, colors: ColorTokens) -> None:
        self._colors = colors
        self._paint_icons()

    def _paint_icons(self) -> None:
        for key, label in self._icons.items():
            pixmap = QPixmap(28, 28)
            pixmap.setDevicePixelRatio(2.0)
            pixmap.fill(Qt.GlobalColor.transparent)
            painter = QPainter(pixmap)
            painter.setRenderHint(QPainter.RenderHint.Antialiasing)
            if key == "event":
                painter.setPen(QPen(QColor(self._colors.warning), 2))
                painter.drawEllipse(QPointF(7, 7), 5.0, 5.0)
            else:
                colour = (
                    self._colors.danger if key == "recording" else state_colour(key, self._colors)
                )
                painter.setPen(Qt.PenStyle.NoPen)
                painter.setBrush(QColor(colour))
                size = 3.5 if key == "recording" else 5.0
                painter.drawEllipse(QPointF(7, 7), size, size)
            painter.end()
            label.setPixmap(pixmap)

    def set_states(self, states: Iterable[str]) -> None:
        """Count the plan's cameras by state; states no camera is in are
        left out, except Online."""
        found = list(states)
        for key in self._STATES:
            count = found.count(key)
            name = "Not known yet" if key == "unknown" else _STATE_TEXT[key]
            self._texts[key].setText(f"{count} {name.lower()}")
            for label in (self._icons[key], self._texts[key]):
                label.setVisible(count > 0 or key == "online")

    def text(self) -> str:
        """What it says about the cameras (tests)."""
        return ", ".join(
            self._texts[key].text() for key in self._STATES if not self._texts[key].isHidden()
        )


class _EmptyPanel(QFrame):
    """Shown instead of a plan: why there is none, and what to do about it."""

    action = Signal()

    def __init__(self, parent: QWidget | None = None) -> None:
        super().__init__(parent)
        self.setObjectName("floorPlansEmpty")
        self._symbol = "plan"
        self._action_symbol = "plus"
        column = QVBoxLayout(self)
        column.setContentsMargins(32, 32, 32, 32)
        column.setSpacing(10)
        column.addStretch(1)
        self._icon = QLabel()
        self._icon.setObjectName("floorPlansEmptyIcon")
        self._icon.setFixedSize(72, 72)
        self._icon.setAlignment(Qt.AlignmentFlag.AlignCenter)
        column.addWidget(self._icon, 0, Qt.AlignmentFlag.AlignHCenter)
        column.addSpacing(6)
        self._title = QLabel()
        self._title.setObjectName("floorPlansEmptyTitle")
        self._title.setAlignment(Qt.AlignmentFlag.AlignCenter)
        column.addWidget(self._title)
        self._text = QLabel()
        self._text.setWordWrap(True)
        self._text.setAlignment(Qt.AlignmentFlag.AlignCenter)
        set_label_role(self._text, "muted")
        column.addWidget(self._text)
        column.addSpacing(8)
        self._button = QPushButton()
        set_button_variant(self._button, "primary")
        self._button.clicked.connect(self.action)
        column.addWidget(self._button, 0, Qt.AlignmentFlag.AlignHCenter)
        column.addStretch(1)

    def show_state(
        self, symbol: str, title: str, text: str, action: str = "", action_symbol: str = "plus"
    ) -> None:
        self._symbol, self._action_symbol = symbol, action_symbol
        self._title.setText(title)
        self._text.setText(text)
        self._button.setText(action)
        self._button.setVisible(bool(action))
        self.set_colors(active_colors())

    def set_colors(self, colors: ColorTokens) -> None:
        self._icon.setPixmap(plan_pixmap(self._symbol, colors.info, 34))
        self._button.setIcon(plan_icon(self._action_symbol, colors.on_accent))


class FloorPlansView(QWidget):
    """The Floor plans tab."""

    camera_opened = Signal(str)

    def __init__(
        self,
        endpoint: str | None = None,
        parent: QWidget | None = None,
        *,
        rpc: Rpc | None = None,
        is_admin: Callable[[], bool] | None = None,
    ) -> None:
        super().__init__(parent)
        self._rpc: Rpc = rpc or client_rpc(endpoint)
        # Whether this app's user may change plans (``ipc.auth.may("admin")``).
        self._is_admin = is_admin or _may_admin
        self._plans: list[FloorPlan] = []
        self._current: str | None = None
        self._names: dict[str, str] = {}
        self._images: dict[tuple[str, int, int, int], QPixmap] = {}
        self._loading_image: tuple[str, int, int, int] | None = None
        self._generation = 0
        self._unsupported = False
        self._jobs: set[Job] = set()
        # One marker save at a time, so the recorder stores the newest; a
        # change made meanwhile waits here (its `floor_plans.update` params).
        self._saving = False
        self._queued_save: dict[str, Any] | None = None

        self._colors = active_colors()
        # Why the plans could not be read, when they could not.
        self._problem: str | None = None
        self._loaded = False
        self.setObjectName("floorPlansPage")
        self.setAttribute(Qt.WidgetAttribute.WA_StyledBackground, True)

        root = QVBoxLayout(self)
        root.setContentsMargins(24, 18, 24, 18)
        root.setSpacing(14)
        root.addLayout(self._build_heading())

        body = QHBoxLayout()
        body.setSpacing(14)
        self._pages = QStackedWidget()
        self._pages.addWidget(self._build_card())
        self._empty = _EmptyPanel()
        self._empty.action.connect(self._on_empty_action)
        self._pages.addWidget(self._empty)
        body.addWidget(self._pages, stretch=1)
        self._side = self._build_side()
        self._side.hide()
        body.addWidget(self._side)
        root.addLayout(body, stretch=1)

        self._saved_timer = QTimer(self)
        self._saved_timer.setSingleShot(True)
        self._saved_timer.setInterval(SAVED_MS)
        self._saved_timer.timeout.connect(self._clear_saved)
        self._apply_theme()
        self._update_controls()

    def _build_heading(self) -> QHBoxLayout:
        row = QHBoxLayout()
        heading = QVBoxLayout()
        heading.setSpacing(2)
        title = QLabel("Floor plans")
        set_label_role(title, "pageTitle")
        heading.addWidget(title)
        subtitle = QLabel("See where your cameras are, and click one to watch it live.")
        subtitle.setWordWrap(True)
        set_label_role(subtitle, "muted")
        heading.addWidget(subtitle)
        row.addLayout(heading, 1)
        self._add = QPushButton("Add plan…")
        self._add.setToolTip("Add a picture of your site")
        set_button_variant(self._add, "primary")
        self._add.clicked.connect(self._on_add)
        row.addWidget(self._add, 0, Qt.AlignmentFlag.AlignBottom)
        return row

    def _build_card(self) -> QFrame:
        """The plan's card: which plan and what to do with it, the plan, and
        what its marks mean."""
        card = QFrame()
        card.setObjectName("floorPlansCard")
        column = QVBoxLayout(card)
        column.setContentsMargins(1, 1, 1, 1)
        column.setSpacing(0)

        bar_holder = QWidget()
        bar_holder.setObjectName("floorPlansBar")
        bar = QHBoxLayout(bar_holder)
        bar.setContentsMargins(12, 10, 12, 10)
        bar.setSpacing(8)
        self._picker = QComboBox()
        self._picker.setAccessibleName("Floor plan")
        self._picker.setMinimumWidth(240)
        self._picker.currentIndexChanged.connect(self._on_pick)
        bar.addWidget(self._picker)
        self._rename = self._icon_button("Rename this plan…", self._on_rename)
        self._remove = self._icon_button("Remove this plan…", self._on_remove)
        bar.addWidget(self._rename)
        bar.addWidget(self._remove)
        bar.addStretch(1)
        self._status = QLabel()
        bar.addWidget(self._status)
        self._place = QPushButton("Place cameras")
        self._place.setCheckable(True)
        set_button_variant(self._place, "secondary")
        self._place.toggled.connect(self._on_place_toggled)
        bar.addWidget(self._place)
        column.addWidget(bar_holder)

        self._canvas = FloorPlanCanvas()
        self._canvas.camera_opened.connect(self.camera_opened)
        self._canvas.marker_moved.connect(self._on_marker_moved)
        self._canvas.plan_clicked.connect(self._on_plan_clicked)
        self._canvas.marker_menu_requested.connect(self._on_marker_menu)
        column.addWidget(self._canvas, stretch=1)
        self._legend = _Legend()
        column.addWidget(self._legend)
        return card

    def _icon_button(self, name: str, then: Callable[[], None]) -> QPushButton:
        button = QPushButton()
        button.setObjectName("floorPlansIcon")
        button.setAccessibleName(name)
        button.setToolTip(name)
        set_button_variant(button, "ghost")
        button.clicked.connect(then)
        return button

    def _build_side(self) -> QFrame:
        """Placing cameras: the cameras not on the plan yet, and how."""
        side = QFrame()
        side.setObjectName("floorPlansSide")
        side.setFixedWidth(280)
        column = QVBoxLayout(side)
        column.setContentsMargins(14, 14, 14, 14)
        column.setSpacing(10)
        top = QHBoxLayout()
        heading = QLabel("Cameras to place")
        set_label_role(heading, "sectionTitle")
        top.addWidget(heading)
        top.addStretch(1)
        self._unplaced_count = QLabel()
        self._unplaced_count.setObjectName("floorPlansCount")
        top.addWidget(self._unplaced_count)
        column.addLayout(top)
        self._unplaced = QListWidget()
        self._unplaced.setObjectName("floorPlansCameras")
        self._unplaced.setAccessibleName("Cameras not on this plan")
        self._unplaced.setIconSize(QSize(18, 18))
        self._unplaced.setHorizontalScrollBarPolicy(Qt.ScrollBarPolicy.ScrollBarAlwaysOff)
        self._unplaced.itemActivated.connect(self._on_unplaced_activated)
        self._unplaced.currentItemChanged.connect(
            lambda *_: self._canvas.set_ghost(self._chosen_camera())
        )
        column.addWidget(self._unplaced, stretch=1)
        self._all_placed = QFrame()
        self._all_placed.setObjectName("floorPlansPlaced")
        placed = QHBoxLayout(self._all_placed)
        placed.setContentsMargins(4, 4, 4, 4)
        placed.setSpacing(8)
        self._all_placed_icon = QLabel()
        placed.addWidget(self._all_placed_icon)
        placed.addWidget(QLabel("Every camera is on this plan."), 1)
        self._all_placed.hide()
        column.addWidget(self._all_placed)
        column.addStretch(0)

        hints = QFrame()
        hints.setObjectName("floorPlansHints")
        rows = QVBoxLayout(hints)
        rows.setContentsMargins(12, 10, 12, 10)
        rows.setSpacing(8)
        self._hint_icons: list[tuple[QLabel, str]] = []
        for symbol, text in PLACE_HINTS:
            row = QHBoxLayout()
            row.setSpacing(10)
            icon, label = QLabel(), QLabel(text)
            label.setWordWrap(True)
            set_label_role(label, "muted")
            row.addWidget(icon, 0, Qt.AlignmentFlag.AlignTop)
            row.addWidget(label, 1)
            rows.addLayout(row)
            self._hint_icons.append((icon, symbol))
        column.addWidget(hints)
        return side

    # -- look -----------------------------------------------------------

    def _apply_theme(self) -> None:
        """Style the page and redraw its symbols in the app's current theme."""
        c = active_colors()
        self._colors = c
        self.setStyleSheet(floor_plans_stylesheet())
        self._canvas.set_colors(c)
        self._legend.set_colors(c)
        self._empty.set_colors(c)
        self._add.setIcon(plan_icon("plus", c.on_accent, disabled=c.text_disabled))
        self._rename.setIcon(plan_icon("pencil", c.text_muted, disabled=c.text_disabled))
        self._remove.setIcon(plan_icon("trash", c.error, disabled=c.text_disabled))
        self._all_placed_icon.setPixmap(plan_pixmap("check", c.success, 18))
        for label, symbol in self._hint_icons:
            label.setPixmap(plan_pixmap(symbol, c.info, 18))
        for index in range(self._picker.count()):
            self._picker.setItemIcon(index, plan_icon("plan", c.text_muted))
        self._show_place_button()
        self._colour_unplaced()

    def changeEvent(self, event: QEvent) -> None:
        # The app's style changed: follow it when that was a theme change.
        if event.type() == QEvent.Type.StyleChange and active_colors() != self._colors:
            self._apply_theme()
        super().changeEvent(event)

    def _show_place_button(self) -> None:
        on = self._place.isChecked()
        self._place.setText("Done placing" if on else "Place cameras")
        set_button_variant(self._place, "primary" if on else "secondary")
        self._place.setIcon(
            plan_icon(
                "check" if on else "pin",
                self._colors.text,
                disabled=self._colors.text_disabled,
            )
        )

    def _set_status(self, text: str, tone: str = "muted") -> None:
        self._saved_timer.stop()
        self._status.setText(text)
        set_status_tone(self._status, tone)

    def _clear_saved(self) -> None:
        if self._status.text() == "Saved":
            self._set_status("")

    def _update_legend(self) -> None:
        self._legend.set_states(
            self._canvas.state_of(m.camera_id) for m in self._canvas.visible_markers()
        )

    def _show_page(self) -> None:
        """The plan, or why there is none."""
        if not self._loaded or self.current_plan() is not None:
            self._pages.setCurrentIndex(0)
            return
        if self._unsupported:
            self._empty.show_state("warning", "Update the recorder", OLDER_RECORDER)
        elif self._problem is not None:
            self._empty.show_state(
                "warning",
                "Floor plans could not be loaded",
                self._problem,
                "Try again",
                "refresh",
            )
        elif self._is_admin():
            self._empty.show_state(
                "plan",
                "No floor plans yet",
                "Add a picture of your site, then place your cameras on it.",
                "Add plan…",
            )
        else:
            self._empty.show_state("plan", "No floor plans yet", "An administrator can add them.")
        self._pages.setCurrentIndex(1)

    def _on_empty_action(self) -> None:
        if self._problem is not None:
            self.reload()
        else:
            self._on_add()

    # -- from the window ----------------------------------------------

    def activate(self) -> None:
        """The tab is shown: read the plans again (another app may have
        changed them)."""
        self._update_controls()
        self.reload()

    def set_cameras(self, cameras: Iterable[Any]) -> None:
        """The cameras this app shows (``CameraConfig``s, or (id, name) pairs)."""
        names: dict[str, str] = {}
        for camera in cameras:
            if isinstance(camera, tuple):
                camera_id, name = camera
            else:
                camera_id, name = camera.id, camera.name
            names[str(camera_id)] = str(name or camera_id)
        changed = names.keys() != self._names.keys()
        self._names = names
        self._canvas.set_names(names)
        self._fill_unplaced()
        self._update_legend()
        if changed and self.isVisible():
            # Cameras added or removed, or another account signed in: what
            # this user may see of the plans may have changed too.
            self._update_controls()
            self.reload()

    def set_camera_status(self, camera_id: str, status: str) -> None:
        before = self._canvas.state_of(camera_id)
        self._canvas.set_status(camera_id, status)
        if self._canvas.state_of(camera_id) != before:
            self._update_legend()
            self._colour_unplaced()

    def set_camera_recording(self, camera_id: str, state: str) -> None:
        self._canvas.set_recording(camera_id, state == "recording")

    def set_event_cameras(self, camera_ids: Iterable[str]) -> None:
        """Cameras with something going on now (drawn with a ring)."""
        self._canvas.set_events(camera_ids)

    def plans(self) -> list[FloorPlan]:
        return list(self._plans)

    def current_plan(self) -> FloorPlan | None:
        return next((p for p in self._plans if p.id == self._current), None)

    def canvas(self) -> FloorPlanCanvas:
        return self._canvas

    # -- loading ------------------------------------------------------

    def reload(self) -> None:
        self._generation += 1
        generation = self._generation
        self._run(
            lambda rpc: rpc("floor_plans.list", {}),
            lambda result: self._on_list(generation, result),
        )

    def _run(self, job: Callable[[Rpc], Any], then: Callable[[object], None]) -> None:
        worker = Job(self._rpc, job)
        self._jobs.add(worker)

        def finished(result: object) -> None:
            self._jobs.discard(worker)
            then(result)

        worker.done.connect(finished)
        worker.start()

    def busy(self) -> bool:
        """A recorder call is still running (tests)."""
        return bool(self._jobs)

    def _on_list(self, generation: int, result: object) -> None:
        if generation != self._generation:
            return
        self._loaded = True
        self._problem = None
        if isinstance(result, BaseException):
            self._problem = error_text(result)
            logger.info("Floor plans not read: %s", result)
            self._unsupported = isinstance(result, IpcError) and result.code == METHOD_NOT_FOUND
            self._plans = []
            self._show_plans()
            self._canvas.set_message(error_text(result))
            return
        self._unsupported = False
        self._plans = plans_from_result(result)
        self._show_plans()

    def _show_plans(self) -> None:
        ids = [plan.id for plan in self._plans]
        if self._current not in ids:
            self._current = ids[0] if ids else None
        self._picker.blockSignals(True)
        self._picker.clear()
        for plan in self._plans:
            self._picker.addItem(plan_icon("plan", self._colors.text_muted), plan.name, plan.id)
        if self._current is not None:
            self._picker.setCurrentIndex(ids.index(self._current))
        self._picker.blockSignals(False)
        self._show_current()

    def _show_current(self) -> None:
        plan = self.current_plan()
        self._update_controls()
        self._fill_unplaced()
        self._show_page()
        if plan is None:
            self._canvas.set_pixmap(None)
            self._canvas.set_markers([])
            if not self._unsupported:
                self._canvas.set_message(EMPTY_ADMIN if self._is_admin() else EMPTY_VIEWER)
            return
        self._canvas.set_message("")
        self._canvas.set_markers(plan.markers)
        self._update_legend()
        pixmap = self._images.get(plan.image_key)
        self._canvas.set_pixmap(pixmap)
        if pixmap is None:
            self._load_image(plan)

    def _load_image(self, plan: FloorPlan) -> None:
        key = plan.image_key
        if self._loading_image == key:
            return
        self._loading_image = key

        def job(rpc: Rpc) -> QImage:
            result = rpc("floor_plans.image", {"id": plan.id})
            data = base64.b64decode(str(result.get("data_b64") or ""), validate=True)
            return decode_image(data)

        def done(result: object) -> None:
            if self._loading_image == key:
                self._loading_image = None
            if isinstance(result, QImage):
                self._images[key] = QPixmap.fromImage(result)
                current = self.current_plan()
                if current is not None and current.image_key == key:
                    self._canvas.set_pixmap(self._images[key])
            elif isinstance(result, BaseException):
                current = self.current_plan()
                if current is not None and current.image_key == key:
                    self._canvas.set_message(error_text(result))

        self._run(job, done)

    # -- controls -----------------------------------------------------

    def _update_controls(self) -> None:
        admin = self._is_admin() and not self._unsupported
        has_plan = self.current_plan() is not None
        self._picker.setVisible(bool(self._plans))
        self._add.setVisible(admin)
        self._rename.setVisible(admin and has_plan)
        self._remove.setVisible(admin and has_plan)
        self._place.setVisible(admin and has_plan)
        if not (admin and has_plan) and self._place.isChecked():
            self._place.setChecked(False)

    def _on_pick(self, index: int) -> None:
        plan_id = self._picker.itemData(index)
        if isinstance(plan_id, str) and plan_id != self._current:
            self._current = plan_id
            self._show_current()

    def _on_place_toggled(self, on: bool) -> None:
        self._show_place_button()
        self._canvas.set_editing(on)
        self._side.setVisible(on)
        self._fill_unplaced()

    def _fill_unplaced(self) -> None:
        plan = self.current_plan()
        placed = {m.camera_id for m in plan.markers} if plan else set()
        chosen = self._chosen_camera()
        self._unplaced.clear()
        for camera_id, name in sorted(self._names.items(), key=lambda item: item[1].lower()):
            if camera_id in placed:
                continue
            item = QListWidgetItem(name)
            item.setData(Qt.ItemDataRole.UserRole, camera_id)
            self._unplaced.addItem(item)
            if camera_id == chosen:
                self._unplaced.setCurrentItem(item)
        left = self._unplaced.count()
        self._unplaced_count.setText(str(left))
        self._unplaced_count.setVisible(left > 0)
        self._unplaced.setVisible(left > 0)
        self._all_placed.setVisible(left == 0)
        self._colour_unplaced()
        self._canvas.set_ghost(self._chosen_camera())

    def _colour_unplaced(self) -> None:
        """Each camera to place with its symbol in the colour of its state."""
        for row in range(self._unplaced.count()):
            item = self._unplaced.item(row)
            state = self._canvas.state_of(str(item.data(Qt.ItemDataRole.UserRole)))
            symbol = "camera_off" if state == "offline" else "camera"
            item.setIcon(plan_icon(symbol, state_colour(state, self._colors)))
            item.setToolTip(f"{item.text()}: {_STATE_TEXT[state]}")

    def _chosen_camera(self) -> str | None:
        item = self._unplaced.currentItem()
        value = item.data(Qt.ItemDataRole.UserRole) if item is not None else None
        return value if isinstance(value, str) else None

    def choose_camera(self, camera_id: str) -> bool:
        """Select ``camera_id`` in the list of cameras to place."""
        for row in range(self._unplaced.count()):
            item = self._unplaced.item(row)
            if item.data(Qt.ItemDataRole.UserRole) == camera_id:
                self._unplaced.setCurrentItem(item)
                return True
        return False

    def set_placing(self, on: bool) -> None:
        self._place.setChecked(on)

    # -- changes (administrators) ---------------------------------------

    def _on_add(self) -> None:
        dialog = FloorPlanDialog(self._rpc, self)
        dialog.saved.connect(self._on_saved_plan)
        run_dialog(dialog)

    def _on_rename(self) -> None:
        plan = self.current_plan()
        if plan is None:
            return
        dialog = FloorPlanDialog(self._rpc, self, plan=plan)
        dialog.saved.connect(self._on_saved_plan)
        run_dialog(dialog)

    def _on_saved_plan(self, raw: object) -> None:
        plan = FloorPlan.from_dict(raw) if isinstance(raw, dict) else None
        if plan is None:
            return
        self._current = plan.id
        self._replace_plan(plan)

    def _replace_plan(self, plan: FloorPlan) -> None:
        for index, old in enumerate(self._plans):
            if old.id == plan.id:
                self._plans[index] = plan
                break
        else:
            self._plans.append(plan)
        self._show_plans()

    def _on_remove(self) -> None:
        plan = self.current_plan()
        if plan is None:
            return
        if not confirm_action(
            self,
            "Remove floor plan",
            f"Remove the floor plan '{plan.name}'?",
            informative_text="Its image and the cameras placed on it are removed from "
            "this recorder. The cameras themselves stay.",
            confirm_text="Remove",
            destructive=True,
        ):
            return

        def done(result: object) -> None:
            if isinstance(result, BaseException):
                self._set_status(f"Not removed: {error_text(result)}", "error")
            else:
                self._set_status("")
                self._current = None
            self.reload()

        self._run(lambda rpc: rpc("floor_plans.remove", {"id": plan.id}), done)

    def _on_unplaced_activated(self, item: QListWidgetItem) -> None:
        camera_id = item.data(Qt.ItemDataRole.UserRole)
        if isinstance(camera_id, str):
            self._place_camera(camera_id, 0.5, 0.5)

    def _on_plan_clicked(self, x: float, y: float) -> None:
        camera_id = self._chosen_camera()
        if camera_id is None:
            self._set_status("Choose a camera to place first.", "warning")
            return
        self._place_camera(camera_id, x, y)

    def _place_camera(self, camera_id: str, x: float, y: float) -> None:
        markers = self._canvas.markers()
        if len(markers) >= MAX_MARKERS:
            self._set_status(f"A floor plan holds at most {MAX_MARKERS} cameras.", "warning")
            return
        markers = [m for m in markers if m.camera_id != camera_id]
        markers.append(PlanMarker(camera_id, x, y))
        self._save_markers(markers)

    def _on_marker_moved(self, camera_id: str, x: float, y: float) -> None:
        markers = self._canvas.markers()
        for marker in markers:
            if marker.camera_id == camera_id:
                marker.x, marker.y = x, y
        self._save_markers(markers)

    def _on_marker_menu(self, camera_id: str, at: QPoint) -> None:
        menu = themed_menu(self)
        c = self._colors
        facing = menu.addMenu(plan_icon("direction", c.text), "Facing")
        current = next((m.angle for m in self._canvas.markers() if m.camera_id == camera_id), None)
        for label, angle in DIRECTIONS:
            action = facing.addAction(plan_icon("arrow", c.text, angle=float(angle)), label)
            action.setCheckable(True)
            action.setChecked(current == angle)
            action.triggered.connect(
                lambda _checked=False, a=angle: self.set_marker_angle(camera_id, a)
            )
        none = facing.addAction(plan_icon("none", c.text_muted), "No direction")
        none.setCheckable(True)
        none.setChecked(current is None)
        none.triggered.connect(lambda _checked=False: self.set_marker_angle(camera_id, None))
        menu.addSeparator()
        menu.addAction(
            plan_icon("trash", c.error),
            "Take off this plan",
            lambda: self.remove_marker(camera_id),
        )
        menu.exec(at)
        menu.deleteLater()

    def set_marker_angle(self, camera_id: str, angle: int | None) -> None:
        markers = self._canvas.markers()
        for marker in markers:
            if marker.camera_id == camera_id:
                marker.angle = angle
        self._save_markers(markers)

    def remove_marker(self, camera_id: str) -> None:
        self._save_markers([m for m in self._canvas.markers() if m.camera_id != camera_id])

    def _save_markers(self, markers: list[PlanMarker]) -> None:
        plan = self.current_plan()
        if plan is None:
            return
        # Shown at once; the recorder's answer replaces it (or the reload
        # after a refusal puts back what is stored).
        plan.markers = [m for m in markers if m.camera_id in self._names]
        self._canvas.set_markers(plan.markers)
        self._fill_unplaced()
        self._update_legend()
        params = {"id": plan.id, "markers": markers_params(markers, set(self._names))}
        self._set_status("Saving…")
        if self._saving:
            self._queued_save = params
            return
        self._send_markers(params)

    def _send_markers(self, params: dict[str, Any]) -> None:
        self._saving = True

        def done(result: object) -> None:
            self._saving = False
            queued, self._queued_save = self._queued_save, None
            if isinstance(result, BaseException) or not isinstance(result, dict):
                message = error_text(result) if isinstance(result, BaseException) else str(result)
                self._set_status(f"Not saved: {message}", "error")
                self.reload()
                return
            if queued is not None:
                # A newer change is on its way: show the recorder's answer to it.
                self._send_markers(queued)
                return
            self._set_status("Saved", "success")
            self._saved_timer.start()
            saved = FloorPlan.from_dict(result)
            current = self.current_plan()
            if saved is not None and current is not None and current.id == saved.id:
                current.name, current.markers = saved.name, saved.markers
                if not self._canvas.is_dragging():
                    self._canvas.set_markers(saved.markers)
                self._fill_unplaced()

        self._run(lambda rpc: rpc("floor_plans.update", params), done)

    def status_text(self) -> str:
        return self._status.text()


def _may_admin() -> bool:
    from neurowatch.ipc.auth import may

    return may("admin")
