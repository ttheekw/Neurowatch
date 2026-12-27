"""Search recorded pictures for changes inside a user-drawn rectangle."""

from __future__ import annotations

import base64
from copy import deepcopy
from typing import Any

from PySide6.QtCore import QPointF, QRectF, QSize, Qt, Signal
from PySide6.QtGui import QColor, QMouseEvent, QPainter, QPaintEvent, QPen, QPixmap
from PySide6.QtWidgets import (
    QComboBox,
    QDialog,
    QGridLayout,
    QHBoxLayout,
    QLabel,
    QListWidget,
    QListWidgetItem,
    QProgressBar,
    QPushButton,
    QVBoxLayout,
    QWidget,
)

from neurowatch.ipc.sync_client import SyncIpcClient
from neurowatch.models.camera import CameraConfig
from neurowatch.theme import (
    active_colors,
    apply_dialog_theme,
    set_button_variant,
    set_label_role,
    style_calendar,
)
from neurowatch.utils import recorder_time
from neurowatch.utils.threads import Worker, retire
from neurowatch.widgets.window_chrome import install_dialog_chrome, resize_window

_OPENING_SIZE = QSize(900, 600)


class AreaPicture(QWidget):
    """Draw in normalized picture coordinates, excluding the surrounding bars."""

    changed = Signal()

    def __init__(self) -> None:
        super().__init__()
        self.setMinimumSize(400, 225)
        self.setAccessibleName("Drag a rectangle on the recorded camera picture")
        self.picture = QPixmap()
        self.aspect = 4 / 3
        self.area = QRectF()
        self._anchor: QPointF | None = None

    def set_picture(self, picture: QPixmap, aspect: float = 4 / 3) -> None:
        self.picture = picture
        self.aspect = aspect if 0.1 <= aspect <= 10 else 4 / 3
        self.area = QRectF()
        self._anchor = None
        self.update()
        self.changed.emit()

    def picture_rect(self) -> QRectF:
        width = min(float(self.width()), self.height() * self.aspect)
        height = width / self.aspect
        return QRectF((self.width() - width) / 2, (self.height() - height) / 2, width, height)

    def selection(self) -> dict[str, float] | None:
        if self.picture.isNull() or self.area.width() < 1 / 320 or self.area.height() < 1 / 240:
            return None
        return {
            "left": self.area.left(),
            "top": self.area.top(),
            "right": self.area.right(),
            "bottom": self.area.bottom(),
        }

    def _normalized(self, point: QPointF) -> QPointF:
        rect = self.picture_rect()
        return QPointF(
            max(0.0, min(1.0, (point.x() - rect.left()) / rect.width())),
            max(0.0, min(1.0, (point.y() - rect.top()) / rect.height())),
        )

    def mousePressEvent(self, event: QMouseEvent) -> None:
        if (
            event.button() == Qt.MouseButton.LeftButton
            and not self.picture.isNull()
            and self.picture_rect().contains(event.position())
        ):
            self._anchor = self._normalized(event.position())
            self.area = QRectF()
            self.update()
            self.changed.emit()

    def mouseMoveEvent(self, event: QMouseEvent) -> None:
        if self._anchor is not None:
            self.area = QRectF(self._anchor, self._normalized(event.position())).normalized()
            self.update()

    def mouseReleaseEvent(self, event: QMouseEvent) -> None:
        if event.button() == Qt.MouseButton.LeftButton and self._anchor is not None:
            self.mouseMoveEvent(event)
            self._anchor = None
            self.changed.emit()

    def paintEvent(self, _event: QPaintEvent) -> None:
        painter = QPainter(self)
        painter.setRenderHint(QPainter.RenderHint.SmoothPixmapTransform)
        colors = active_colors()
        painter.fillRect(self.rect(), QColor(colors.surface_sunken))
        if self.picture.isNull():
            painter.setPen(QColor(colors.border))
            painter.drawRect(self.rect().adjusted(0, 0, -1, -1))
            painter.setPen(QColor(colors.text_muted))
            painter.drawText(self.rect(), Qt.AlignmentFlag.AlignCenter, "No picture loaded")
            return
        rect = self.picture_rect()
        painter.drawPixmap(rect, self.picture, QRectF(self.picture.rect()))
        if not self.area.isEmpty():
            selection = QRectF(
                rect.left() + self.area.left() * rect.width(),
                rect.top() + self.area.top() * rect.height(),
                self.area.width() * rect.width(),
                self.area.height() * rect.height(),
            )
            painter.setPen(QPen(QColor("#ffb642"), 2))
            painter.setBrush(QColor(255, 182, 66, 45))
            painter.drawRect(selection)


