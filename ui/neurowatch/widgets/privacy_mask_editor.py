"""Privacy masks drawn on the camera's picture: drag a rectangle, or click the
corners of a polygon. The recorder blacks these areas out of everything it
shows, records and exports (see ``models.privacy``).
"""

from __future__ import annotations

from copy import deepcopy
from typing import Any

from PySide6.QtCore import QPointF, QRectF, Qt, Signal
from PySide6.QtGui import (
    QColor,
    QKeyEvent,
    QMouseEvent,
    QPainter,
    QPen,
    QPixmap,
    QPolygonF,
)
from PySide6.QtWidgets import (
    QHBoxLayout,
    QLabel,
    QListWidget,
    QListWidgetItem,
    QPushButton,
    QVBoxLayout,
    QWidget,
)

from neurowatch.models.privacy import (
    MAX_MASKS,
    MAX_POINTS,
    clamp,
    corners,
    picture_area,
    polygon_mask,
    rect_mask,
)
from neurowatch.theme import set_button_variant, set_label_role, set_status_tone
from neurowatch.widgets.form_parts import Segmented
from neurowatch.widgets.zone_canvas import SnapshotCanvas
from neurowatch.widgets.zone_editor import SnapshotSource

RECT, POLYGON = "rect", "polygon"
#: The outline of a mask; its inside is drawn black, as recorded.
OUTLINE_COLOR = "#ef4444"
#: Within this many pixels of a polygon's first corner, a click closes it.
_CLOSE_DISTANCE = 12
#: Masking here costs a decode and an encode; a camera's own masking costs nothing.
CAMERA_MASKING_TIP = (
    "Tip: if your camera has its own privacy masking, use that instead. NeuroWatch masks "
    "use extra CPU or GPU to decode and re-encode the video."
)


