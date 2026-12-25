"""Tune Detection: one camera's recent events of one object kind as
pictures, each with its score and box size, sortable, with a preview of
limits ("hide score below X", "smaller than Y%") and how many events they
would keep or hide.

Read-only: it never changes a detector's settings. Events come from
``events.list`` and pictures from the saved event pictures
(``events.thumbnail``, through :class:`EventImageLoader`), which already
have privacy masks applied; nothing here decodes video or shows a live
picture. Opening an event closes the dialog and leaves ``chosen_event``
for the page that opened it (a camera's plugin settings) to play.
"""

from __future__ import annotations

from typing import Any

from PySide6.QtCore import (
    QAbstractListModel,
    QModelIndex,
    QObject,
    QPersistentModelIndex,
    QRectF,
    QSize,
    Qt,
    Signal,
)
from PySide6.QtGui import QColor, QFont, QPainter, QPen
from PySide6.QtWidgets import (
    QAbstractItemView,
    QComboBox,
    QDialog,
    QDialogButtonBox,
    QDoubleSpinBox,
    QFrame,
    QGridLayout,
    QHBoxLayout,
    QLabel,
    QListView,
    QPushButton,
    QScrollArea,
    QSpinBox,
    QStyle,
    QStyledItemDelegate,
    QStyleOptionViewItem,
    QVBoxLayout,
    QWidget,
)

from neurowatch.ipc.sync_client import SyncIpcClient
from neurowatch.models import detection_tuning as tuning
from neurowatch.models.camera import CameraConfig
from neurowatch.models.detection_tuning import KindChoice, Limits, Sample
from neurowatch.models.event_images import box_on_picture
from neurowatch.models.events import Event, full_time_text, when_text
from neurowatch.theme import (
    active_colors,
    apply_dialog_theme,
    set_button_variant,
    set_label_role,
    set_status_tone,
    style_button_box,
)
from neurowatch.utils.threads import Worker, retire
from neurowatch.widgets.event_list import EventImageLoader, paint_kind_tile
from neurowatch.widgets.wheel_guard import guard_wheel
from neurowatch.widgets.window_chrome import install_dialog_chrome

SAMPLE_ROLE = int(Qt.ItemDataRole.UserRole) + 20

#: A tile: the picture, then two lines of text.
PICTURE = QSize(196, 110)
TILE = QSize(PICTURE.width() + 16, PICTURE.height() + 56)

INTRO = (
    "Recent events of one kind, each with its score (the highest the detector gave the "
    "object during the event) and its box in the saved picture: size as a percent of the "
    "picture's area (width × height), and shape as width ÷ height. Sort them to find the "
    "false alarms, mark them, and preview limits below. Nothing here changes the detector: "
    "set the limits you choose in the settings this was opened from, in the kind's "
    "row under What to detect (Confidence; Confirmed at and the box limits under "
    "Fine-tune)."
)


class _ListWorker(Worker):
    done = Signal(int, object)  # generation, reply or Exception

    def __init__(self, endpoint: str | None, params: dict[str, Any], generation: int) -> None:
        super().__init__()
        self._endpoint, self._params, self._generation = endpoint, params, generation

    def run(self) -> None:
        try:
            result: object = SyncIpcClient(endpoint=self._endpoint).call(
                "events.list", self._params
            )
        except Exception as error:  # shown in the dialog
            result = error
        self.done.emit(self._generation, result)


# ── Tiles ──────────────────────────────────────────────────────────────────


