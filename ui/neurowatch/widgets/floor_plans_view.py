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
    QIODevice,
    QPoint,
    QPointF,
    QRectF,
    QSize,
    Qt,
    Signal,
)
from PySide6.QtGui import (
    QColor,
    QImage,
    QImageReader,
    QMouseEvent,
    QPainter,
    QPainterPath,
    QPaintEvent,
    QPen,
    QPixmap,
    QResizeEvent,
)
from PySide6.QtWidgets import (
    QComboBox,
    QHBoxLayout,
    QLabel,
    QListWidget,
    QListWidgetItem,
    QPushButton,
    QSizePolicy,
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
from neurowatch.theme import COLORS, set_button_variant, set_label_role, themed_menu
from neurowatch.utils.dialogs import run_dialog

logger = logging.getLogger(__name__)

#: Marker sizes in pixels.
MARKER_RADIUS = 9.0
HIT_RADIUS = 14.0
EVENT_RING_RADIUS = 15.0
#: The direction a camera faces: a wedge this long and this wide.
WEDGE_RADIUS = 42.0
WEDGE_DEGREES = 60.0
#: A press that moves less than this is a click, not a drag.
DRAG_THRESHOLD = 4
MARGIN = 12
#: Largest side, in pixels, a plan's image is kept at for showing.
DISPLAY_MAX_SIDE = 4096

_STATE_COLOURS = {
    "online": COLORS.success,
    "starting": COLORS.warning,
    "offline": COLORS.error,
    "unknown": COLORS.text_muted,
}
_STATE_TEXT = {
    "online": "Online",
    "starting": "Connecting",
    "offline": "Offline",
    "unknown": "Status not known yet",
}
EMPTY_ADMIN = "No floor plans yet. Choose Add plan… to add a plan of your site."
EMPTY_VIEWER = "No floor plans yet. An administrator can add them."
PLACE_HINT = (
    "Choose a camera, then click the plan where it is. "
    "Drag a camera to move it; right-click it for its direction or to take it off."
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
        painter = QPainter(self)
        painter.setRenderHint(QPainter.RenderHint.Antialiasing)
        painter.fillRect(self.rect(), QColor(COLORS.surface_sunken))
        rect = self.image_rect()
        if self._message or rect.isEmpty() or self._pixmap is None:
            painter.setPen(QColor(COLORS.text_muted))
            painter.drawText(
                QRectF(self.rect()).adjusted(24, 24, -24, -24),
                Qt.AlignmentFlag.AlignCenter | Qt.TextFlag.TextWordWrap,
                self._message or "Loading the floor plan…",
            )
            painter.end()
            return
        size = rect.size().toSize()
        if self._scaled is None or self._scaled.size() != size:
            self._scaled = self._pixmap.scaled(
                size,
                Qt.AspectRatioMode.IgnoreAspectRatio,
                Qt.TransformationMode.SmoothTransformation,
            )
        painter.drawPixmap(rect.topLeft(), self._scaled)
        for marker in self.visible_markers():
            self._paint_marker(painter, marker)
        painter.end()

    def _paint_marker(self, painter: QPainter, marker: PlanMarker) -> None:
        centre = self.point_of(marker)
        colour = QColor(_STATE_COLOURS[marker_state(self._statuses.get(marker.camera_id))])
        if marker.angle is not None:
            # A wedge the way the camera faces. Qt's angles start at 3 o'clock
            # and turn anticlockwise; a marker's start at 12 and turn clockwise.
            wedge = QColor(colour)
            wedge.setAlpha(90)
            painter.setPen(QPen(QColor(colour), 1.5))
            painter.setBrush(wedge)
            reach = QRectF(
                centre.x() - WEDGE_RADIUS,
                centre.y() - WEDGE_RADIUS,
                WEDGE_RADIUS * 2,
                WEDGE_RADIUS * 2,
            )
            start = 90 - marker.angle - WEDGE_DEGREES / 2
            painter.drawPie(reach, round(start * 16), round(WEDGE_DEGREES * 16))
        if marker.camera_id in self._events:
            painter.setPen(QPen(QColor(COLORS.warning), 3))
            painter.setBrush(Qt.BrushStyle.NoBrush)
            painter.drawEllipse(centre, EVENT_RING_RADIUS, EVENT_RING_RADIUS)
        outline = QColor("#ffffff") if marker.camera_id == self._hover else QColor("#0b0f17")
        painter.setPen(QPen(outline, 2))
        painter.setBrush(colour)
        painter.drawEllipse(centre, MARKER_RADIUS, MARKER_RADIUS)
        if marker.camera_id in self._recording:
            dot = QPointF(centre.x() + MARKER_RADIUS * 0.8, centre.y() - MARKER_RADIUS * 0.8)
            painter.setPen(QPen(QColor("#0b0f17"), 1.5))
            painter.setBrush(QColor(COLORS.danger))
            painter.drawEllipse(dot, 4.0, 4.0)
        name = self._names.get(marker.camera_id, marker.camera_id)
        metrics = painter.fontMetrics()
        text_w = metrics.horizontalAdvance(name) + 10
        text_h = metrics.height() + 4
        label = QRectF(
            centre.x() - text_w / 2, centre.y() + MARKER_RADIUS + 4, float(text_w), float(text_h)
        )
        path = QPainterPath()
        path.addRoundedRect(label, 4, 4)
        painter.fillPath(path, QColor(11, 15, 23, 200))
        painter.setPen(QColor(COLORS.text))
        painter.drawText(label, Qt.AlignmentFlag.AlignCenter, name)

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

    def mouseMoveEvent(self, event: QMouseEvent) -> None:
        pos = event.position()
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

        root = QVBoxLayout(self)
        root.setContentsMargins(12, 10, 12, 10)
        root.setSpacing(8)

        bar = QHBoxLayout()
        bar.setSpacing(8)
        self._picker = QComboBox()
        self._picker.setAccessibleName("Floor plan")
        self._picker.setMinimumWidth(220)
        self._picker.currentIndexChanged.connect(self._on_pick)
        bar.addWidget(self._picker)
        self._add = QPushButton("Add plan…")
        set_button_variant(self._add, "primary")
        self._add.clicked.connect(self._on_add)
        self._rename = QPushButton("Rename…")
        set_button_variant(self._rename, "secondary")
        self._rename.clicked.connect(self._on_rename)
        self._remove = QPushButton("Remove plan")
        set_button_variant(self._remove, "danger")
        self._remove.clicked.connect(self._on_remove)
        self._place = QPushButton("Place cameras")
        self._place.setCheckable(True)
        set_button_variant(self._place, "secondary")
        self._place.toggled.connect(self._on_place_toggled)
        for button in (self._add, self._rename, self._remove, self._place):
            bar.addWidget(button)
        bar.addStretch(1)
        self._status = QLabel()
        set_label_role(self._status, "hint")
        bar.addWidget(self._status)
        root.addLayout(bar)

        body = QHBoxLayout()
        body.setSpacing(10)
        self._canvas = FloorPlanCanvas()
        self._canvas.camera_opened.connect(self.camera_opened)
        self._canvas.marker_moved.connect(self._on_marker_moved)
        self._canvas.plan_clicked.connect(self._on_plan_clicked)
        self._canvas.marker_menu_requested.connect(self._on_marker_menu)
        body.addWidget(self._canvas, stretch=1)

        self._side = QWidget()
        self._side.setFixedWidth(240)
        side = QVBoxLayout(self._side)
        side.setContentsMargins(0, 0, 0, 0)
        side.setSpacing(6)
        heading = QLabel("Cameras not on this plan")
        set_label_role(heading, "sectionLabel")
        side.addWidget(heading)
        self._unplaced = QListWidget()
        self._unplaced.setAccessibleName("Cameras not on this plan")
        self._unplaced.itemActivated.connect(self._on_unplaced_activated)
        side.addWidget(self._unplaced, stretch=1)
        self._all_placed = QLabel("Every camera is on this plan.")
        self._all_placed.setWordWrap(True)
        set_label_role(self._all_placed, "hint")
        self._all_placed.hide()
        side.addWidget(self._all_placed)
        hint = QLabel(PLACE_HINT)
        hint.setWordWrap(True)
        set_label_role(hint, "hint")
        side.addWidget(hint)
        self._side.hide()
        body.addWidget(self._side)
        root.addLayout(body, stretch=1)
        self._update_controls()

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
        if changed and self.isVisible():
            # Cameras added or removed, or another account signed in: what
            # this user may see of the plans may have changed too.
            self._update_controls()
            self.reload()

    def set_camera_status(self, camera_id: str, status: str) -> None:
        self._canvas.set_status(camera_id, status)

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
        if isinstance(result, BaseException):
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
            self._picker.addItem(plan.name, plan.id)
        if self._current is not None:
            self._picker.setCurrentIndex(ids.index(self._current))
        self._picker.blockSignals(False)
        self._show_current()

    def _show_current(self) -> None:
        plan = self.current_plan()
        self._update_controls()
        self._fill_unplaced()
        if plan is None:
            self._canvas.set_pixmap(None)
            self._canvas.set_markers([])
            if not self._unsupported:
                self._canvas.set_message(EMPTY_ADMIN if self._is_admin() else EMPTY_VIEWER)
            return
        self._canvas.set_message("")
        self._canvas.set_markers(plan.markers)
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
        self._place.setText("Done placing" if on else "Place cameras")
        set_button_variant(self._place, "primary" if on else "secondary")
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
        self._all_placed.setVisible(self._unplaced.count() == 0)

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
                self._status.setText(f"Not removed: {error_text(result)}")
            else:
                self._status.setText("")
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
            self._status.setText("Choose a camera to place first.")
            return
        self._place_camera(camera_id, x, y)

    def _place_camera(self, camera_id: str, x: float, y: float) -> None:
        markers = self._canvas.markers()
        if len(markers) >= MAX_MARKERS:
            self._status.setText(f"A floor plan holds at most {MAX_MARKERS} cameras.")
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
        facing = menu.addMenu("Facing")
        current = next((m.angle for m in self._canvas.markers() if m.camera_id == camera_id), None)
        for label, angle in DIRECTIONS:
            action = facing.addAction(label)
            action.setCheckable(True)
            action.setChecked(current == angle)
            action.triggered.connect(
                lambda _checked=False, a=angle: self.set_marker_angle(camera_id, a)
            )
        none = facing.addAction("No direction")
        none.setCheckable(True)
        none.setChecked(current is None)
        none.triggered.connect(lambda _checked=False: self.set_marker_angle(camera_id, None))
        menu.addSeparator()
        menu.addAction("Take off this plan", lambda: self.remove_marker(camera_id))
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
        params = {"id": plan.id, "markers": markers_params(markers, set(self._names))}
        self._status.setText("Saving…")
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
                self._status.setText(f"Not saved: {message}")
                self.reload()
                return
            if queued is not None:
                # A newer change is on its way: show the recorder's answer to it.
                self._send_markers(queued)
                return
            self._status.setText("Saved")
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