class PrivacyMaskCanvas(SnapshotCanvas):
    """The picture with its masks. In rectangle mode a drag adds a rectangle;
    in polygon mode each click adds a corner, and a click on the first
    corner, a double click or Enter closes it (Escape drops it)."""

    changed = Signal()
    drawing_changed = Signal()

    def __init__(self, parent: QWidget | None = None) -> None:
        super().__init__(parent)
        self._picture = QPixmap()
        self._masks: list[dict[str, Any]] = []
        self.selected = -1
        self.mode = RECT
        self.placeholder = "No camera picture: draw on the blank frame"
        self._drag_from: list[float] | None = None
        self._drag_to: list[float] | None = None
        #: Corners of the polygon being drawn.
        self.pending: list[list[float]] = []
        self.setMouseTracking(True)
        self.setCursor(Qt.CursorShape.CrossCursor)
        self.setFocusPolicy(Qt.FocusPolicy.StrongFocus)
        self.setAccessibleName("Privacy masks on the camera picture")

    # -- content ---------------------------------------------------------------

    def set_snapshot(self, picture: QPixmap) -> None:
        self._picture = picture
        self.update()

    def has_snapshot(self) -> bool:
        return not self._picture.isNull()

    def set_placeholder(self, text: str) -> None:
        self.placeholder = text
        self.update()

    def set_masks(self, masks: list[dict[str, Any]]) -> None:
        self._masks = deepcopy(masks)
        if self.selected >= len(self._masks):
            self.selected = len(self._masks) - 1
        self.update()

    def masks(self) -> list[dict[str, Any]]:
        return deepcopy(self._masks)

    def set_mode(self, mode: str) -> None:
        self.cancel_drawing()
        self.mode = mode

    def add_mask(self, mask: dict[str, Any]) -> bool:
        """Add `mask`, selected; False at the limit."""
        if len(self._masks) >= MAX_MASKS:
            return False
        self._masks.append(mask)
        self.selected = len(self._masks) - 1
        self.changed.emit()
        self.update()
        return True

    def remove_selected(self) -> None:
        if 0 <= self.selected < len(self._masks):
            self._masks.pop(self.selected)
            self.selected = min(self.selected, len(self._masks) - 1)
            self.changed.emit()
            self.update()

    def clear(self) -> None:
        self.cancel_drawing()
        if self._masks:
            self._masks = []
            self.selected = -1
            self.changed.emit()
            self.update()

    def finish_polygon(self) -> bool:
        """Close the polygon being drawn into a mask (three corners or more)."""
        if len(self.pending) < 3:
            return False
        added = self.add_mask(polygon_mask(self.pending))
        if added:
            self.pending = []
            self.drawing_changed.emit()
        return added

    def cancel_drawing(self) -> None:
        self._drag_from = self._drag_to = None
        if self.pending:
            self.pending = []
            self.drawing_changed.emit()
        self.update()

    # -- geometry --------------------------------------------------------------

    def image_rect(self) -> QRectF:
        if self._picture.isNull():
            return super().image_rect()
        scale = min(self.width() / self._picture.width(), self.height() / self._picture.height())
        width, height = self._picture.width() * scale, self._picture.height() * scale
        return QRectF((self.width() - width) / 2, (self.height() - height) / 2, width, height)

    def image_point(self, point: QPointF) -> list[float]:
        rect = self.image_rect()
        return [
            clamp((point.x() - rect.left()) / max(1.0, rect.width())),
            clamp((point.y() - rect.top()) / max(1.0, rect.height())),
        ]

    def _widget_point(self, point: list[float] | tuple[float, float], rect: QRectF) -> QPointF:
        return QPointF(rect.left() + point[0] * rect.width(), rect.top() + point[1] * rect.height())

    # -- input -----------------------------------------------------------------

    def mousePressEvent(self, event: QMouseEvent) -> None:
        if not self.isEnabled() or not self.image_rect().contains(event.position()):
            return
        self.setFocus()
        point = self.image_point(event.position())
        if event.button() == Qt.MouseButton.RightButton:
            if self.pending:
                self.pending.pop()
                self.drawing_changed.emit()
                self.update()
            return
        if event.button() != Qt.MouseButton.LeftButton:
            return
        if self.mode == RECT:
            self._drag_from = self._drag_to = point
            self.update()
            return
        if len(self.pending) >= 3:
            first = self._widget_point(self.pending[0], self.image_rect())
            if (first - event.position()).manhattanLength() < _CLOSE_DISTANCE:
                self.finish_polygon()
                return
        if len(self.pending) < MAX_POINTS:
            self.pending.append(point)
            self.drawing_changed.emit()
            self.update()

    def mouseMoveEvent(self, event: QMouseEvent) -> None:
        if self._drag_from is not None:
            self._drag_to = self.image_point(event.position())
            self.update()

    def mouseReleaseEvent(self, event: QMouseEvent) -> None:
        if self._drag_from is None or event.button() != Qt.MouseButton.LeftButton:
            return
        start, end = self._drag_from, self.image_point(event.position())
        self._drag_from = self._drag_to = None
        mask = rect_mask((start[0], start[1]), (end[0], end[1]))
        if mask is not None:
            self.add_mask(mask)
        self.update()

    def mouseDoubleClickEvent(self, event: QMouseEvent) -> None:
        if self.mode == POLYGON:
            self.finish_polygon()

    def keyPressEvent(self, event: QKeyEvent) -> None:
        if event.key() in (Qt.Key.Key_Return, Qt.Key.Key_Enter) and self.pending:
            self.finish_polygon()
        elif event.key() == Qt.Key.Key_Escape and (self.pending or self._drag_from):
            self.cancel_drawing()
        elif event.key() in (Qt.Key.Key_Delete, Qt.Key.Key_Backspace) and not self.pending:
            self.remove_selected()
        else:
            super().keyPressEvent(event)

    # -- painting --------------------------------------------------------------

    def _placeholder_text(self) -> str:
        return self.placeholder

    def _paint_background(self, painter: QPainter, rect: QRectF) -> bool:
        if self._picture.isNull():
            return False
        painter.drawPixmap(rect, self._picture, QRectF(self._picture.rect()))
        return True

    def _paint_overlay(self, painter: QPainter, rect: QRectF) -> None:
        outline = QColor(OUTLINE_COLOR)
        for index, mask in enumerate(self._masks):
            selected = index == self.selected
            painter.setPen(QPen(outline, 2.5 if selected else 1.2))
            # Nearly opaque: what the recording shows there is black.
            painter.setBrush(QColor(0, 0, 0, 215 if selected else 235))
            # Filled as the recorder fills it: a polygon that crosses itself
            # has no holes (non-zero winding).
            painter.drawPolygon(
                QPolygonF([self._widget_point(p, rect) for p in corners(mask)]),
                Qt.FillRule.WindingFill,
            )
        if self._drag_from is not None and self._drag_to is not None:
            dashed = QPen(outline, 2)
            dashed.setStyle(Qt.PenStyle.DashLine)
            painter.setPen(dashed)
            painter.setBrush(QColor(0, 0, 0, 160))
            painter.drawRect(
                QRectF(
                    self._widget_point(self._drag_from, rect),
                    self._widget_point(self._drag_to, rect),
                ).normalized()
            )
        if self.pending:
            points = [self._widget_point(p, rect) for p in self.pending]
            dashed = QPen(outline, 2)
            dashed.setStyle(Qt.PenStyle.DashLine)
            painter.setPen(dashed)
            painter.setBrush(QColor(0, 0, 0, 160) if len(points) >= 3 else Qt.BrushStyle.NoBrush)
            if len(points) >= 3:
                painter.drawPolygon(QPolygonF(points), Qt.FillRule.WindingFill)
            else:
                painter.drawPolyline(QPolygonF(points))
            painter.setPen(QPen(outline, 2))
            painter.setBrush(QColor("#ffffff"))
            for point in points:
                painter.drawEllipse(point, 4.5, 4.5)