class TuningModel(QAbstractListModel):
    """The samples shown, in order, with what the previewed limits hide and
    which the user marked as false alarms."""

    def __init__(self, parent: QObject | None = None) -> None:
        super().__init__(parent)
        self.samples: list[Sample] = []
        self.limits = Limits()
        self.marked: set[int] = set()

    def rowCount(self, parent: QModelIndex | QPersistentModelIndex = QModelIndex()) -> int:  # noqa: B008, N802
        return 0 if parent.isValid() else len(self.samples)

    def data(self, index: QModelIndex | QPersistentModelIndex, role: int = 0) -> object:
        if not index.isValid() or not 0 <= index.row() < len(self.samples):
            return None
        sample = self.samples[index.row()]
        if role == SAMPLE_ROLE:
            return sample
        if role in (Qt.ItemDataRole.DisplayRole, Qt.ItemDataRole.AccessibleTextRole):
            return self.describe(sample)
        if role == Qt.ItemDataRole.ToolTipRole:
            return f"{self.describe(sample)}\n{full_time_text(sample.event.start_ms)}"
        return None

    def describe(self, sample: Sample) -> str:
        parts = [f"Score {tuning.score_text(sample)}", f"box {tuning.size_text(sample)}"]
        if shape := tuning.shape_text(sample):
            parts.append(f"shape {shape}")
        text = ", ".join(parts)
        if sample.event.id in self.marked:
            text += ", marked as a false alarm"
        if reasons := self.limits.reasons(sample):
            text += ", hidden by " + " and ".join(reasons)
        return text

    def set_samples(self, samples: list[Sample]) -> None:
        self.beginResetModel()
        self.samples = samples
        self.endResetModel()

    def set_limits(self, limits: Limits) -> None:
        self.limits = limits
        self._changed()

    def set_marked(self, marked: set[int]) -> None:
        self.marked = set(marked)
        self._changed()

    def row_of(self, event_id: int) -> int | None:
        return next((i for i, s in enumerate(self.samples) if s.event.id == event_id), None)

    def _changed(self) -> None:
        if self.samples:
            self.dataChanged.emit(self.index(0), self.index(len(self.samples) - 1))


