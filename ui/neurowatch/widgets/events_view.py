"""The Events tab: what happened (motion, camera analytics, cameras offline,
recordings failing), newest first by day, kept current as events arrive.

Lists come from ``events.list`` on a worker thread; new events arrive from
the window's ``EventFeedWorker`` through :meth:`EventsView.add_notices`.
Selecting an event of a camera plays its clip in the details pane (the
camera's before/after padding around the event, with **Download Clip**);
double-clicking it (or **Play Recording**) asks the window to open that
moment in Playback.

By default a camera's events that happen together (two people and a car, and
the motion around them) show as one review item (:mod:`event_groups`): its
picture, all its labels, one clip from its first start to its last end.
**Each event** (beside the count) lists each stored event on its own instead;
filters always apply to the events themselves. Highest score first always
lists each event: an item has no score of its own.

The details pane's alert actions (**Why?**, **Snooze 1h**, **This was
nothing**) go through :class:`~neurowatch.ipc.alert_actions.AlertActions`,
off the GUI thread; "This was nothing" saves an ignore spot only after the
user confirms it. They change alerts only, never recording or the events.
"""

from __future__ import annotations

import logging
from typing import Any

from PySide6.QtCore import Qt, QTime, QTimer, Signal
from PySide6.QtGui import QResizeEvent, QShowEvent
from PySide6.QtWidgets import (
    QComboBox,
    QDateEdit,
    QGridLayout,
    QHBoxLayout,
    QLabel,
    QLineEdit,
    QPushButton,
    QSpinBox,
    QSplitter,
    QStackedWidget,
    QTimeEdit,
    QVBoxLayout,
    QWidget,
)

from neurowatch.ipc.alert_actions import AlertActions
from neurowatch.ipc.auth import may
from neurowatch.ipc.sync_client import SyncIpcClient
from neurowatch.models.alerts import (
    IgnoreSpot,
    spot_area_text,
    spot_kind_text,
    spot_too_large,
    suggest_ignore_spot,
)
from neurowatch.models.camera import CameraConfig
from neurowatch.models.event_groups import JOIN_GAP_MS, ReviewItem, group_events, item_of
from neurowatch.models.event_images import picture_replaced
from neurowatch.models.event_sources import EventSources
from neurowatch.models.events import (
    Event,
    matches_choices,
    matches_list_filters,
    score_key,
    time_key,
    zone_names,
)
from neurowatch.theme import (
    active_colors,
    events_stylesheet,
    set_button_variant,
    set_label_role,
    set_status_tone,
)
from neurowatch.utils import recorder_time
from neurowatch.utils.dialogs import run_dialog
from neurowatch.utils.threads import Worker, retire
from neurowatch.widgets.event_clip_player import EventClipPlayer, padding_by_camera
from neurowatch.widgets.event_list import EventImageLoader, EventListView
from neurowatch.widgets.event_preview import EventPreview
from neurowatch.widgets.wheel_guard import guard_wheel

logger = logging.getLogger(__name__)

#: Events listed at a time; "Load Older" adds as many again.
PAGE_SIZE = 200
#: Most events kept while new ones arrive (the oldest drop off; Load Older
#: reads them again). Each new event costs one row, never a redraw.
MAX_ROWS = 1000
#: Seconds of recording shown before an event when it is played.
PLAY_LEAD_MS = 5_000
#: Below this width the filters wrap and the details go under the list.
NARROW_WIDTH = 1100
#: The list and the selected event's details: half or more for the details,
#: whose clip is what an event is opened for.
SPLIT_WIDE = [590, 590]
SPLIT_STACKED = [300, 680]
#: Below this the details go under the list; beside it, the clip is larger.
STACKED_WIDTH = 760

#: Kinds the event list offers besides the recorder's choices (``events.sources``).
_EXTRA_FILTERS: tuple[tuple[str, str], ...] = (
    ("bookmark", "Bookmarks"),
    ("backend_started", "NeuroWatch started"),
)


def zone_text(zone_id: str, name: str) -> str:
    """A zone by its name, else by its id (shortened)."""
    if name:
        return name
    return f"Zone {zone_id if len(zone_id) <= 12 else zone_id[:8] + '…'}"


def _as_dict(event: Event) -> dict[str, Any]:
    """An event as the recorder sends it (for ``add_notices``)."""
    raw: dict[str, Any] = {
        "id": event.id,
        "kind": event.kind,
        "camera_id": event.camera_id,
        "start_ms": event.start_ms,
        "end_ms": event.end_ms,
        "source": event.source,
        "acknowledged": event.acknowledged,
        "kept": event.kept,
    }
    for name in ("topic", "detail", "score"):
        if getattr(event, name) is not None:
            raw[name] = getattr(event, name)
    if event.zones:
        raw["zones"] = list(event.zones)
    if event.bbox is not None:
        raw["bbox"] = list(event.bbox)
    if event.has_image:
        raw["thumbnail"] = "saved"
    if event.plugin_id:
        raw["plugin"] = {"id": event.plugin_id, "name": event.plugin_name or event.plugin_id}
    if event.legacy:
        raw["legacy"] = True
    return raw


def _ids_of(event: Event) -> tuple[int, ...]:
    """An event's id; a review item's own (its cover's) first, then its members'."""
    if isinstance(event, ReviewItem):
        return (event.id, *event.member_ids)
    return (event.id,)


class _CallWorker(Worker):
    done = Signal(int, object)  # generation, result or Exception

    def __init__(
        self, endpoint: str | None, method: str, params: dict[str, Any], generation: int
    ) -> None:
        super().__init__()
        self._endpoint = endpoint
        self._method = method
        self._params = params
        self._generation = generation

    def run(self) -> None:
        try:
            result = SyncIpcClient(endpoint=self._endpoint).call(self._method, self._params)
        except Exception as exc:
            result = exc
        self.done.emit(self._generation, result)


class _ListWorker(_CallWorker):
    def __init__(self, endpoint: str | None, params: dict[str, Any], generation: int) -> None:
        super().__init__(endpoint, "events.list", params, generation)