def _describe(mask: dict[str, Any], index: int) -> str:
    kind = "Rectangle" if mask.get("shape") == RECT else f"Polygon, {len(mask['points'])} corners"
    name = str(mask.get("name") or f"Mask {index + 1}")
    return f"{name}\n{kind}"


class PrivacyMaskEditor(QWidget):
    """The mask canvas and its list. ``masks()`` is what to save;
    ``edited()`` says whether that differs from what it was given."""

    changed = Signal()

    def __init__(
        self,
        masks: list[dict[str, Any]],
        *,
        endpoint: str | None = None,
        camera_id: str | None = None,
        editable: bool = True,
        parent: QWidget | None = None,
    ) -> None:
        super().__init__(parent)
        self._camera_id = camera_id
        self._original = deepcopy(masks)
        self._snapshots = SnapshotSource(endpoint, self)
        self._snapshots.picture.connect(self._on_picture)
        self._snapshots.failed.connect(self._on_no_picture)

        layout = QHBoxLayout(self)
        layout.setContentsMargins(0, 0, 0, 0)
        layout.setSpacing(12)
        picture_column = QVBoxLayout()
        picture_column.setSpacing(8)
        self.canvas = PrivacyMaskCanvas()
        self.canvas.setToolTip("Drag to draw a rectangle")
        self.canvas.set_masks(masks)
        self.canvas.changed.connect(self._refresh)
        self.canvas.drawing_changed.connect(self._sync_buttons)
        picture_column.addWidget(self.canvas)
        self.status = QLabel(
            "" if camera_id else "The camera's picture appears here once the camera is added."
        )
        self.status.setWordWrap(True)
        set_label_role(self.status, "hint")
        picture_column.addWidget(self.status)
        self.snapshot_button = QPushButton("Refresh Picture")
        self.snapshot_button.setToolTip("Take a new picture from the camera to draw on")
        set_button_variant(self.snapshot_button, "secondary")
        self.snapshot_button.clicked.connect(self.load_snapshot)
        self.snapshot_button.setEnabled(bool(camera_id))
        picture_column.addWidget(self.snapshot_button, 0, Qt.AlignmentFlag.AlignLeft)
        #: Shown to those who may change the masks (``set_editable``).
        self.tip = QLabel(CAMERA_MASKING_TIP)
        self.tip.setObjectName("privacyMaskTip")
        self.tip.setWordWrap(True)
        set_label_role(self.tip, "hint")
        picture_column.addWidget(self.tip)
        layout.addLayout(picture_column, 3)

        side = QVBoxLayout()
        side.setSpacing(8)
        draw_label = QLabel("Draw")
        set_label_role(draw_label, "sectionLabel")
        side.addWidget(draw_label)
        self.mode = Segmented([("Rectangle", RECT), ("Polygon", POLYGON)])
        self.mode.changed.connect(self._on_mode)
        side.addWidget(self.mode)
        self.finish_button = QPushButton("Finish Polygon")
        self.finish_button.setToolTip("Close the polygon (or click its first corner)")
        set_button_variant(self.finish_button, "secondary")
        self.finish_button.clicked.connect(self.canvas.finish_polygon)
        side.addWidget(self.finish_button)
        masks_label = QLabel("Masks")
        set_label_role(masks_label, "sectionLabel")
        side.addWidget(masks_label)
        self.picker = QListWidget()
        self.picker.setObjectName("privacyMaskList")
        self.picker.setAccessibleName("Privacy masks")
        self.picker.setMinimumWidth(180)
        self.picker.currentRowChanged.connect(self._select)
        side.addWidget(self.picker, 1)
        self.remove_button = QPushButton("Remove Mask")
        set_button_variant(self.remove_button, "ghost")
        self.remove_button.clicked.connect(self.canvas.remove_selected)
        side.addWidget(self.remove_button)
        self.clear_button = QPushButton("Clear All")
        set_button_variant(self.clear_button, "ghost")
        self.clear_button.clicked.connect(self.canvas.clear)
        side.addWidget(self.clear_button)
        layout.addLayout(side, 1)

        self._editable = editable
        self.set_editable(editable)
        self._refresh()

    # -- what to save ----------------------------------------------------------

    def masks(self) -> list[dict[str, Any]]:
        return self.canvas.masks()

    def edited(self) -> bool:
        return self.masks() != self._original

    def drawing(self) -> bool:
        """A polygon is being drawn and not yet closed."""
        return bool(self.canvas.pending)

    def set_editable(self, editable: bool) -> None:
        self._editable = editable
        self.canvas.setEnabled(editable)
        self.mode.setEnabled(editable)
        self.tip.setVisible(editable)
        self._sync_buttons()

    # -- the picture -----------------------------------------------------------

    def load_snapshot(self) -> None:
        if not self._camera_id or self._snapshots.busy:
            return
        self.snapshot_button.setEnabled(False)
        set_status_tone(self.status, "muted")
        self.status.setText("Taking a picture from the camera…")
        self.canvas.set_placeholder("Loading the camera picture…")
        self._snapshots.load(self._camera_id)

    def stop(self) -> None:
        """Let a running picture request go (the dialog is closing)."""
        self._snapshots.stop()

    def _on_picture(self, picture: QPixmap) -> None:
        self.snapshot_button.setEnabled(bool(self._camera_id))
        # Without the black bars around a picture of another shape than the
        # snapshot's: the masks are drawn on the camera's picture itself.
        x, y, width, height = picture_area(
            picture.width(), picture.height(), self._snapshots.aspect
        )
        self.canvas.set_snapshot(picture.copy(x, y, width, height))
        set_status_tone(self.status, "muted")
        self.status.setText(
            "Masks already saved are black in this picture too: it is taken as recorded."
            if self._original
            else ""
        )

    def _on_no_picture(self, text: str) -> None:
        self.snapshot_button.setEnabled(bool(self._camera_id))
        self.canvas.set_placeholder("No camera picture: draw on the blank frame")
        set_status_tone(self.status, "muted")
        self.status.setText(text)

    # -- list and buttons ------------------------------------------------------

    def _on_mode(self, mode: object) -> None:
        self.canvas.set_mode(str(mode))
        self.canvas.setToolTip(
            "Drag to draw a rectangle"
            if mode == RECT
            else "Click each corner; click the first corner, double-click or press Enter to "
            "close; right-click removes the last corner"
        )
        self._sync_buttons()

    def _refresh(self) -> None:
        masks = self.canvas.masks()
        self.picker.blockSignals(True)
        self.picker.clear()
        for index, mask in enumerate(masks):
            self.picker.addItem(QListWidgetItem(_describe(mask, index)))
        if not masks:
            item = QListWidgetItem("No masks\nThe whole picture is kept")
            item.setFlags(Qt.ItemFlag.NoItemFlags)
            self.picker.addItem(item)
        else:
            self.picker.setCurrentRow(self.canvas.selected)
        self.picker.blockSignals(False)
        self._sync_buttons()
        self.changed.emit()

    def _select(self, index: int) -> None:
        if 0 <= index < len(self.canvas.masks()):
            self.canvas.selected = index
            self.canvas.update()
        self._sync_buttons()

    def _sync_buttons(self) -> None:
        has_masks = bool(self.canvas.masks())
        self.finish_button.setVisible(self.mode.value() == POLYGON)
        self.finish_button.setEnabled(self._editable and len(self.canvas.pending) >= 3)
        self.remove_button.setEnabled(self._editable and 0 <= self.canvas.selected and has_masks)
        self.clear_button.setEnabled(self._editable and has_masks)