class TuningDelegate(QStyledItemDelegate):
    """A tile: the saved picture with the object's box drawn on it, the
    score and time, then the box's size and shape."""

    def __init__(self, model: TuningModel, loader: EventImageLoader, parent: QObject) -> None:
        super().__init__(parent)
        self._model = model
        self._loader = loader
        self.colors = active_colors()

    def sizeHint(
        self,
        option: QStyleOptionViewItem,
        index: QModelIndex | QPersistentModelIndex,
    ) -> QSize:
        return TILE

    def paint(
        self,
        painter: QPainter,
        option: QStyleOptionViewItem,
        index: QModelIndex | QPersistentModelIndex,
    ) -> None:
        sample = index.data(SAMPLE_ROLE)
        if not isinstance(sample, Sample):
            return
        c = self.colors
        painter.save()
        painter.setRenderHint(QPainter.RenderHint.Antialiasing)
        rect = QRectF(option.rect).adjusted(3, 3, -3, -3)
        selected = bool(option.state & QStyle.StateFlag.State_Selected)
        hovered = bool(option.state & QStyle.StateFlag.State_MouseOver)
        marked = sample.event.id in self._model.marked
        hidden = self._model.limits.hides(sample)
        back = QColor(c.accent_subtle if selected else c.hover if hovered else c.surface_raised)
        painter.setPen(Qt.PenStyle.NoPen)
        painter.setBrush(back)
        painter.drawRoundedRect(rect, 8, 8)
        if marked or selected:
            painter.setBrush(Qt.BrushStyle.NoBrush)
            painter.setPen(QPen(QColor(c.error if marked else c.accent), 2))
            painter.drawRoundedRect(rect.adjusted(1, 1, -1, -1), 8, 8)

        frame = QRectF(rect.left() + 5, rect.top() + 5, PICTURE.width(), PICTURE.height())
        pixmap = self._loader.thumbnail(sample.event.id) if sample.event.has_image else None
        if pixmap is not None and not pixmap.isNull():
            painter.setPen(Qt.PenStyle.NoPen)
            painter.setBrush(QColor(c.surface_sunken))
            painter.drawRoundedRect(frame, 6, 6)
            # Unclipped, so the box lands where it was.
            scale = min(frame.width() / pixmap.width(), frame.height() / pixmap.height())
            shown = QRectF(0, 0, pixmap.width() * scale, pixmap.height() * scale)
            shown.moveCenter(frame.center())
            painter.drawPixmap(shown, pixmap, QRectF(pixmap.rect()))
            # Where the box is on this picture, which may be cropped to the
            # object or have the box drawn on it already.
            bbox = box_on_picture(
                sample.event.bbox,
                self._loader.note(sample.event.id),
                (pixmap.width(), pixmap.height()),
            )
            if bbox is not None:
                box = QRectF(
                    shown.left() + bbox[0] * shown.width(),
                    shown.top() + bbox[1] * shown.height(),
                    bbox[2] * shown.width(),
                    bbox[3] * shown.height(),
                )
                painter.setBrush(Qt.BrushStyle.NoBrush)
                painter.setPen(QPen(QColor(c.error if marked else c.warning), 2))
                painter.drawRect(box)
        else:
            paint_kind_tile(painter, frame, sample.event.kind, c)

        if hidden:
            painter.setPen(Qt.PenStyle.NoPen)
            painter.setBrush(QColor(0, 0, 0, 150))
            painter.drawRoundedRect(frame, 6, 6)
        chips = [("False alarm", QColor(c.error))] if marked else []
        if hidden:
            chips.append(("Hidden", QColor(c.text_muted)))
        left = frame.left() + 6
        font = QFont(painter.font())
        font.setPixelSize(10)
        font.setWeight(QFont.Weight.DemiBold)
        painter.setFont(font)
        for text, color in chips:
            width = painter.fontMetrics().horizontalAdvance(text) + 12
            chip = QRectF(left, frame.top() + 6, width, 16)
            painter.setPen(Qt.PenStyle.NoPen)
            painter.setBrush(QColor(0, 0, 0, 190))
            painter.drawRoundedRect(chip, 8, 8)
            painter.setPen(color)
            painter.drawText(chip, Qt.AlignmentFlag.AlignCenter, text)
            left += width + 4

        text_color = QColor(c.text_muted if hidden else c.text)
        line = QRectF(frame.left(), frame.bottom() + 6, frame.width(), 18)
        strong = QFont(painter.font())
        strong.setPixelSize(13)
        strong.setWeight(QFont.Weight.DemiBold)
        painter.setFont(strong)
        painter.setPen(text_color)
        painter.drawText(
            line,
            int(Qt.AlignmentFlag.AlignLeft | Qt.AlignmentFlag.AlignVCenter),
            tuning.score_text(sample),
        )
        small = QFont(painter.font())
        small.setPixelSize(11)
        small.setWeight(QFont.Weight.Normal)
        painter.setFont(small)
        painter.setPen(QColor(c.text_muted))
        painter.drawText(
            line,
            int(Qt.AlignmentFlag.AlignRight | Qt.AlignmentFlag.AlignVCenter),
            when_text(sample.event.start_ms),
        )
        second = line.translated(0, 18)
        details = tuning.size_text(sample)
        if shape := tuning.shape_text(sample):
            details += f" · shape {shape}"
        painter.setPen(text_color)
        painter.drawText(
            second, int(Qt.AlignmentFlag.AlignLeft | Qt.AlignmentFlag.AlignVCenter), details
        )
        painter.restore()


# ── Dialog ─────────────────────────────────────────────────────────────────