class SearchWorker(Worker):
    """Poll the recorder job, including delivering cancellation after a start."""

    progress = Signal(int)
    done = Signal(object)

    def __init__(self, endpoint: str, params: dict[str, Any]) -> None:
        super().__init__()
        self._endpoint = endpoint
        self._params = params

    def run(self) -> None:
        client = SyncIpcClient(endpoint=self._endpoint)
        job: dict[str, Any] | None = None
        try:
            started = client.call("playback.motion_search_start", self._params)
            job = {"camera_id": self._params["camera_id"], "job_id": started["job_id"]}
            cancelled = False
            while True:
                if self.isInterruptionRequested() and not cancelled:
                    client.call("playback.motion_search_cancel", job)
                    cancelled = True
                status = client.call("playback.motion_search_status", job)
                self.progress.emit(int(status["progress"]))
                if status["state"] != "running":
                    self.done.emit(status)
                    return
                self.msleep(250)
        except Exception as exc:
            if job is not None:
                try:
                    client.call("playback.motion_search_cancel", job)
                except Exception:
                    pass
            self.done.emit(exc)


class MotionAreaSearch(QDialog):
    review_requested = Signal(str, object)

    def __init__(
        self,
        endpoint: str,
        cameras: list[CameraConfig],
        camera_id: str | None,
        start_ms: int,
        end_ms: int,
        parent: QWidget | None = None,
    ) -> None:
        super().__init__(parent)
        self.setWindowTitle("Search recordings for motion")
        self._endpoint = endpoint
        self._camera_masks = {camera.id: deepcopy(camera.privacy_masks) for camera in cameras}
        self._worker: SearchWorker | None = None
        self._preview = False
        self._range_ms = (start_ms, end_ms)

        apply_dialog_theme(self)
        layout = install_dialog_chrome(self, "Search recordings for motion", resizable=True)
        choices = QGridLayout()
        choices.setHorizontalSpacing(12)
        choices.setVerticalSpacing(4)
        self.camera = QComboBox()
        self.camera.setMinimumWidth(160)
        for camera in cameras:
            self.camera.addItem(camera.name, camera.id)
        if camera_id is not None:
            self.camera.setCurrentIndex(max(0, self.camera.findData(camera_id)))
        self.start = recorder_time.datetime_edit(start_ms)
        self.end = recorder_time.datetime_edit(end_ms)
        for field in (self.start, self.end):
            field.setCalendarPopup(True)
            field.setDisplayFormat("yyyy-MM-dd HH:mm")
            field.setToolTip(recorder_time.shown_in_text())
            style_calendar(field.calendarWidget())
        named: tuple[tuple[str, QWidget], ...] = (
            ("Camera", self.camera),
            ("From", self.start),
            ("To", self.end),
        )
        for column, (name, widget) in enumerate(named):
            label = QLabel(name)
            set_label_role(label, "sectionLabel")
            label.setBuddy(widget)
            widget.setAccessibleName(name)
            choices.addWidget(label, 0, column)
            choices.addWidget(widget, 1, column)
        self.load_picture = QPushButton("Load Picture")
        self.load_picture.setToolTip("Show a recorded picture from this time range to draw on")
        set_button_variant(self.load_picture, "secondary")
        self.load_picture.clicked.connect(lambda: self._launch(preview=True))
        choices.addWidget(self.load_picture, 1, len(named))
        choices.setColumnStretch(0, 1)
        layout.addLayout(choices)
        zone = QLabel(recorder_time.shown_in_text())
        set_label_role(zone, "hint")
        layout.addWidget(zone)

        body = QHBoxLayout()
        body.setSpacing(16)
        self.canvas = AreaPicture()
        self.canvas.changed.connect(self._update_controls)
        body.addWidget(self.canvas, 5)
        found = QVBoxLayout()
        found.setSpacing(4)
        self.found = QLabel("Changes found")
        set_label_role(self.found, "sectionLabel")
        found.addWidget(self.found)
        self.results = QListWidget()
        self.results.setMinimumWidth(210)
        self.results.setAccessibleName("Changed moments; double-click or press Enter to review")
        self.results.itemActivated.connect(self._review)
        found.addWidget(self.results, 1)
        body.addLayout(found, 2)
        layout.addLayout(body, 1)

        self.status = QLabel("Choose a camera and time range, then load a picture.")
        self.status.setWordWrap(True)
        layout.addWidget(self.status)
        self.progress = QProgressBar()
        self.progress.setRange(0, 100)
        self.progress.setTextVisible(False)
        self.progress.setAccessibleName("Search progress")
        # Its place stays, so nothing moves when a search starts or ends.
        policy = self.progress.sizePolicy()
        policy.setRetainSizeWhenHidden(True)
        self.progress.setSizePolicy(policy)
        layout.addWidget(self.progress)
        info = QLabel(
            "Up to 24 hours per search. Very brief or faint movement can be missed, and "
            "shadows can count as movement."
        )
        info.setWordWrap(True)
        set_label_role(info, "hint")
        layout.addWidget(info)

        bottom = QHBoxLayout()
        self.cancel = QPushButton("Cancel Search")
        set_button_variant(self.cancel, "secondary")
        self.cancel.clicked.connect(self._cancel)
        bottom.addWidget(self.cancel)
        bottom.addStretch(1)
        close = QPushButton("Close")
        set_button_variant(close, "secondary")
        close.clicked.connect(self.close)
        bottom.addWidget(close)
        self.review = QPushButton("Review Selected Moment")
        set_button_variant(self.review, "secondary")
        self.review.clicked.connect(self._review_selected)
        self.results.currentItemChanged.connect(lambda *_: self._update_controls())
        bottom.addWidget(self.review)
        self.search = QPushButton("Search Area")
        set_button_variant(self.search, "primary")
        self.search.clicked.connect(lambda: self._launch(preview=False))
        bottom.addWidget(self.search)
        layout.addLayout(bottom)
        self.camera.currentIndexChanged.connect(self._invalidate)
        self.start.dateTimeChanged.connect(self._invalidate)
        self.end.dateTimeChanged.connect(self._invalidate)
        self._update_controls()
        # Not resize(): on Wayland the window is the screen's, and the card in it
        # would open as narrow as its content allows.
        resize_window(self, _OPENING_SIZE.expandedTo(self.minimumSizeHint()))

    def cameras_changed(self, cameras: list[CameraConfig]) -> bool:
        """Discard a drawing picture if its camera or saved masks changed."""
        return self._camera_masks != {camera.id: camera.privacy_masks for camera in cameras}

    def _invalidate(self) -> None:
        self._range_ms = self._picked_range()
        self.canvas.set_picture(QPixmap())
        self.results.clear()
        self.progress.setValue(0)
        self.status.setText("Load a picture from the selected recording range.")
        self._update_controls()

    def _update_controls(self) -> None:
        busy = self._worker is not None
        for field in (self.camera, self.start, self.end, self.canvas):
            field.setEnabled(not busy)
        self.load_picture.setEnabled(not busy and self.camera.count() > 0)
        self.search.setEnabled(not busy and self.canvas.selection() is not None)
        self.cancel.setEnabled(
            self._worker is not None and not self._worker.isInterruptionRequested()
        )
        # The next step stands out: first a picture, then the search.
        set_button_variant(
            self.load_picture, "primary" if self.canvas.picture.isNull() else "secondary"
        )
        self.cancel.setVisible(busy)
        self.progress.setVisible(busy)
        self.review.setEnabled(not busy and self.results.currentItem() is not None)

    def _picked_range(self) -> tuple[int, int]:
        return (
            recorder_time.ms_from_qdatetime(
                recorder_time.to_minute(self.start.dateTime()), near_ms=self._range_ms[0]
            ),
            recorder_time.ms_from_qdatetime(
                recorder_time.to_minute(self.end.dateTime()), near_ms=self._range_ms[1]
            ),
        )

    def _launch(self, *, preview: bool) -> None:
        if self._worker is not None:
            return
        start_ms, end_ms = self._picked_range()
        if not 0 < end_ms - start_ms <= 24 * 60 * 60 * 1000:
            self.status.setText("Choose a time range longer than zero and up to 24 hours.")
            return
        params: dict[str, Any] = {
            "camera_id": self.camera.currentData(),
            "start_ms": start_ms,
            "end_ms": end_ms,
        }
        if preview:
            self.canvas.set_picture(QPixmap())
        else:
            area = self.canvas.selection()
            if area is None:
                return
            params["area"] = area
        self.results.clear()
        self.progress.setValue(0)
        self._preview = preview
        worker = SearchWorker(self._endpoint, params)
        worker.progress.connect(self.progress.setValue)
        worker.done.connect(self._done)
        worker.finished.connect(worker.deleteLater)
        self._worker = worker
        self.status.setText(
            "Loading recorded picture…" if preview else "Searching recorded pictures…"
        )
        self._update_controls()
        worker.start()

    def _cancel(self) -> None:
        if self._worker is not None:
            self._worker.requestInterruption()
            self.status.setText("Cancelling…")
            self._update_controls()

    def _done(self, result: object) -> None:
        self._worker = None
        if not isinstance(result, dict):
            self.status.setText(f"Search unavailable: {result}")
        elif result["state"] == "failed":
            self.status.setText(str(result["message"]))
        elif self._preview:
            picture = QPixmap()
            if result["state"] == "complete" and result.get("picture_b64"):
                try:
                    picture.loadFromData(base64.b64decode(result["picture_b64"], validate=True))
                except (ValueError, TypeError):
                    pass
            if picture.isNull():
                self.status.setText("Picture loading cancelled or no picture available.")
            else:
                self.canvas.set_picture(picture, float(result["aspect"]))
                at = recorder_time.qdatetime_for(int(result["picture_at_ms"])).toString(
                    "yyyy-MM-dd HH:mm:ss"
                )
                self.status.setText(f"Picture from {at}. Drag a rectangle, then Search Area.")
        else:
            several_days = self.start.date() != self.end.date()
            for hit in result.get("hits", []):
                start, end = int(hit["start_ms"]), int(hit["end_ms"])
                first, last = (recorder_time.qdatetime_for(at) for at in (start, end))
                day = first.toString("MM-dd ") if several_days else ""
                item = QListWidgetItem(
                    f"{day}{first.toString('HH:mm:ss')} – {last.toString('HH:mm:ss')}"
                )
                item.setToolTip(
                    f"{first.toString('yyyy-MM-dd HH:mm:ss.zzz')} – "
                    f"{last.toString('yyyy-MM-dd HH:mm:ss.zzz')}"
                )
                item.setData(Qt.ItemDataRole.UserRole, start)
                self.results.addItem(item)
            if self.results.count():
                self.results.setCurrentRow(0)
            summary = (
                "Cancelled. Partial results."
                if result["state"] == "cancelled"
                else "No changes found in this area."
                if not self.results.count()
                else "1 changed moment found."
                if self.results.count() == 1
                else f"{self.results.count()} changed moments found."
            )
            if result.get("sampled_frames", 0) < 2 and result["state"] == "complete":
                summary = "Too few recorded pictures to compare."
            if result.get("skipped_files"):
                summary += f" {result['skipped_files']} unreadable recording files skipped."
            if result.get("message"):
                summary += f" {result['message']}"
            self.status.setText(summary)
        self._update_controls()

    def _review_selected(self) -> None:
        item = self.results.currentItem()
        if item is not None:
            self._review(item)

    def _review(self, item: QListWidgetItem) -> None:
        if self._worker is None:
            self.review_requested.emit(
                str(self.camera.currentData()), item.data(Qt.ItemDataRole.UserRole)
            )

    def done(self, result: int) -> None:
        if self._worker is not None:
            worker, self._worker = self._worker, None
            worker.requestInterruption()
            worker.done.disconnect(self._done)
            retire(worker)
        super().done(result)