class EventsView(QWidget):
    """Top-level widget shown when the Events tab is active."""

    #: (camera id, time in ms): open this moment in Playback.
    play_requested = Signal(str, object)  # epoch milliseconds exceed Qt int32
    export_requested = Signal(object)
    #: An event, review item or bookmark: make an evidence pack of it.
    pack_requested = Signal(object)

    def __init__(
        self,
        endpoint: str | None,
        cameras: list[CameraConfig],
        parent: QWidget | None = None,
        *,
        alert_actions: AlertActions | None = None,
    ) -> None:
        super().__init__(parent)
        self.setObjectName("eventsPage")
        self.setStyleSheet(events_stylesheet())
        self._colors = active_colors()
        self._endpoint = endpoint
        self._names: dict[str, str] = {}
        self._cameras: list[CameraConfig] = []
        self._zones: dict[str, dict[str, str]] = {}
        self._events: list[Event] = []
        self._worker: _ListWorker | None = None
        self._ack_workers: set[_CallWorker] = set()
        self._generation = 0
        self._loading = False
        self._live_during_load: dict[int, Event] = {}
        self._appending = False
        self._has_more = False
        #: The last event listed (start, id), where Load Older goes on, and
        #: its score (for the order by score).
        self._cursor: tuple[int, int] | None = None
        self._cursor_score: float | None = None
        # Rows kept: MAX_ROWS, or more after Load Older.
        self._limit = MAX_ROWS
        # Changes arrived while the tab was hidden: redraw when it shows.
        self._dirty = False
        self._narrow: bool | None = None
        self._stacked: bool | None = None

        root = QVBoxLayout(self)
        root.setContentsMargins(24, 18, 24, 18)
        root.setSpacing(14)

        # ── Heading ──────────────────────────────────────────────────
        bar = QHBoxLayout()
        heading = QVBoxLayout()
        heading.setSpacing(2)
        title = QLabel("Events")
        set_label_role(title, "pageTitle")
        heading.addWidget(title)
        subtitle = QLabel("Motion, camera alerts and recording problems, newest first.")
        subtitle.setWordWrap(True)
        set_label_role(subtitle, "muted")
        heading.addWidget(subtitle)
        bar.addLayout(heading, 1)
        self._count = QLabel("")
        self._count.setObjectName("eventsCount")
        bar.addWidget(self._count, 0, Qt.AlignmentFlag.AlignBottom)
        self._shown_grouped = True
        self._grouping = QComboBox()
        self._grouping.setAccessibleName("Show events grouped or one by one")
        self._grouping.addItem("Grouped", True)
        self._grouping.addItem("Each event", False)
        self._grouping.setToolTip(
            "Grouped: a camera's motion and detections that overlap or follow within "
            f"{JOIN_GAP_MS // 1000} seconds show as one item, with one clip.\n"
            "Each event: every recorded event on its own."
        )
        self._grouping.currentIndexChanged.connect(self._grouping_changed)
        bar.addWidget(self._grouping, 0, Qt.AlignmentFlag.AlignBottom)
        self._refresh_btn = QPushButton("Refresh")
        self._refresh_btn.setToolTip("Read the event history again")
        set_button_variant(self._refresh_btn, "secondary")
        self._refresh_btn.clicked.connect(self.reload)
        bar.addWidget(self._refresh_btn, 0, Qt.AlignmentFlag.AlignBottom)
        root.addLayout(bar)

        # ── Filters ──────────────────────────────────────────────────
        filters = QWidget()
        filters.setObjectName("eventsFilters")
        filter_layout = QVBoxLayout(filters)
        filter_layout.setContentsMargins(0, 0, 0, 0)
        filter_layout.setSpacing(8)
        self._filter_grid = QGridLayout()
        self._filter_grid.setContentsMargins(0, 0, 0, 0)
        self._filter_grid.setHorizontalSpacing(8)
        self._filter_grid.setVerticalSpacing(8)
        self._search = QLineEdit()
        self._search.setObjectName("eventsSearch")
        self._search.setPlaceholderText("Search cameras, events and details…")
        self._search.setAccessibleName("Search event history")
        self._search.setToolTip("Searches all retained events, not just those loaded")
        self._search.setMaxLength(200)
        self._search.setClearButtonEnabled(True)
        self._camera_filter = QComboBox()
        self._camera_filter.setAccessibleName("Filter by camera")
        self._kind_filter = QComboBox()
        self._kind_filter.setAccessibleName("Filter by event type")
        self._sources = EventSources.fallback()
        #: The recorder answered events.sources: it understands ``choices``.
        self._sources_known = False
        self._fill_kind_filter()
        self._state_filter = QComboBox()
        self._state_filter.setAccessibleName("Filter by event status")
        for text, value in (("Any status", None), ("Ongoing", True), ("Finished", False)):
            self._state_filter.addItem(text, value)
        self._range_filter = QComboBox()
        self._range_filter.setAccessibleName("Filter by date range")
        for text, period in (
            ("Any time", "all"),
            ("Today", "today"),
            ("Last 24 hours", "24h"),
            ("Last 7 days", "7d"),
            ("Last 30 days", "30d"),
            ("Custom dates…", "custom"),
        ):
            self._range_filter.addItem(text, period)
        self._combos = (
            self._camera_filter,
            self._kind_filter,
            self._state_filter,
            self._range_filter,
        )
        # What a plugin detected, zones, a lowest score, the time of day and
        # the order: once the recorder says it has them (``list_filters``).
        self._object_filter = QComboBox()
        self._object_filter.setAccessibleName("Filter by detected object")
        self._object_filter.setToolTip("What a plugin detected, such as Person or Car")
        self._zone_filter = QComboBox()
        self._zone_filter.setAccessibleName("Filter by zone")
        self._zone_filter.setToolTip("Events in this zone")
        self._score_filter = QSpinBox()
        self._score_filter.setObjectName("eventsScore")
        self._score_filter.setAccessibleName("Lowest score")
        self._score_filter.setToolTip("Only events with at least this score")
        self._score_filter.setRange(0, 100)
        self._score_filter.setSingleStep(5)
        self._score_filter.setPrefix("Score ≥ ")
        self._score_filter.setSuffix("%")
        self._score_filter.setSpecialValueText("Any score")
        self._hours_filter = QComboBox()
        self._hours_filter.setAccessibleName("Filter by time of day")
        self._hours_filter.addItem("Any time of day", None)
        self._hours_filter.addItem("Between times…", "between")
        self._sort_filter = QComboBox()
        self._sort_filter.setAccessibleName("Order")
        self._sort_filter.addItem("Newest first", "time")
        self._sort_filter.addItem("Highest score first", "score")
        self._more_combos = (
            self._object_filter,
            self._zone_filter,
            self._hours_filter,
            self._sort_filter,
        )
        self._more_fields: tuple[QWidget, ...] = (
            self._object_filter,
            self._zone_filter,
            self._score_filter,
            self._hours_filter,
            self._sort_filter,
        )
        self._fill_object_filter()
        self._fill_zone_filter()
        for field in (*self._combos, *self._more_combos):
            field.setMinimumWidth(0)
            field.setSizeAdjustPolicy(
                QComboBox.SizeAdjustPolicy.AdjustToMinimumContentsLengthWithIcon
            )
            field.setMinimumContentsLength(10)
        self._clear_btn = QPushButton("Clear")
        self._clear_btn.setToolTip("Clear the search and every filter")
        set_button_variant(self._clear_btn, "ghost")
        self._clear_btn.clicked.connect(self._clear_filters)
        self._filter_columns = 0
        self._layout_filters(wide=True)
        filter_layout.addLayout(self._filter_grid)

        self._custom_range = QWidget()
        custom_layout = QHBoxLayout(self._custom_range)
        custom_layout.setContentsMargins(0, 0, 0, 0)
        custom_layout.setSpacing(8)
        # Days on the recorder's calendar (recorder_time), as events are filed.
        today = recorder_time.qdate_today()
        self._from_date = QDateEdit(today.addDays(-6))
        self._to_date = QDateEdit(today)
        for name, date_field in (("From", self._from_date), ("Through", self._to_date)):
            date_field.setCalendarPopup(True)
            date_field.setDisplayFormat("dd MMM yyyy")
            date_field.setAccessibleName(f"{name} date")
            label = QLabel(name)
            label.setBuddy(date_field)
            set_label_role(label, "muted")
            custom_layout.addWidget(label)
            custom_layout.addWidget(date_field)
        custom_layout.addStretch(1)
        self._custom_range.hide()
        filter_layout.addWidget(self._custom_range)

        # The time of day, each day, on the recorder's clock.
        self._hours_range = QWidget()
        hours_layout = QHBoxLayout(self._hours_range)
        hours_layout.setContentsMargins(0, 0, 0, 0)
        hours_layout.setSpacing(8)
        self._from_time = QTimeEdit(QTime(8, 0))
        self._to_time = QTimeEdit(QTime(18, 0))
        for name, time_field in (("From", self._from_time), ("To", self._to_time)):
            time_field.setDisplayFormat("HH:mm")
            time_field.setAccessibleName(f"Time of day {name.lower()}")
            label = QLabel(name)
            label.setBuddy(time_field)
            set_label_role(label, "muted")
            hours_layout.addWidget(label)
            hours_layout.addWidget(time_field)
        self._hours_note = QLabel()
        set_label_role(self._hours_note, "muted")
        hours_layout.addWidget(self._hours_note)
        hours_layout.addStretch(1)
        self._hours_range.hide()
        filter_layout.addWidget(self._hours_range)
        root.addWidget(filters)

        # ── List and details ─────────────────────────────────────────
        self._images = EventImageLoader(endpoint, self)
        history = QWidget()
        history.setObjectName("eventsHistory")
        history_layout = QVBoxLayout(history)
        history_layout.setContentsMargins(1, 6, 1, 1)
        history_layout.setSpacing(0)
        self._list = EventListView(self._images)
        self._list.setAccessibleName("Event history; double-click or press Enter to play")
        self._list.selection_changed.connect(self._selection_changed)
        self._list.activated_event.connect(lambda _event: self._play_selected())
        self._stack = QStackedWidget()
        self._stack.addWidget(self._list)
        empty = QWidget()
        empty.setObjectName("eventsEmpty")
        empty_layout = QVBoxLayout(empty)
        empty_layout.setContentsMargins(30, 30, 30, 30)
        empty_layout.addStretch(1)
        self._empty_title = QLabel("No events yet")
        self._empty_title.setObjectName("eventsEmptyTitle")
        self._empty_title.setAlignment(Qt.AlignmentFlag.AlignCenter)
        empty_layout.addWidget(self._empty_title)
        self._empty_help = QLabel()
        set_label_role(self._empty_help, "muted")
        self._empty_help.setAlignment(Qt.AlignmentFlag.AlignCenter)
        self._empty_help.setWordWrap(True)
        empty_layout.addWidget(self._empty_help)
        empty_layout.addStretch(1)
        self._stack.addWidget(empty)
        history_layout.addWidget(self._stack, 1)
        footer = QWidget()
        self._footer = footer
        footer.setObjectName("eventsFooter")
        footer_layout = QHBoxLayout(footer)
        footer_layout.setContentsMargins(14, 8, 10, 8)
        self._status = QLabel()
        self._status.setWordWrap(True)
        footer_layout.addWidget(self._status, stretch=1)
        self._older_btn = QPushButton("Load Older")
        set_button_variant(self._older_btn, "secondary")
        self._older_btn.clicked.connect(self._load_older)
        self._older_btn.hide()
        footer_layout.addWidget(self._older_btn)
        history_layout.addWidget(footer)
        footer.hide()

        # Selecting an event plays its clip, with the camera's padding.
        self._player = EventClipPlayer(endpoint)
        self._preview = EventPreview(self._images, player=self._player)
        self._preview.play_requested.connect(lambda _event: self._play_selected())
        self._preview.export_requested.connect(lambda _event: self._export_selected())
        self._preview.pack_requested.connect(lambda _event: self._pack_selected())
        self._preview.acknowledge_requested.connect(self._acknowledge)
        self._preview.edit_requested.connect(self._edit_bookmark)
        self._preview.delete_requested.connect(self._delete_bookmark)
        # Alert actions: the window's (shared with its toasts), else our own.
        self._owns_alert_actions = alert_actions is None
        self._alert_actions = alert_actions or AlertActions(endpoint, self)
        self._snoozes: dict[str, int] = dict(self._alert_actions.snoozes)
        self._alert_actions.support_changed.connect(lambda _supported: self._update_alerts())
        self._alert_actions.snoozes_changed.connect(self._on_snoozes)
        self._alert_actions.explained.connect(self._on_explained)
        self._alert_actions.spot_added.connect(self._on_spot_added)
        self._alert_actions.failed.connect(self._on_alert_failed)
        self._preview.why_requested.connect(self._why)
        self._preview.snooze_requested.connect(self._snooze)
        self._preview.ignore_requested.connect(self._ignore)
        self._update_alerts()
        self._history_splitter = QSplitter(Qt.Orientation.Horizontal)
        self._history_splitter.setChildrenCollapsible(False)
        self._history_splitter.setHandleWidth(12)
        self._history_splitter.addWidget(history)
        self._history_splitter.addWidget(self._preview)
        self._history_splitter.setStretchFactor(0, 1)
        self._history_splitter.setStretchFactor(1, 1)
        self._history_splitter.setSizes(SPLIT_WIDE)
        root.addWidget(self._history_splitter, 1)

        self._search_timer = QTimer(self)
        self._search_timer.setSingleShot(True)
        self._search_timer.setInterval(300)
        self._search_timer.timeout.connect(self.reload)
        self._search.textChanged.connect(self._filters_changed)
        self._search.returnPressed.connect(self.reload)
        for field in (*self._combos, *self._more_combos):
            field.currentIndexChanged.connect(self._filters_changed)
        self._camera_filter.currentIndexChanged.connect(self._camera_changed)
        self._score_filter.valueChanged.connect(self._filters_changed)
        self._from_date.dateChanged.connect(lambda: self._date_changed(True))
        self._to_date.dateChanged.connect(lambda: self._date_changed(False))
        self._from_time.timeChanged.connect(self._filters_changed)
        self._to_time.timeChanged.connect(self._filters_changed)
        guard_wheel(
            self,
            *self._combos,
            *self._more_combos,
            self._grouping,
            self._score_filter,
            self._from_date,
            self._to_date,
            self._from_time,
            self._to_time,
        )
        self._show_more_filters()
        self.set_cameras(cameras)

    # ------------------------------------------------------------------
    # Cameras and filters
    # ------------------------------------------------------------------

    def apply_theme(self, theme_name: str | None = None) -> None:
        """Apply startup/settings theme changes without resetting the list."""
        self._colors = active_colors(theme_name)
        self._list.apply_theme(self._colors)
        stylesheet = events_stylesheet(theme_name)
        if self.styleSheet() != stylesheet:
            self.setStyleSheet(stylesheet)
        self._preview.update()

    def _layout_filters(self, *, wide: bool) -> None:
        """Wide: search and the first filters on one row, the others under
        them; else search above, then the filters on two rows."""
        columns = 6 if wide else 5
        if columns == self._filter_columns:
            return
        for widget in (self._search, *self._combos, self._clear_btn, *self._more_fields):
            self._filter_grid.removeWidget(widget)
        for column in range(6):
            self._filter_grid.setColumnStretch(column, 0)
        if wide:
            self._filter_grid.addWidget(self._search, 0, 0)
            self._filter_grid.setColumnStretch(0, 3)
            for column, combo in enumerate(self._combos, start=1):
                self._filter_grid.addWidget(combo, 0, column)
                self._filter_grid.setColumnStretch(column, 1)
            self._filter_grid.addWidget(self._clear_btn, 0, 5)
            for column, field in enumerate(self._more_fields, start=1):
                self._filter_grid.addWidget(field, 1, column)
        else:
            self._filter_grid.addWidget(self._search, 0, 0, 1, 4)
            self._filter_grid.addWidget(self._clear_btn, 0, 4)
            for column, combo in enumerate(self._combos):
                self._filter_grid.addWidget(combo, 1, column, 1, 2 if column == 3 else 1)
                self._filter_grid.setColumnStretch(column, 1)
            for column, field in enumerate(self._more_fields):
                self._filter_grid.addWidget(field, 2, column)
        self._filter_columns = columns

    def resizeEvent(self, event: QResizeEvent) -> None:
        super().resizeEvent(event)
        stacked = self.width() < STACKED_WIDTH
        if stacked != self._stacked:
            self._stacked = stacked
            self._history_splitter.setOrientation(
                Qt.Orientation.Vertical if stacked else Qt.Orientation.Horizontal
            )
            self._history_splitter.setSizes(SPLIT_STACKED if stacked else SPLIT_WIDE)
        narrow = self.width() < NARROW_WIDTH
        if narrow == self._narrow:
            return
        self._narrow = narrow
        self._layout_filters(wide=not narrow)

    def _filters_changed(self) -> None:
        self.stop()
        self._has_more = False
        self._custom_range.setVisible(self._range_filter.currentData() == "custom")
        between = self._hours_filter.currentData() == "between"
        self._hours_range.setVisible(between and self._has("time_of_day"))
        if between:
            window = self._time_of_day()
            wraps = window is not None and window[0] > window[1]
            self._hours_note.setText(
                f"Each day, by when events started ({recorder_time.zone_label()})"
                + (", past midnight" if wraps else "")
            )
        self._grouping.setEnabled(not self._by_score())
        self._clear_btn.setEnabled(self._has_filters())
        self._older_btn.hide()
        self._search_timer.start()

    def _date_changed(self, from_changed: bool) -> None:
        # Keep an inclusive, valid range without a confusing validation error.
        if self._from_date.date() > self._to_date.date():
            other = self._to_date if from_changed else self._from_date
            other.blockSignals(True)
            other.setDate(self._from_date.date() if from_changed else self._to_date.date())
            other.blockSignals(False)
        self._filters_changed()

    def _clear_filters(self) -> None:
        self._search.blockSignals(True)
        self._search.clear()
        self._search.blockSignals(False)
        for field in (*self._combos, *self._more_combos):
            field.blockSignals(True)
            field.setCurrentIndex(0)
            field.blockSignals(False)
        self._score_filter.blockSignals(True)
        self._score_filter.setValue(0)
        self._score_filter.blockSignals(False)
        self._fill_zone_filter()
        self._filters_changed()

    def _has_filters(self) -> bool:
        """Whether anything leaves events out (the order does not)."""
        return (
            bool(self._search.text().strip())
            or any(field.currentIndex() > 0 for field in self._combos)
            or bool(self._chosen_object() or self._chosen_zone())
            or self._min_score() is not None
            or self._time_of_day() is not None
        )

    def _has(self, name: str) -> bool:
        """Whether the recorder has this ``events.list`` filter."""
        return name in self._sources.list_filters

    def _show_more_filters(self) -> None:
        """Show the filters the recorder has (an older one has none of them)."""
        for name, field in (
            ("objects", self._object_filter),
            ("zones", self._zone_filter),
            ("min_score", self._score_filter),
            ("time_of_day", self._hours_filter),
            ("sort", self._sort_filter),
        ):
            field.setVisible(self._has(name))
        self._hours_range.setVisible(
            self._has("time_of_day") and self._hours_filter.currentData() == "between"
        )

    def _chosen_object(self) -> str | None:
        value = self._object_filter.currentData()
        return value if isinstance(value, str) and self._has("objects") else None

    def _chosen_zone(self) -> str | None:
        value = self._zone_filter.currentData()
        return value if isinstance(value, str) and self._has("zones") else None

    def _min_score(self) -> float | None:
        value = self._score_filter.value()
        return value / 100 if value > 0 and self._has("min_score") else None

    def _time_of_day(self) -> tuple[int, int] | None:
        """(from, to) in minutes of the day, when a time of day is chosen."""
        if self._hours_filter.currentData() != "between" or not self._has("time_of_day"):
            return None
        start, end = self._from_time.time(), self._to_time.time()
        return start.hour() * 60 + start.minute(), end.hour() * 60 + end.minute()

    def _by_score(self) -> bool:
        return self._sort_filter.currentData() == "score" and self._has("sort")

    def _order_key(self, event: Event) -> tuple[Any, ...]:
        return score_key(event) if self._by_score() else time_key(event)

    def _camera_changed(self) -> None:
        """The objects and zones offered follow the chosen camera."""
        self._fill_object_filter()
        self._fill_zone_filter()

    def _fill_object_filter(self) -> None:
        camera = self._camera_filter.currentData()
        names = self._sources.objects_on([camera] if isinstance(camera, str) else [])
        chosen = self._object_filter.currentData()
        combo = self._object_filter
        combo.blockSignals(True)
        combo.clear()
        combo.addItem("Any object", None)
        for name in names:
            combo.addItem(name, name)
        if isinstance(chosen, str) and combo.findData(chosen) < 0:
            combo.addItem(chosen, chosen)  # still chosen, though not seen here
        combo.setCurrentIndex(max(combo.findData(chosen), 0) if chosen else 0)
        combo.blockSignals(False)

    def _fill_zone_filter(self) -> None:
        camera = self._camera_filter.currentData()
        one_camera = isinstance(camera, str)
        chosen = self._zone_filter.currentData()
        combo = self._zone_filter
        combo.blockSignals(True)
        combo.clear()
        combo.addItem("Any zone", None)
        listed: set[str] = set()
        for camera_id, zone in self._sources.zones_on([camera] if one_camera else []):
            if zone.id in listed:
                continue
            listed.add(zone.id)
            name = zone.name or self._zones.get(camera_id, {}).get(zone.id, "")
            text = zone_text(zone.id, name)
            if not one_camera:
                text += f" · {self._names.get(camera_id, camera_id)}"
            combo.addItem(text, zone.id)
        if isinstance(chosen, str) and chosen not in listed:
            combo.addItem(zone_text(chosen, ""), chosen)
        combo.setCurrentIndex(max(combo.findData(chosen), 0) if chosen else 0)
        combo.blockSignals(False)

    def set_cameras(self, cameras: list[CameraConfig]) -> None:
        self._cameras = list(cameras)
        self._names = {c.id: c.name or c.id for c in cameras}
        self._zones = {c.id: zone_names(c.motion) for c in cameras}
        self._list.events_model.set_names(self._names)
        self._list.events_model.set_padding(dict(padding_by_camera(cameras)))
        self._player.set_cameras(cameras)
        chosen = self._camera_filter.currentData()
        self._camera_filter.blockSignals(True)
        self._camera_filter.clear()
        self._camera_filter.addItem("All cameras", None)
        for cam in cameras:
            self._camera_filter.addItem(cam.name or cam.id, cam.id)
        index = self._camera_filter.findData(chosen) if chosen else 0
        self._camera_filter.setCurrentIndex(max(index, 0))
        self._camera_filter.blockSignals(False)
        self._fill_zone_filter()
        self._render()

    def _fill_kind_filter(self) -> None:
        """All events, then each source group's choices under a heading."""
        chosen = self._kind_filter.currentData()
        combo = self._kind_filter
        combo.blockSignals(True)
        combo.clear()
        combo.addItem("All events", ())
        group = None
        choices = self._sources.filter_choices()
        listed = {c for _g, _t, c in choices}
        choices += [
            ("Other", text, f"kind:{kind}")
            for kind, text in _EXTRA_FILTERS
            if f"kind:{kind}" not in listed
        ]
        for heading, text, choice in choices:
            if heading != group:
                group = heading
                combo.addItem(heading, None)
                item = combo.model().item(combo.count() - 1)  # type: ignore[attr-defined]
                item.setEnabled(False)
            combo.addItem(text, (choice,))
        index = combo.findData(chosen) if chosen else 0
        combo.setCurrentIndex(max(index, 0))
        combo.blockSignals(False)

    def _fetch_sources(self) -> None:
        worker = _CallWorker(self._endpoint, "events.sources", {}, 0)
        self._ack_workers.add(worker)
        worker.done.connect(lambda _generation, result: self._on_sources(result))
        worker.finished.connect(lambda: self._ack_workers.discard(worker))
        worker.start()

    def _on_sources(self, result: object) -> None:
        # A recorder without events.sources keeps today's kinds, minus the dead ones.
        parsed = EventSources.parse(result)
        self._sources_known = parsed is not None
        sources = parsed or EventSources.fallback()
        if sources == self._sources:
            return
        had = self._sources.list_filters
        self._sources = sources
        self._fill_kind_filter()
        self._fill_object_filter()
        self._fill_zone_filter()
        self._show_more_filters()
        if sources.list_filters != had and (
            self._chosen_object()
            or self._chosen_zone()
            or self._min_score() is not None
            or self._time_of_day() is not None
            or self._sort_filter.currentIndex() > 0
        ):
            self._filters_changed()  # chosen filters the recorder has now (or not)

    def _filter_params(self) -> dict[str, Any]:
        params: dict[str, Any] = {"limit": PAGE_SIZE}
        camera = self._camera_filter.currentData()
        if isinstance(camera, str):
            params["camera_ids"] = [camera]
        choices = self._kind_filter.currentData()
        if choices:
            if self._sources_known:
                params["choices"] = list(choices)
            else:
                params["kinds"] = [c.removeprefix("kind:") for c in choices]
        query = self._search.text().strip()
        if query:
            params["search"] = query
        ongoing = self._state_filter.currentData()
        if isinstance(ongoing, bool):
            params["ongoing"] = ongoing
        params.update(self._range_params(self._range_filter.currentData()))
        if (name := self._chosen_object()) is not None:
            params["objects"] = [name]
        if (zone := self._chosen_zone()) is not None:
            params["zones"] = [zone]
        if (score := self._min_score()) is not None:
            params["min_score"] = score
        if (window := self._time_of_day()) is not None:
            params["time_from"] = f"{window[0] // 60:02d}:{window[0] % 60:02d}"
            params["time_to"] = f"{window[1] // 60:02d}:{window[1] % 60:02d}"
        if self._by_score():
            params["sort"] = "score"
        return params

    def _range_params(self, range_: object, now_ms: int | None = None) -> dict[str, int]:
        """``from_ms``/``to_ms`` for a time filter; "today" and the custom days
        are days on the recorder's calendar, in its time zone."""
        now = recorder_time.now_ms() if now_ms is None else now_ms
        if range_ == "today":
            return {"from_ms": recorder_time.local_midnight_ms(recorder_time.today(now))}
        if range_ in ("24h", "7d", "30d"):
            return {"from_ms": now - 86_400_000 * {"24h": 1, "7d": 7, "30d": 30}[str(range_)]}
        if range_ == "custom":
            first = recorder_time.date_from_qdate(self._from_date.date())
            last = recorder_time.date_from_qdate(self._to_date.date())
            return {
                "from_ms": recorder_time.local_midnight_ms(first),
                "to_ms": recorder_time.day_bounds_ms(last)[1] - 1,
            }
        return {}

    def _matches(self, event: Event) -> bool:
        camera = self._camera_filter.currentData()
        choices = self._kind_filter.currentData()
        if (isinstance(camera, str) and event.camera_id != camera) or (
            choices and not matches_choices(event, choices)
        ):
            return False
        ongoing = self._state_filter.currentData()
        if isinstance(ongoing, bool) and event.going_on != ongoing:
            return False
        name, zone = self._chosen_object(), self._chosen_zone()
        if not matches_list_filters(
            event,
            objects=[name] if name else [],
            zones=[zone] if zone else [],
            min_score=self._min_score(),
            time_of_day=self._time_of_day(),
        ):
            return False
        if self._range_filter.currentIndex() > 0:
            params = self._filter_params()
            if event.start_ms > params.get("to_ms", event.start_ms):
                return False
            if event.end_ms is not None and event.end_ms < params.get("from_ms", event.end_ms):
                return False
        query = self._search.text().strip().lower()
        if not query:
            return True
        # Same fields and phrase semantics as events.list; match each field separately.
        return any(
            query in text.lower()
            for text in (
                self._names.get(event.camera_id or "", ""),
                event.camera_id or "",
                event.kind.replace("_", " "),
                event.label,
                event.detail or "",
                event.topic or "",
                event.source,
            )
        )

    # ------------------------------------------------------------------
    # Loading
    # ------------------------------------------------------------------

    def refresh_alert_actions(self) -> None:
        """Ask the recorder again whether it explains alerts, and for its
        snoozes (after signing in as someone else, too)."""
        self._update_alerts()
        self._alert_actions.refresh()

    def reload(self) -> None:
        self._search_timer.stop()
        self._fetch_sources()
        self._alert_actions.refresh()
        self._load(self._filter_params(), append=False)

    def _load_older(self) -> None:
        if (
            self._loading
            or self._search_timer.isActive()
            or (not self._cursor and not self._events)
        ):
            return
        cursor, score = self._cursor, self._cursor_score
        if cursor is None:
            last = self._events[-1]
            cursor, score = (last.start_ms, last.id), last.score
        params = self._filter_params()
        params.update(before_ms=cursor[0], before_id=cursor[1])
        if self._by_score():
            params["before_score"] = score
        self._load(params, append=True)

    def _load(self, params: dict[str, Any], *, append: bool) -> None:
        self.stop()
        self._appending = append
        self._loading = True
        self._live_during_load.clear()
        self._refresh_btn.setEnabled(False)
        self._older_btn.setEnabled(False)
        set_status_tone(self._status, "info")
        self._status.setText("Loading events…")
        self._status.show()
        self._footer.show()
        if not self._list.events_model.rowCount():
            self._empty_title.setText("Loading events…")
            self._empty_help.setText("Reading the event history from the recorder.")
        worker = _ListWorker(self._endpoint, params, self._generation)
        worker.done.connect(self._on_result)
        self._worker = worker
        worker.start()

    def _on_result(self, generation: int, result: object) -> None:
        if generation == self._generation:
            self._on_loaded(result)

    def _on_loaded(self, result: object) -> None:
        retire(self._worker)
        self._worker = None
        self._loading = False
        self._refresh_btn.setEnabled(True)
        self._older_btn.setEnabled(True)
        if isinstance(result, Exception) or not isinstance(result, dict):
            set_status_tone(self._status, "error")
            self._status.setText(f"Events could not be read: {result}")
            self._status.show()
            self._footer.show()
            if not self._list.events_model.rowCount():
                self._empty_title.setText("Could not load events")
                self._empty_help.setText(
                    "Check the recorder connection, then click Refresh to try again."
                )
                self._stack.setCurrentIndex(1)
            return
        loaded = [Event.from_dict(e) for e in result.get("events") or [] if isinstance(e, dict)]
        events = [e for e in loaded if e is not None]
        merged = {e.id: e for e in self._events} if self._appending else {}
        merged.update((e.id, e) for e in events)
        # Explicit history pages may expand the limit; a burst of live notices
        # during a slow read may not silently expand it.
        self._limit = max(MAX_ROWS, len(merged))
        merged.update(self._live_during_load)
        self._live_during_load.clear()
        self._events = sorted(
            (e for e in merged.values() if self._matches(e)),
            key=self._order_key,
            reverse=True,
        )
        if events:
            self._set_cursor(events[-1])
        elif not self._appending:
            self._cursor = None
        overflow = len(self._events) > self._limit
        if overflow:
            self._events = self._events[: self._limit]
            self._set_cursor(self._events[-1])
        self._has_more = len(events) >= PAGE_SIZE or overflow
        self._render()

    def _set_cursor(self, last: Event) -> None:
        self._cursor = (last.start_ms, last.id)
        self._cursor_score = last.score

    def stop(self) -> None:
        """Let go of a list still loading (closing, or a new filter)."""
        self._generation += 1
        self._loading = False
        self._search_timer.stop()
        self._refresh_btn.setEnabled(True)
        self._older_btn.setEnabled(True)
        worker = self._worker
        if worker is not None:
            try:
                worker.done.disconnect(self._on_result)
            except (RuntimeError, TypeError):
                pass
            retire(worker)
            self._worker = None

    def shutdown(self) -> None:
        """The window closes: stop loading and drop saved pictures."""
        self.stop()
        self._images.stop()
        self._preview.stop()
        self._player.shutdown()
        for worker in list(self._ack_workers):
            retire(worker)
        self._ack_workers.clear()
        if self._owns_alert_actions:
            self._alert_actions.shutdown()

    # ------------------------------------------------------------------
    # Live updates
    # ------------------------------------------------------------------

    def add_notices(self, notices: list[dict]) -> None:
        """New events and changes, as the event feed delivers them. Shown, a
        change touches only its row; hidden, the tab redraws when it shows."""
        shown = self.isVisible()
        model = self._list.events_model
        changed = False
        for notice in notices:
            raw = notice.get("event")
            event = Event.from_dict(raw) if isinstance(raw, dict) else None
            if event is None:
                continue
            if self._loading:
                self._live_during_load[event.id] = event
            index = next((i for i, known in enumerate(self._events) if known.id == event.id), None)
            # Grouped, the rows are brought up to date once all are in.
            each = shown and not self.grouped
            if not self._matches(event):
                if index is not None:
                    self._events.pop(index)
                    if each:
                        model.remove(event.id)
                    changed = True
                continue
            changed = True
            if index is not None and picture_replaced(self._events[index], event):
                # The preview and the row ask for it again.
                self._images.refresh(event.id)
            if index is not None and self._order_key(self._events[index]) == self._order_key(event):
                self._events[index] = event
            else:
                if index is not None:
                    self._events.pop(index)  # its score changed: it moves
                key = self._order_key(event)
                index = next(
                    (i for i, known in enumerate(self._events) if self._order_key(known) < key),
                    len(self._events),
                )
                self._events.insert(index, event)
            if each:
                model.upsert(event)
            if len(self._events) > self._limit:
                dropped = self._events.pop()
                self._has_more = True
                self._set_cursor(self._events[-1])
                if each:
                    model.remove(dropped.id)
        if not changed:
            return
        if shown:
            selected = self._preview.current_event
            if self.grouped:
                self._sync_rows()
            self._update_footer()
            if selected is not None:
                ids = _ids_of(selected)
                rows = model.events
                current = next(
                    (row for event_id in ids if (row := item_of(rows, event_id)) is not None),
                    None,
                )
                if current is not None:
                    listed = self._list.selected_event()
                    if listed is None or listed.id != current.id:
                        # Its item got a new cover, or its row moved.
                        self._list.select_event(current.id)
                    if current != self._preview.current_event:
                        self._show_details(current)
        else:
            self._dirty = True

    def showEvent(self, event: QShowEvent) -> None:
        super().showEvent(event)
        if self._dirty:
            self._render()

    def recorder_zone_changed(self) -> None:
        """Group, name and filter days in the recorder's new time zone."""
        if (
            self._range_filter.currentData() in ("today", "custom")
            or self._time_of_day() is not None
        ):
            self._filters_changed()  # the days begin at other instants: load again
            return
        if not self.isVisible():
            self._dirty = True
            return
        self._render()
        selected = self._preview.current_event
        if selected is not None:
            self._show_details(selected)

    # ------------------------------------------------------------------
    # List
    # ------------------------------------------------------------------

    @property
    def grouped(self) -> bool:
        """Whether the list shows review items (else each event, as always by score)."""
        return self._grouping.currentData() is not False and not self._by_score()

    def set_grouped(self, grouped: bool) -> None:
        self._grouping.setCurrentIndex(0 if grouped else 1)

    def _grouping_changed(self) -> None:
        if self.isVisible():
            self._render()
        else:
            self._dirty = True

    def _rows(self) -> list[Event]:
        """What the list shows: the matching events, as review items when grouped."""
        events = [e for e in self._events if self._matches(e)]
        return group_events(events) if self.grouped else events

    def _render(self) -> None:
        """Redraw every row (a new list or filter, or changes made while hidden)."""
        self._dirty = False
        grouped = self.grouped
        rows = self._rows()
        selected = self._preview.current_event
        keep = None
        if selected is not None:
            # The row holding what was selected (an item may get a new cover).
            ids = _ids_of(selected)
            keep = next(
                (row.id for event_id in ids if (row := item_of(rows, event_id)) is not None),
                None,
            )
        self._list.events_model.by_score = self._by_score()
        self._list.set_events(rows, keep=keep)
        if grouped != self._shown_grouped:
            # An item goes by its cover's id: its clip is not that event's own.
            self._shown_grouped = grouped
            current = self._selected()
            if selected is not None and current is not None and current.id == selected.id:
                self._player.set_event(None)
                self._show_details(current)
        self._update_footer()

    def _sync_rows(self) -> None:
        """Bring the shown review items up to date, touching only rows that change."""
        model = self._list.events_model
        rows = self._rows()
        shown = {row.id: row for row in model.events}
        wanted = {row.id for row in rows}
        for event_id in shown.keys() - wanted:
            model.remove(event_id)
        for row in rows:
            if shown.get(row.id) != row:
                model.upsert(row)

    def _update_footer(self) -> None:
        set_status_tone(self._status, "muted")
        rows = self._list.events_model.events
        count = len(rows)
        events = sum(len(row.members) if isinstance(row, ReviewItem) else 1 for row in rows)
        filtered = self._has_filters()
        self._clear_btn.setEnabled(filtered)
        self._stack.setCurrentIndex(0 if count else 1)
        going_on = sum(1 for e in rows if e.going_on)
        if events != count:
            text = f"{count:,} item{'s' if count != 1 else ''} · {events:,} events"
        else:
            text = f"{count:,} event{'s' if count != 1 else ''}" if count else ""
        self._count.setText(text + (f" · {going_on} ongoing" if going_on else ""))
        self._count.setVisible(bool(count))
        if not count:
            self._empty_title.setText("No matching events" if filtered else "No events yet")
            self._empty_help.setText(
                "Try a different search or widen the filters."
                if filtered
                else "Motion, camera alerts and recording problems will appear here.\n"
                "Turn on motion events in Edit Camera → Plugins & Events."
            )
            self._status.setText("")
        else:
            self._status.setText("Older events are not loaded yet." if self._has_more else "")
        if self._loading:
            set_status_tone(self._status, "info")
            self._status.setText("Loading events…")
        self._older_btn.setText("Load More" if self._by_score() else "Load Older")
        self._older_btn.setVisible(self._has_more)
        self._status.setVisible(bool(self._status.text()) and (bool(count) or self._loading))
        self._footer.setVisible(self._status.isVisibleTo(self) or self._has_more)

    def _selected(self) -> Event | None:
        return self._list.selected_event()

    def _selection_changed(self, event: Event | None) -> None:
        self._show_details(event)

    def _show_details(self, event: Event | None) -> None:
        self._preview.set_zone_names(self._zones.get(event.camera_id or "", {}) if event else {})
        self._preview.set_event(
            event, self._names.get(event.camera_id or "", "Recorder") if event else ""
        )
        self._preview.set_snooze_until(self._snoozes.get(event.camera_id or "") if event else None)

    # ------------------------------------------------------------------
    # Alert actions: why, snooze, this was nothing
    # ------------------------------------------------------------------

    def _update_alerts(self) -> None:
        self._preview.set_alert_actions_enabled(self._alert_actions.supported and may("admin"))

    def _on_snoozes(self, snoozes: object) -> None:
        self._snoozes = dict(snoozes) if isinstance(snoozes, dict) else {}
        event = self._preview.current_event
        self._preview.set_snooze_until(
            self._snoozes.get(event.camera_id or "") if event is not None else None
        )

    def _why(self, event: Event) -> None:
        self._alert_actions.explain(event.id)

    def _on_explained(self, event_id: int, result: object) -> None:
        text = (
            f"Could not explain this event: {result}"
            if isinstance(result, Exception)
            else str(result)
        )
        self._preview.show_explanation(event_id, text)

    def _snooze(self, event: Event) -> None:
        camera_id = event.camera_id
        if not camera_id:
            return
        if camera_id in self._snoozes:
            self._alert_actions.unsnooze(camera_id)
        else:
            self._alert_actions.snooze(camera_id)

    def _ignore(self, event: Event) -> None:
        from neurowatch.dialogs.confirm import confirm_action

        spot = suggest_ignore_spot(event)
        if spot is None:
            self._preview.show_explanation(
                event.id,
                "This event has no location box, so there is no spot to ignore. "
                "Use Snooze 1h instead.",
            )
            return
        if spot_too_large(spot):
            self._preview.show_explanation(
                event.id,
                "This fills too much of the picture to ignore: the camera would hardly alert "
                "any more. Use Snooze 1h, or change the alert rule instead.",
            )
            return
        camera = self._names.get(spot.camera_id, spot.camera_id)
        what = spot_kind_text(spot)
        if not confirm_action(
            self,
            "Ignore this spot for alerts?",
            f"Stop alerts for {what} in this spot on {camera}?",
            confirm_text="Ignore This Spot",
            informative_text=(
                f"Area: {spot_area_text(spot.box)}.\n"
                "Only alerts change: recording, events and live view are not affected.\n"
                "You can remove it in Alert Notifications → Snoozed & ignored."
            ),
        ):
            return
        self._alert_actions.add_ignore_spot(spot, event.id)

    def _on_spot_added(self, event_id: int, result: object) -> None:
        if isinstance(result, IgnoreSpot):
            camera = self._names.get(result.camera_id, result.camera_id)
            text = (
                f"Saved: {spot_kind_text(result)} in this spot on {camera} no longer sends "
                "alerts. Recording goes on."
            )
        else:
            text = f"Could not save the ignore spot: {result}"
        self._preview.show_explanation(event_id, text)

    def _on_alert_failed(self, message: str) -> None:
        event = self._preview.current_event
        if event is not None:
            self._preview.show_explanation(event.id, f"Could not change alerts: {message}")

    def _play_selected(self) -> None:
        event = self._selected()
        if event is None or event.camera_id is None:
            return
        self.play_requested.emit(event.camera_id, max(0, event.start_ms - PLAY_LEAD_MS))

    def _export_selected(self) -> None:
        event = self._selected()
        if event is not None and event.camera_id is not None:
            self.export_requested.emit(event)

    def _pack_selected(self) -> None:
        event = self._selected()
        if event is not None and event.camera_id is not None:
            self.pack_requested.emit(event)

    def _edit_bookmark(self, event: Event) -> None:
        from neurowatch.dialogs.bookmark_dialog import BookmarkDialog

        cameras = (
            [(event.camera_id, self._names.get(event.camera_id, event.camera_id))]
            if event.camera_id
            else []
        )
        dialog = BookmarkDialog(self._endpoint, cameras, event.start_ms, self, event=event)
        # The recorder's change notice updates the row; show it at once too.
        dialog.saved.connect(lambda saved: self.add_notices([{"event": _as_dict(saved)}]))
        run_dialog(dialog)

    def _delete_bookmark(self, event: Event) -> None:
        from neurowatch.dialogs.confirm import confirm_action

        if not confirm_action(
            self,
            "Delete bookmark",
            "Delete this bookmark?",
            confirm_text="Delete Bookmark",
            destructive=True,
            informative_text="Its recordings stay"
            + (", but cleanup may delete them again." if event.kept else "."),
        ):
            return
        worker = _CallWorker(self._endpoint, "events.delete", {"ids": [event.id]}, self._generation)

        def done(_generation: int, result: object) -> None:
            if isinstance(result, Exception):
                set_status_tone(self._status, "error")
                self._status.setText(f"Could not delete the bookmark: {result}")
                self._status.show()
                self._footer.show()
                return
            self._events = [known for known in self._events if known.id != event.id]
            self._list.events_model.remove(event.id)
            if self._preview.event_id == event.id:
                self._show_details(None)
            self._update_footer()

        worker.done.connect(done)
        worker.finished.connect(lambda: self._ack_workers.discard(worker))
        worker.finished.connect(worker.deleteLater)
        self._ack_workers.add(worker)
        worker.start()

    def _acknowledge(self, event: Event) -> None:
        """Mark one event (or every event of a review item) as seen; the event
        feed brings the change back."""
        ids = event.unseen_ids if isinstance(event, ReviewItem) else [event.id]
        if not ids:
            return
        worker = _CallWorker(self._endpoint, "events.acknowledge", {"ids": ids}, self._generation)

        def done(_generation: int, result: object) -> None:
            if isinstance(result, Exception):
                set_status_tone(self._status, "error")
                self._status.setText(f"Could not mark the event as seen: {result}")
                self._status.show()
                self._footer.show()

        worker.done.connect(done)
        worker.finished.connect(lambda: self._ack_workers.discard(worker))
        worker.finished.connect(worker.deleteLater)
        self._ack_workers.add(worker)
        worker.start()