class DetectionTuningDialog(QDialog):
    """See which detection limits would remove false alarms, for one camera
    and object kind. ``chosen_event``: the event the user opened, if any."""

    def __init__(
        self,
        endpoint: str | None,
        cameras: list[CameraConfig],
        parent: QWidget | None = None,
        *,
        camera_id: str | None = None,
    ) -> None:
        super().__init__(parent)
        self._endpoint = endpoint
        self._names = {c.id: c.name or c.id for c in cameras}
        self._events: list[Event] = []
        self._kinds: list[KindChoice] = []
        self._worker: _ListWorker | None = None
        self._generation = 0
        self._wanted_kind: tuple[str, str] | None = None
        self._shown_kind: tuple[str, str] | None = None
        #: The event the user chose to open (the dialog then closes).
        self.chosen_event: Event | None = None
        self.setWindowTitle("Tune Detection")
        self.setMinimumSize(980, 640)
        apply_dialog_theme(self)
        layout = install_dialog_chrome(self, "Tune detection", resizable=True)
        layout.setSpacing(10)

        intro = QLabel(INTRO)
        intro.setWordWrap(True)
        set_label_role(intro, "hint")
        layout.addWidget(intro)

        # ── What to show ─────────────────────────────────────────────
        choose = QHBoxLayout()
        choose.setSpacing(8)
        self.camera = QComboBox()
        self.camera.setAccessibleName("Camera")
        for cam in cameras:
            self.camera.addItem(cam.name or cam.id, cam.id)
        if camera_id is not None and (found := self.camera.findData(camera_id)) >= 0:
            self.camera.setCurrentIndex(found)
        self.kind = QComboBox()
        self.kind.setAccessibleName("Object kind")
        self.kind.setMinimumContentsLength(12)
        self.sort = QComboBox()
        self.sort.setAccessibleName("Sort by")
        for order, text in tuning.SORTS:
            self.sort.addItem(text, order)
        self.sort.setCurrentIndex(self.sort.findData("score_low"))
        self.refresh = QPushButton("Refresh")
        set_button_variant(self.refresh, "secondary")
        self.refresh.setToolTip("Read the camera's events again")
        for text, combo in (("Camera", self.camera), ("Object", self.kind), ("Sort", self.sort)):
            label = QLabel(text)
            label.setBuddy(combo)
            choose.addWidget(label)
            choose.addWidget(combo, 1)
        choose.addWidget(self.refresh)
        layout.addLayout(choose)

        # ── Preview limits ───────────────────────────────────────────
        limits = QGridLayout()
        limits.setHorizontalSpacing(14)
        limits.setVerticalSpacing(4)
        heading = QLabel("Preview limits (shown here only)")
        set_label_role(heading, "sectionLabel")
        limits.addWidget(heading, 0, 0, 1, 6)
        self.min_score = QSpinBox()
        self.min_score.setRange(0, int(tuning.SCORE_RANGE[1]))
        self.min_score.setSuffix(" %")
        self.min_score.setSpecialValueText("Off")
        self.min_score.setToolTip("Hide events whose score is below this")
        self.min_size = self._double(tuning.SIZE_RANGE, " %", "Hide boxes smaller than this")
        self.max_size = self._double(tuning.SIZE_RANGE, " %", "Hide boxes larger than this")
        self.max_size.setValue(tuning.SIZE_RANGE[1])
        self.min_shape = self._double(tuning.SHAPE_RANGE, "", "Hide boxes narrower than this")
        self.max_shape = self._double(tuning.SHAPE_RANGE, "", "Hide boxes wider than this")
        self.max_shape.setValue(tuning.SHAPE_RANGE[1])
        self.min_size.setSpecialValueText("Off")
        self.min_shape.setSpecialValueText("Off")
        self._limit_fields: tuple[tuple[str, QSpinBox | QDoubleSpinBox], ...] = (
            (tuning.CONFIDENCE_LABEL, self.min_score),
            (tuning.SMALLEST_LABEL, self.min_size),
            (tuning.LARGEST_LABEL, self.max_size),
            (tuning.NARROWEST_LABEL, self.min_shape),
            (tuning.WIDEST_LABEL, self.max_shape),
        )
        for column, (text, field) in enumerate(self._limit_fields):
            label = QLabel(text)
            set_label_role(label, "hint")
            label.setBuddy(field)
            field.setAccessibleName(f"Preview {text}")
            limits.addWidget(label, 1, column)
            limits.addWidget(field, 2, column)
        self.min_score.valueChanged.connect(self._limits_changed)
        for double in (self.min_size, self.max_size, self.min_shape, self.max_shape):
            double.valueChanged.connect(self._limits_changed)
        self.clear_limits = QPushButton("Clear Limits")
        set_button_variant(self.clear_limits, "ghost")
        self.clear_limits.clicked.connect(self.reset_limits)
        limits.addWidget(self.clear_limits, 2, len(self._limit_fields))
        layout.addLayout(limits)
        self.preview_label = QLabel()
        self.preview_label.setObjectName("tuningPreview")
        self.preview_label.setWordWrap(True)
        set_label_role(self.preview_label, "emphasis")
        layout.addWidget(self.preview_label)

        # ── Tiles and the chosen event ───────────────────────────────
        body = QHBoxLayout()
        body.setSpacing(12)
        self._images = EventImageLoader(endpoint, self)
        self.model = TuningModel(self)
        self.tiles = QListView()
        self.tiles.setObjectName("tuningTiles")
        self.tiles.setAccessibleName(
            "Recent events with score and box size; double-click to open one"
        )
        self.tiles.setModel(self.model)
        self.tiles.setViewMode(QListView.ViewMode.IconMode)
        self.tiles.setFlow(QListView.Flow.LeftToRight)
        self.tiles.setWrapping(True)
        self.tiles.setResizeMode(QListView.ResizeMode.Adjust)
        self.tiles.setMovement(QListView.Movement.Static)
        self.tiles.setUniformItemSizes(True)
        self.tiles.setGridSize(TILE)
        self.tiles.setSpacing(0)
        self.tiles.setSelectionMode(QAbstractItemView.SelectionMode.SingleSelection)
        self.tiles.setEditTriggers(QAbstractItemView.EditTrigger.NoEditTriggers)
        self.tiles.setVerticalScrollMode(QAbstractItemView.ScrollMode.ScrollPerPixel)
        self.tiles.setMouseTracking(True)
        self.tiles.viewport().setAttribute(Qt.WidgetAttribute.WA_Hover, True)
        self.delegate = TuningDelegate(self.model, self._images, self.tiles)
        self.tiles.setItemDelegate(self.delegate)
        self.tiles.selectionModel().currentChanged.connect(lambda *_: self._show_selected())
        self.tiles.doubleClicked.connect(lambda _index: self.open_selected())
        self.tiles.activated.connect(lambda _index: self.open_selected())
        self._images.ready.connect(self._picture_ready)
        body.addWidget(self.tiles, 1)

        side = QWidget()
        side.setObjectName("tuningDetails")
        side.setFixedWidth(300)
        side_layout = QVBoxLayout(side)
        side_layout.setContentsMargins(0, 0, 0, 0)
        side_layout.setSpacing(8)
        self.detail_title = QLabel("Choose an event")
        set_label_role(self.detail_title, "emphasis")
        self.detail_title.setWordWrap(True)
        side_layout.addWidget(self.detail_title)
        self.detail = QLabel(
            "Click a picture to see its score and box. Mark the false alarms: "
            "limits that would hide them are suggested here."
        )
        self.detail.setWordWrap(True)
        set_label_role(self.detail, "hint")
        side_layout.addWidget(self.detail)
        buttons = QHBoxLayout()
        self.mark = QPushButton("Mark as False Alarm")
        self.mark.setCheckable(True)
        set_button_variant(self.mark, "secondary")
        self.mark.setToolTip("Count this event as a false alarm in the suggestions below")
        self.mark.toggled.connect(self._mark_toggled)
        self.open_button = QPushButton("Open in Playback")
        set_button_variant(self.open_button, "secondary")
        self.open_button.clicked.connect(self.open_selected)
        buttons.addWidget(self.mark)
        buttons.addWidget(self.open_button)
        side_layout.addLayout(buttons)
        suggestions_title = QLabel("Suggestions")
        set_label_role(suggestions_title, "sectionLabel")
        side_layout.addWidget(suggestions_title)
        self.suggestions = QWidget()
        self._suggestion_layout = QVBoxLayout(self.suggestions)
        self._suggestion_layout.setContentsMargins(0, 0, 0, 0)
        self._suggestion_layout.setSpacing(6)
        scroll = QScrollArea()
        scroll.setWidgetResizable(True)
        scroll.setFrameShape(QFrame.Shape.NoFrame)
        scroll.setHorizontalScrollBarPolicy(Qt.ScrollBarPolicy.ScrollBarAlwaysOff)
        scroll.setWidget(self.suggestions)
        side_layout.addWidget(scroll, 1)
        body.addWidget(side)
        layout.addLayout(body, 1)

        self.status = QLabel()
        self.status.setWordWrap(True)
        set_status_tone(self.status, "muted")
        layout.addWidget(self.status)
        close = QDialogButtonBox(QDialogButtonBox.StandardButton.Close)
        close.rejected.connect(self.reject)
        style_button_box(close)
        set_button_variant(close.button(QDialogButtonBox.StandardButton.Close), "secondary")
        layout.addWidget(close)

        guard_wheel(self, self.camera, self.kind, self.sort, *(f for _t, f in self._limit_fields))
        self.camera.currentIndexChanged.connect(lambda _index: self.reload())
        self.kind.currentIndexChanged.connect(lambda _index: self._kind_changed())
        self.sort.currentIndexChanged.connect(lambda _index: self._show_samples())
        self.refresh.clicked.connect(self.reload)
        self._show_selected()
        self._update_suggestions()
        self.reload()

    @staticmethod
    def _double(bounds: tuple[float, float], suffix: str, tip: str) -> QDoubleSpinBox:
        field = QDoubleSpinBox()
        field.setRange(*bounds)
        field.setDecimals(2)
        field.setSingleStep(0.1 if bounds[1] <= 20 else 0.5)
        field.setSuffix(suffix)
        field.setToolTip(tip)
        return field

    # ── Loading ────────────────────────────────────────────────────

    def reload(self) -> None:
        """Read the chosen camera's recent object events."""
        self._stop_worker()
        camera = self.camera.currentData()
        if not isinstance(camera, str):
            self._events = []
            self._fill_kinds()
            self._status("No cameras yet.", "muted")
            return
        self._status("Loading events…", "info")
        self.refresh.setEnabled(False)
        worker = _ListWorker(self._endpoint, tuning.recent_params(camera), self._generation)
        worker.done.connect(self._on_loaded)
        self._worker = worker
        worker.start()

    def _on_loaded(self, generation: int, result: object) -> None:
        if generation != self._generation:
            return
        retire(self._worker)
        self._worker = None
        self.refresh.setEnabled(True)
        if isinstance(result, Exception) or not isinstance(result, dict):
            self._events = []
            self._fill_kinds()
            self._status(f"Events could not be read: {result}", "error")
            return
        raw = result.get("events")
        loaded = (
            [Event.from_dict(e) for e in raw if isinstance(e, dict)]
            if isinstance(raw, list)
            else []
        )
        self._events = [e for e in loaded if e is not None]
        self._fill_kinds()

    def _fill_kinds(self) -> None:
        wanted = self._wanted_kind or self.kind.currentData()
        self._kinds = tuning.object_kinds(self._events)
        self.kind.blockSignals(True)
        self.kind.clear()
        for choice in self._kinds:
            self.kind.addItem(f"{choice.label} ({choice.count})", choice.key)
        index = self.kind.findData(wanted) if wanted is not None else -1
        self.kind.setCurrentIndex(max(index, 0) if self._kinds else -1)
        self.kind.setEnabled(bool(self._kinds))
        self.kind.blockSignals(False)
        self._kind_changed()

    def _kind_changed(self) -> None:
        key = self.kind.currentData()
        kind = (str(key[0]), str(key[1])) if isinstance(key, (tuple, list)) else None
        if kind is not None:
            self._wanted_kind = kind
        # Marks belong to one kind; a refresh keeps those still listed.
        ids = {e.id for e in self._events}
        marks = self.model.marked & ids if kind == self._shown_kind else set()
        self._shown_kind = kind
        self.model.set_marked(marks)
        self._show_samples()

    def _show_samples(self) -> None:
        selected = self.selected_sample()
        samples = tuning.samples_of(self._events, self._shown_kind)
        self.model.set_samples(tuning.sort_samples(samples, str(self.sort.currentData())))
        if selected is not None and (row := self.model.row_of(selected.event.id)) is not None:
            self.tiles.setCurrentIndex(self.model.index(row))
        self._show_selected()
        self._update_preview()
        self._update_suggestions()
        if self._worker is not None:
            return
        if not self._events and isinstance(self.camera.currentData(), str):
            self._status(
                "No object events for this camera yet. NeuroWatch Detect reports them once "
                "it is set up for the camera (Plugins).",
                "muted",
            )
        elif samples:
            oldest = min(s.event.start_ms for s in samples)
            label = self.kind.currentText().rsplit(" (", 1)[0]
            limited = len(self._events) >= tuning.RECENT_LIMIT
            self._status(
                f"{len(samples)} {label} event{'s' if len(samples) != 1 else ''} since "
                f"{when_text(oldest)}"
                + (
                    f", from the camera's newest {tuning.RECENT_LIMIT} object events."
                    if limited
                    else "."
                )
                + " Without a score or box an event is never hidden by a limit.",
                "muted",
            )
        else:
            self._status("No events of this kind.", "muted")

    def _status(self, text: str, tone: str) -> None:
        set_status_tone(self.status, tone)
        self.status.setText(text)

    # ── Preview ────────────────────────────────────────────────────

    def limits(self) -> Limits:
        """The limits being previewed."""
        return Limits(
            min_score=float(self.min_score.value()),
            min_size=self.min_size.value(),
            max_size=self.max_size.value(),
            min_shape=self.min_shape.value(),
            max_shape=self.max_shape.value(),
        )

    def set_limits(self, limits: Limits) -> None:
        """Show ``limits`` in the preview fields (nothing else changes)."""
        for field, value in (
            (self.min_score, limits.min_score),
            (self.min_size, limits.min_size),
            (self.max_size, limits.max_size),
            (self.min_shape, limits.min_shape),
            (self.max_shape, limits.max_shape),
        ):
            field.blockSignals(True)
            if isinstance(field, QSpinBox):
                field.setValue(round(value))
            else:
                field.setValue(value)
            field.blockSignals(False)
        self._limits_changed()

    def reset_limits(self) -> None:
        self.set_limits(Limits())

    def _limits_changed(self) -> None:
        self.model.set_limits(self.limits())
        self._update_preview()
        self._show_selected()

    def _update_preview(self) -> None:
        result = tuning.preview(self.model.samples, self.limits(), self.model.marked)
        self.preview_label.setText(tuning.preview_text(result))
        self.clear_limits.setEnabled(self.limits().any)

    # ── The chosen event ───────────────────────────────────────────

    def selected_sample(self) -> Sample | None:
        index = self.tiles.currentIndex()
        sample = index.data(SAMPLE_ROLE) if index.isValid() else None
        return sample if isinstance(sample, Sample) else None

    def _show_selected(self) -> None:
        sample = self.selected_sample()
        self.mark.setEnabled(sample is not None)
        self.open_button.setEnabled(sample is not None and sample.event.camera_id is not None)
        self.mark.blockSignals(True)
        self.mark.setChecked(sample is not None and sample.event.id in self.model.marked)
        self._mark_text()
        self.mark.blockSignals(False)
        if sample is None:
            self.detail_title.setText("Choose an event")
            self.detail.setText(
                "Click a picture to see its score and box. Mark the false alarms: "
                "limits that would hide them are suggested here."
            )
            return
        event = sample.event
        self.detail_title.setText(
            f"{(event.detail or 'Object').strip()} · {full_time_text(event.start_ms)}"
        )
        lines = [f"Score: {tuning.score_text(sample)} (the highest during the event)"]
        if sample.size is not None and sample.width is not None and sample.height is not None:
            lines.append(
                f"Box: {tuning.size_text(sample).split(' (')[0]} of the picture "
                f"({sample.width:.0f}% wide × {sample.height:.0f}% high)"
            )
            lines.append(f"Shape: {tuning.shape_text(sample)} (width ÷ height)")
        else:
            lines.append("Box: none saved")
        if reasons := self.model.limits.reasons(sample):
            lines.append("Hidden by: " + ", ".join(reasons))
        self.detail.setText("\n".join(lines))

    def _mark_text(self) -> None:
        self.mark.setText("Unmark False Alarm" if self.mark.isChecked() else "Mark as False Alarm")

    def _mark_toggled(self, on: bool) -> None:
        self._mark_text()
        sample = self.selected_sample()
        if sample is None:
            return
        marked = set(self.model.marked)
        if on:
            marked.add(sample.event.id)
        else:
            marked.discard(sample.event.id)
        self.model.set_marked(marked)
        self._update_preview()
        self._update_suggestions()

    def _update_suggestions(self) -> None:
        while self._suggestion_layout.count():
            item = self._suggestion_layout.takeAt(0)
            widget = item.widget() if item is not None else None
            if widget is not None:
                # Gone at once, not only when the event loop deletes it.
                widget.hide()
                widget.setParent(None)
                widget.deleteLater()
        samples, marked = self.model.samples, self.model.marked
        if not marked:
            self._add_suggestion_text(
                "Mark one or more false alarms to see the limits that would hide them."
            )
            return
        found = tuning.suggest(samples, marked)
        for suggestion in found:
            row = QWidget()
            row_layout = QHBoxLayout(row)
            row_layout.setContentsMargins(0, 0, 0, 0)
            text = QLabel(suggestion.text)
            text.setWordWrap(True)
            row_layout.addWidget(text, 1)
            button = QPushButton("Preview")
            set_button_variant(button, "ghost")
            button.setAccessibleName(f"Preview {suggestion.setting} {suggestion.value:g}")
            button.setToolTip("Show this limit in the preview (nothing is saved)")
            button.clicked.connect(lambda _on=False, s=suggestion: self.set_limits(s.limits))
            row_layout.addWidget(button, 0, Qt.AlignmentFlag.AlignTop)
            self._suggestion_layout.addWidget(row)
        if not found:
            self._add_suggestion_text("No single score, size or shape limit hides them.")
        area = tuning.suggest_area(samples, marked)
        if area is not None:
            self._add_suggestion_text(area.text)
        self._add_suggestion_text(
            "Scores and boxes are from each event's saved picture; the detector checks every "
            "picture it analyses, so a limit near an event's values may still let it through."
        )
        self._suggestion_layout.addStretch(1)

    def _add_suggestion_text(self, text: str) -> None:
        label = QLabel(text)
        label.setWordWrap(True)
        set_label_role(label, "hint")
        self._suggestion_layout.addWidget(label)

    def open_selected(self) -> None:
        """Close and leave the selected event to be opened in Playback."""
        sample = self.selected_sample()
        if sample is None or sample.event.camera_id is None:
            return
        self.chosen_event = sample.event
        self.accept()

    def _picture_ready(self, event_id: int) -> None:
        row = self.model.row_of(event_id)
        if row is not None:
            self.tiles.update(self.model.index(row))

    # ── Closing ────────────────────────────────────────────────────

    def _stop_worker(self) -> None:
        self._generation += 1
        worker, self._worker = self._worker, None
        if worker is not None:
            try:
                worker.done.disconnect(self._on_loaded)
            except (RuntimeError, TypeError):
                pass
            retire(worker)
        self.refresh.setEnabled(True)

    def done(self, result: int) -> None:
        self._stop_worker()
        self._images.stop()
        super().done(result)
