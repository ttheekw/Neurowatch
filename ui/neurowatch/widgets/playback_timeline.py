"""Playback timeline bar.

Shows:
  - Horizontal ruler with adaptive time labels
  - Green segment blocks for recorded coverage
  - Hatched blocks where nothing was recorded, tinted by cause, with the
    cause on hover, and the share recorded per day (playback only)
  - Orange motion/analytics marks per camera with timing details on hover
  - Red playhead line at the current position
  - Mouse-wheel zoom (preserves cursor position), any length of range
  - Sideways scroll (or Shift+wheel) and a scrollbar to pan when zoomed
  - Click/drag to seek

Controls row below the timeline:
  ▶/⏸  ×¼ ×½ ×1 ×2 ×4 (the current speed highlighted)  Fit  — current time label
"""

from __future__ import annotations

import bisect
import datetime
import logging
import math
import time
from collections.abc import Mapping

from PySide6.QtCore import QEvent, QPoint, QRect, QSize, Qt, QTimer, Signal
from PySide6.QtGui import (
    QBrush,
    QColor,
    QFont,
    QFontMetrics,
    QHelpEvent,
    QMouseEvent,
    QPainter,
    QPaintEvent,
    QPen,
    QResizeEvent,
    QWheelEvent,
)
from PySide6.QtWidgets import (
    QButtonGroup,
    QGridLayout,
    QHBoxLayout,
    QLabel,
    QLayout,
    QPushButton,
    QScrollBar,
    QSizePolicy,
    QToolTip,
    QWidget,
)

from neurowatch.models.coverage import (
    CAUSE_COLORS,
    LEVEL_COLORS,
    CameraCoverage,
    Gap,
    gap_at,
    gap_tooltip,
    level,
    local_coverage,
    percent_text,
    summary,
)
from neurowatch.models.event_review import EventReviewPlan, event_review_plan
from neurowatch.models.events import (
    EVENT_COLORS,
    EVENT_PRIORITY,
    PLAYBACK_KINDS,
    Event,
    duration_text,
    full_time_text,
)
from neurowatch.theme import COLORS, mono_font, playback_transport_stylesheet, ui_font
from neurowatch.utils import recorder_time

logger = logging.getLogger(__name__)

_BG = QColor(COLORS.surface_sunken)
_RULER_BG = QColor(COLORS.surface)
_RULER_TEXT = QColor(COLORS.text_muted)
_SEGMENT_FILL = QColor(46, 228, 112, 190)
_SEGMENT_BORDER = QColor(16, 140, 72, 230)
_PLAYHEAD = QColor(239, 68, 68)  # red
_GRID_LINE = QColor(COLORS.border)
_ROW_LABEL_BG = QColor(COLORS.surface_sunken)
_ROW_LABEL_TEXT = QColor(COLORS.text_muted)
_MOTION_FILL = QColor(249, 115, 22)
_EVENT_FILLS = {kind: QColor(color) for kind, color in EVENT_COLORS.items()}
# Gaps: a faint tint of the cause under a hatch in a muted shade of it.
_GAP_TINTS = {cause: QColor(color) for cause, color in CAUSE_COLORS.items()}
for _tint in _GAP_TINTS.values():
    _tint.setAlpha(40)
_GAP_HATCHES = {
    cause: QBrush(QColor(color).lighter(115), Qt.BrushStyle.BDiagPattern)
    for cause, color in CAUSE_COLORS.items()
}
_PERCENT_W = 40  # the row's recorded share, right of its label

_RULER_H = 22  # pixels for time ruler
_DATE_BAND_H = 22
_SCROLLBAR_H = 12
# Ruler spacings, from close up to several days on screen.
_RULER_STEPS_MS = (
    1_000,
    5_000,
    10_000,
    30_000,
    60_000,
    300_000,
    600_000,
    900_000,
    1_800_000,
    3_600_000,
    7_200_000,
    10_800_000,
    21_600_000,
    43_200_000,
    86_400_000,
)
_MIN_TICK_SPACING_PX = 80
_DAY_MS = 86_400_000
_DAY_STEPS = (2, 3, 7, 14, 30, 60, 90, 180, 365)
_SPEEDS = ((0.25, "×¼"), (0.5, "×½"), (1.0, "×1"), (2.0, "×2"), (4.0, "×4"))


def ruler_ticks(view_start_ms: int, view_end_ms: int, track_w: int) -> tuple[int, list[int]]:
    """Ruler spacing and mark times for a view: on the recorder's clock
    boundaries (whole hours, midnight in the recorder's time zone), as close
    as about 80 px between labels allows. Marks stay on those boundaries
    across a daylight saving change inside the view."""
    duration = max(1, view_end_ms - view_start_ms)
    max_ticks = max(1, int(track_w // _MIN_TICK_SPACING_PX))
    step = next((s for s in _RULER_STEPS_MS if duration / s <= max_ticks), None)
    if step is None:
        days = math.ceil(duration / max_ticks / _DAY_MS)
        step = next((d for d in _DAY_STEPS if d >= days), days) * _DAY_MS
    ticks: list[int] = []
    try:
        wall_start = recorder_time.wall_ms(view_start_ms)
        wall_end = recorder_time.wall_ms(view_end_ms)
        # A clock going back can make the end's wall time earlier than the start's.
        first = -(-min(wall_start, wall_end) // step) * step
        for wall in range(first, max(wall_start, wall_end) + 1, step):
            at = recorder_time.from_wall_ms(wall)
            # Wall times in a gap land on the same instant as the next mark.
            if view_start_ms <= at <= view_end_ms and (not ticks or at > ticks[-1]):
                ticks.append(at)
    except (OverflowError, OSError, ValueError):
        ticks = list(range(-(-view_start_ms // step) * step, view_end_ms + 1, step))
    if not ticks:
        ticks = [view_start_ms]
    return step, ticks


def tick_label(at_ms: int, step_ms: int) -> str:
    """A ruler label: seconds close up, the date at midnight, else HH:MM."""
    try:
        local = recorder_time.to_local(at_ms)
    except (OverflowError, OSError, ValueError):
        return _ms_to_hms(at_ms)
    if step_ms < 60_000:
        return local.strftime("%H:%M:%S")
    if step_ms >= 180 * _DAY_MS:
        return local.strftime("%b %Y")
    if step_ms >= _DAY_MS:
        return local.strftime("%b %d")
    if local.hour == 0 and local.minute == 0:
        return local.strftime("%b %d")
    return local.strftime("%H:%M")


_MARGIN = 8
_ROW_LABEL_W = 140
_ROW_GAP = 8
_ROW_H = 24


class PlaybackTimeline(QWidget):
    """Full-width timeline — ruler, segment blocks, playhead, zoom/seek."""

    # Use Python-object payloads for epoch-millisecond timestamps to avoid
    # Qt int32 overflow warnings on large absolute values.
    seek_requested = Signal(object)  # ms absolute timestamp
    playhead_changed = Signal(object)  # ms absolute timestamp (UI display sync)
    play_pause_toggled = Signal(bool)  # True = play, False = pause
    speed_changed = Signal(float)

    #: Gaps and coverage are drawn only where turned on (the playback view);
    #: the export trim timeline and others keep the plain look.
    _coverage_enabled = False

    def __init__(self, parent: QWidget | None = None) -> None:
        super().__init__(parent)
        self._range_start_ms: int = 0
        self._range_end_ms: int = 3_600_000
        self._view_start_ms: int = 0
        self._view_end_ms: int = 3_600_000
        self._playhead_ms: int = 0
        # [{label: str, segments: [{start_ms, end_ms}]}]
        self._segment_rows: list[dict] = []
        self._motion_events: dict[str, list[Event]] = {}
        # Per camera id: gaps sorted by start (and their starts, for lookups),
        # and coverage (the backend's, else computed from the segments).
        self._gaps: dict[str, list[Gap]] = {}
        self._gap_starts: dict[str, list[int]] = {}
        self._coverage: dict[str, CameraCoverage] = {}
        self._is_playing: bool = False
        self._event_review = False
        self._event_plan_dirty = True
        self._event_padding: dict[str, tuple[int, int]] = {}
        self._event_plan = EventReviewPlan(())
        self._speed: float = 1.0
        self._dragging: bool = False
        self._preferred_height: int = 150

        self.setMinimumHeight(80)
        self._requested_minimum_height = 80
        self._last_controls_minimum = 80
        self.setSizePolicy(QSizePolicy.Policy.Expanding, QSizePolicy.Policy.Preferred)
        self.setMouseTracking(True)

        # Build controls row
        ctrl = QWidget(self)
        ctrl.setObjectName("playbackTransport")
        ctrl.setStyleSheet(playback_transport_stylesheet())
        self._ctrl_layout = QGridLayout(ctrl)
        self._ctrl_layout.setSizeConstraint(QLayout.SizeConstraint.SetNoConstraint)
        self._ctrl_layout.setContentsMargins(8, 6, 8, 6)
        self._ctrl_layout.setHorizontalSpacing(8)
        self._ctrl_layout.setVerticalSpacing(6)
        self._ctrl_layout.setColumnStretch(1, 1)
        self._buttons = QWidget(ctrl)
        ctrl_layout = QHBoxLayout(self._buttons)
        ctrl_layout.setContentsMargins(0, 0, 0, 0)
        ctrl_layout.setSpacing(4)
        self._details = QWidget(ctrl)
        details_layout = QHBoxLayout(self._details)
        details_layout.setContentsMargins(0, 0, 0, 0)
        details_layout.setSpacing(8)
        self._ctrl_layout.addWidget(self._buttons, 0, 0)
        self._ctrl_layout.addWidget(self._details, 0, 1)
        self._controls_wrapped = False

        self._play_btn = QPushButton("▶ Play")
        self._play_btn.setObjectName("playbackPlay")
        self._play_btn.setFixedSize(72, 30)
        self._play_btn.clicked.connect(self._on_play_pause)
        ctrl_layout.addWidget(self._play_btn)

        # Speeds: the current one stays highlighted; ×1 is normal speed.
        self._speed_group = QButtonGroup(self)
        self._speed_group.setExclusive(True)
        self._speed_buttons: dict[float, QPushButton] = {}
        for rate, label in _SPEEDS:
            btn = QPushButton(label)
            btn.setCheckable(True)
            btn.setFixedSize(36, 30)
            btn.setToolTip("Normal speed" if rate == 1.0 else f"Play at {label}")
            btn.setAccessibleName("Normal speed" if rate == 1.0 else f"Speed {label}")
            btn.clicked.connect(lambda _checked=False, r=rate: self._on_speed(r))
            self._speed_group.addButton(btn)
            self._speed_buttons[rate] = btn
            ctrl_layout.addWidget(btn)
        self._speed_buttons[1.0].setChecked(True)

        self._fit_btn = QPushButton("⤢ Fit")
        self._fit_btn.setFixedSize(52, 30)
        self._fit_btn.setToolTip("Show the whole loaded range (scroll on the timeline to zoom)")
        self._fit_btn.clicked.connect(self.fit_view)
        ctrl_layout.addWidget(self._fit_btn)
        self._motion_legend = QLabel("■ Motion")
        self._motion_legend.setObjectName("playbackMotionLegend")
        self._motion_legend.setToolTip("Orange marks show motion, intrusion and line crossing")
        self._motion_legend.hide()
        details_layout.addWidget(self._motion_legend)
        self._coverage_label = QLabel()
        self._coverage_label.setObjectName("playbackCoverage")
        self._coverage_label.setAccessibleName("Share recorded")
        self._coverage_label.hide()
        details_layout.addWidget(self._coverage_label)
        details_layout.addStretch()

        self._time_label = QLabel("--:--:--")
        self._time_label.setObjectName("playbackClock")
        self._time_label.setFont(mono_font(8))
        details_layout.addWidget(self._time_label)

        # Ticker that advances the playhead while playing
        self._ticker = QTimer(self)
        self._ticker.setInterval(250)
        self._ticker.timeout.connect(self._on_tick)

        # Pans the view when zoomed in (in seconds from the range start).
        self._scrollbar = QScrollBar(Qt.Orientation.Horizontal, self)
        self._scrollbar.setFixedHeight(_SCROLLBAR_H)
        self._scrollbar.setAccessibleName("Timeline position")
        self._scrollbar.valueChanged.connect(self._on_scrollbar)
        self._scrollbar.hide()
        self._syncing_scrollbar = False

        # Place controls at the bottom
        self._ctrl = ctrl
        # Nothing to play until recordings are loaded.
        self._set_controls_enabled(False)
        self._update_height()
        self._layout_controls()

    # ------------------------------------------------------------------
    # Public API
    # ------------------------------------------------------------------

    def set_range(self, start_ms: int, end_ms: int) -> None:
        """Set the total loadable time range."""
        self._range_start_ms = start_ms
        self._range_end_ms = max(end_ms, start_ms + 1000)
        self._event_plan_dirty = True
        self._view_start_ms = start_ms
        self._view_end_ms = self._range_end_ms
        self._playhead_ms = start_ms
        # Recordings load at normal speed.
        self._speed = 1.0
        self._speed_buttons[1.0].setChecked(True)
        self._reset_coverage()
        self._sync_scrollbar()
        self.update()
        self._update_time_label()
        self.playhead_changed.emit(self._playhead_ms)

    def fit_view(self) -> None:
        """Show the whole loaded range."""
        self._view_start_ms = self._range_start_ms
        self._view_end_ms = self._range_end_ms
        self._sync_scrollbar()
        self.update()

    def set_segments(self, segments: list[dict]) -> None:
        """Backward-compatible single-row segment API."""
        if not segments:
            self.set_camera_rows([])
            return
        self.set_camera_rows([{"label": "All", "segments": segments}])

    def set_camera_rows(self, rows: list[dict]) -> None:
        """Update per-camera rows.

        Each row: {"label": str, "segments": [{"start_ms": int, "end_ms": int}]}
        Overlapping segments within a row are merged to avoid darker overlap blocks.
        """
        normalized_rows: list[dict] = []
        for row in rows:
            label = str(
                row.get("label") or row.get("camera_name") or row.get("camera_id") or "Camera"
            )
            src_segments = row.get("segments") or []
            parsed: list[dict] = []
            for seg in src_segments:
                s = int(seg.get("start_ms", 0))
                raw_end = seg.get("end_ms")
                e = int(raw_end) if raw_end is not None else s + 60_000
                if e <= s:
                    continue
                parsed.append({"start_ms": s, "end_ms": e})
            merged = self._merge_segments(parsed)
            normalized_rows.append(
                {"camera_id": row.get("camera_id"), "label": label, "segments": merged}
            )
        self._segment_rows = normalized_rows
        self._motion_events.clear()
        self._event_plan_dirty = True
        self._motion_legend.hide()
        self._reset_coverage()
        self._set_controls_enabled(bool(normalized_rows))
        self._update_height()
        self.update()

    # ------------------------------------------------------------------
    # Recording coverage (gaps and the share recorded)
    # ------------------------------------------------------------------

    def set_coverage_enabled(self, enabled: bool) -> None:
        """Draw gaps and the share recorded (off by default)."""
        self._coverage_enabled = enabled
        self._reset_coverage()
        self.update()

    def set_coverage(self, camera_id: str, coverage: CameraCoverage | None) -> None:
        """Show the backend's gaps (with causes) and days for a loaded camera;
        ``None`` keeps the gaps computed from its segments."""
        self.set_coverages({camera_id: coverage})

    def set_coverages(self, found: Mapping[str, CameraCoverage | None]) -> None:
        """:meth:`set_coverage` for several cameras, summed up once."""
        if not self._coverage_enabled:
            return
        rows = {str(row.get("camera_id") or ""): row for row in self._segment_rows}
        for camera_id, coverage in found.items():
            row = rows.get(camera_id)
            if row is None or not camera_id:
                continue
            self._set_row_coverage(camera_id, coverage or self._local_coverage(row))
        self._update_coverage_label()
        self.update()

    def _local_coverage(self, row: dict) -> CameraCoverage:
        def day_bounds(at_ms: int) -> tuple[int, int]:
            return recorder_time.day_bounds_ms(recorder_time.date_of(at_ms))

        return local_coverage(
            row.get("segments") or [],
            self._range_start_ms,
            self._range_end_ms,
            int(time.time() * 1000),
            day_bounds,
        )

    def _set_row_coverage(self, camera_id: str, coverage: CameraCoverage) -> None:
        gaps = sorted(coverage.gaps, key=lambda gap: gap.start_ms)
        self._coverage[camera_id] = coverage
        self._gaps[camera_id] = gaps
        self._gap_starts[camera_id] = [gap.start_ms for gap in gaps]

    def _reset_coverage(self) -> None:
        """Forget the backend's coverage; gaps from the loaded segments only."""
        self._coverage.clear()
        self._gaps.clear()
        self._gap_starts.clear()
        if self._coverage_enabled:
            for row in self._segment_rows:
                camera_id = str(row.get("camera_id") or "")
                if not camera_id:
                    continue
                try:
                    self._set_row_coverage(camera_id, self._local_coverage(row))
                except Exception:  # never let coverage break the timeline
                    logger.debug("Coverage from segments failed", exc_info=True)
        self._update_coverage_label()

    def _update_coverage_label(self) -> None:
        if not self._coverage_enabled or not self._segment_rows or not self._coverage:
            self._coverage_label.hide()
            self._layout_controls()
            return
        names = {str(row.get("camera_id")): str(row.get("label")) for row in self._segment_rows}
        try:
            text, tooltip, pill_level = summary(
                {
                    camera_id: coverage.days
                    for camera_id, coverage in self._coverage.items()
                    if not coverage.local  # no share without the recorder's answer
                },
                names,
            )
        except Exception:
            logger.debug("Coverage summary failed", exc_info=True)
            text = ""
        if not text:
            self._coverage_label.hide()
            self._layout_controls()
            return
        if any(coverage.local for coverage in self._coverage.values()):
            tooltip += "\nNot known for some cameras."
        if not all(coverage.complete for coverage in self._coverage.values()):
            tooltip += "\nOnly part of this range could be checked; narrow it for detail."
        foreground, background = LEVEL_COLORS.get(pill_level, LEVEL_COLORS["none"])
        self._coverage_label.setStyleSheet(
            f"QLabel#playbackCoverage {{ color: {foreground}; background: {background}; "
            "border-radius: 9px; padding: 2px 8px; font-size: 11px; }"
        )
        self._coverage_label.setText(text)
        self._coverage_label.setToolTip(tooltip)
        self._coverage_label.show()
        self._layout_controls()

    def set_motion_events(self, events: list[Event]) -> None:
        """Overlay stored activity without changing coverage or the playhead."""
        self._motion_events.clear()
        self._event_plan_dirty = True
        camera_ids = {row.get("camera_id") for row in self._segment_rows}
        for event in events:
            if event.kind in PLAYBACK_KINDS and event.camera_id in camera_ids and event.camera_id:
                self._motion_events.setdefault(event.camera_id, []).append(event)
        for camera_events in self._motion_events.values():
            camera_events.sort(key=lambda event: EVENT_PRIORITY.get(event.kind, 0))
        self._motion_legend.setText("■ Events")
        self._motion_legend.setToolTip(
            "Orange: motion/analytics · Purple: tamper · Cyan: alarm input · "
            "Red: camera/recording problems · Blue: bookmarks · Grey: other camera events"
        )
        self._motion_legend.setVisible(bool(self._segment_rows))
        self._layout_controls()
        self.update()

    def set_motion_status(self, message: str) -> None:
        """Explain when motion history is loading or could not be read."""
        self._motion_legend.setText(message)
        self._motion_legend.setToolTip(message)
        self._motion_legend.setVisible(bool(self._segment_rows))
        self._layout_controls()
        self.update()

    def update_motion_event(self, event: Event) -> bool:
        """Keep an overlapping event's end/current state up to date from the feed."""
        if (
            event.kind not in PLAYBACK_KINDS
            or not event.camera_id
            or event.camera_id not in {row.get("camera_id") for row in self._segment_rows}
            or event.start_ms > self._range_end_ms
            or (event.end_ms is not None and event.end_ms < self._range_start_ms)
        ):
            return False
        events = self._motion_events.setdefault(event.camera_id, [])
        for i, previous in enumerate(events):
            if previous.id == event.id:
                events[i] = event
                if (previous.kind, previous.start_ms, previous.end_ms) != (
                    event.kind,
                    event.start_ms,
                    event.end_ms,
                ):
                    self._event_plan_dirty = True
                if previous.kind != event.kind:
                    events.sort(key=lambda event: EVENT_PRIORITY.get(event.kind, 0))
                break
        else:
            bisect.insort_right(events, event, key=lambda event: EVENT_PRIORITY.get(event.kind, 0))
            self._event_plan_dirty = True
        self.update()
        return True

    def _review_plan(self) -> EventReviewPlan:
        if self._event_plan_dirty:
            self._event_plan = event_review_plan(
                (event for events in self._motion_events.values() for event in events),
                {
                    str(row["camera_id"]): [
                        (int(s["start_ms"]), int(s["end_ms"])) for s in row["segments"]
                    ]
                    for row in self._segment_rows
                    if row.get("camera_id")
                },
                now_ms=int(time.time() * 1000),
                bounds=(self._range_start_ms, self._range_end_ms),
                padding=self._event_padding,
            )
            self._event_plan_dirty = False
        return self._event_plan

    def set_event_review(
        self, enabled: bool, *, padding: dict[str, tuple[int, int]] | None = None
    ) -> None:
        """Skip quiet footage through existing seek/pause signals; default is off."""
        self._event_review = enabled
        if padding is not None:
            self._event_padding = dict(padding)
            self._event_plan_dirty = True
        if enabled:
            plan = self._review_plan()
            if not plan.intervals:
                self.set_motion_status("No recorded event footage in this range")
            if self._is_playing:
                self._advance_event_review(self._playhead_ms)
        else:
            self.set_motion_status("■ Events")

    def _advance_event_review(self, at_ms: int) -> bool:
        plan = self._review_plan()
        target = plan.next_at(at_ms)
        if target is None:
            if plan.intervals:
                self.set_playhead(plan.intervals[-1][1])
            self._stop_at_end()
            return True
        if target != at_ms:
            self.set_playhead(target)
            self.seek_requested.emit(target)
            return True
        return False

    def set_playhead(self, ts_ms: int) -> None:
        """Move the playhead without emitting seek_requested (external update)."""
        self._playhead_ms = ts_ms
        self._ensure_playhead_visible()
        self.update()
        self._update_time_label()
        self.playhead_changed.emit(self._playhead_ms)

    def _set_controls_enabled(self, enabled: bool) -> None:
        if not enabled and self._is_playing:
            self.stop_playback()
        for button in self._ctrl.findChildren(QPushButton):
            button.setEnabled(enabled)

    def pause(self) -> None:
        """Pause, as the Pause button does, if playing."""
        if self._is_playing:
            self.stop_playback()
            self.play_pause_toggled.emit(False)

    def stop_playback(self) -> None:
        """Stop the ticker and update button state."""
        self._is_playing = False
        self._ticker.stop()
        self._play_btn.setText("▶ Play")

    def ruler_height(self) -> int:
        """Keep a visible day header above hourly marks on a multi-day selection."""
        _, _, width = self._track_bounds()
        step, _ = ruler_ticks(self._view_start_ms, self._view_end_ms, width)
        return _RULER_H + (_DATE_BAND_H if step < _DAY_MS and self._spans_days() else 0)

    # ------------------------------------------------------------------
    # Qt events
    # ------------------------------------------------------------------

    def event(self, event: QEvent) -> bool:
        if event.type() == QEvent.Type.ToolTip and isinstance(event, QHelpEvent):
            found = self._motion_at(event.pos())
            gap = self._gap_at(event.pos()) if found is None else None
            if gap is not None:
                row, hole = gap
                QToolTip.showText(event.globalPos(), gap_tooltip(str(row["label"]), hole), self)
            elif found is not None:
                row, motion = found
                end = full_time_text(motion.end_ms) if motion.end_ms is not None else "ongoing"
                text = f"{row['label']} · {motion.label}\n{full_time_text(motion.start_ms)} – {end}"
                duration = duration_text(motion)
                if duration:
                    text += f"\nDuration: {duration}"
                if motion.detail:
                    text += f"\n{motion.detail}"
                QToolTip.showText(event.globalPos(), text, self)
            else:
                left, right, _ = self._track_bounds()
                track_h = self.height() - self._ctrl.height() - _SCROLLBAR_H - 2
                at = self._x_to_ms(event.pos().x())
                if (
                    left <= event.pos().x() <= right
                    and 0 <= event.pos().y() < track_h
                    and at is not None
                ):
                    try:
                        text = recorder_time.strftime("%a, %d %b %Y\n%H:%M:%S", at)
                    except (ValueError, OverflowError, OSError):
                        text = _ms_to_hms(at)
                    QToolTip.showText(event.globalPos(), text, self)
                else:
                    QToolTip.hideText()
            event.accept()
            return True
        return super().event(event)

    def resizeEvent(self, event: QResizeEvent) -> None:
        self._layout_controls()
        super().resizeEvent(event)

    def sizeHint(self) -> QSize:
        return QSize(640, self._preferred_height)

    def paintEvent(self, _event: QPaintEvent) -> None:
        painter = QPainter(self)
        w = self.width()
        track_h = self.height() - self._ctrl.height() - _SCROLLBAR_H - 2

        # Background
        painter.fillRect(0, 0, w, track_h, _BG)
        if not self._segment_rows:
            # Nothing loaded: no ruler of a range nobody chose.
            painter.setPen(_RULER_TEXT)
            painter.setFont(ui_font(9))
            painter.drawText(
                0,
                0,
                w,
                track_h,
                Qt.AlignmentFlag.AlignCenter,
                "Load recordings to see their timeline",
            )
            painter.end()
            return

        # Ruler strip
        painter.fillRect(0, 0, w, self.ruler_height(), _RULER_BG)
        self._draw_ruler(painter, w)

        # Segment blocks
        self._draw_segments(painter, w, track_h)
        self._draw_day_boundaries(painter, track_h)

        # Playhead
        self._draw_playhead(painter, w, track_h)

        painter.end()

    def wheelEvent(self, event: QWheelEvent) -> None:
        sideways = event.angleDelta().x()
        delta = event.angleDelta().y()
        if event.modifiers() & Qt.KeyboardModifier.ShiftModifier and not sideways:
            sideways, delta = delta, 0
        if sideways and abs(sideways) >= abs(delta):
            # Sideways scroll moves through time; zoom is unchanged.
            view_dur = self._view_end_ms - self._view_start_ms
            self._pan_to(self._view_start_ms - int(sideways / 120 * 0.15 * view_dur))
            event.accept()
            return
        if delta == 0:
            super().wheelEvent(event)
            return

        track_left, _, track_w = self._track_bounds()
        if track_w <= 0:
            return

        cursor_frac = max(
            0.0,
            min(1.0, (event.position().x() - track_left) / track_w),
        )
        view_dur = self._view_end_ms - self._view_start_ms
        cursor_ms = self._view_start_ms + cursor_frac * view_dur

        factor = 1.4 if delta > 0 else 1.0 / 1.4
        range_total = self._range_end_ms - self._range_start_ms
        new_dur = max(10_000, min(range_total, view_dur / factor))
        new_start = int(cursor_ms - cursor_frac * new_dur)
        new_start = max(self._range_start_ms, min(new_start, self._range_end_ms - int(new_dur)))

        self._view_start_ms = new_start
        self._view_end_ms = new_start + int(new_dur)
        self._sync_scrollbar()
        self.update()
        event.accept()

    def _pan_to(self, start_ms: int) -> None:
        view_dur = self._view_end_ms - self._view_start_ms
        start = max(self._range_start_ms, min(start_ms, self._range_end_ms - view_dur))
        self._view_start_ms = start
        self._view_end_ms = start + view_dur
        self._sync_scrollbar()
        self.update()

    def _on_scrollbar(self, value: int) -> None:
        if not self._syncing_scrollbar:
            self._pan_to(self._range_start_ms + value * 1000)

    def _sync_scrollbar(self) -> None:
        """Show the scrollbar only when zoomed in, matching the view."""
        range_s = (self._range_end_ms - self._range_start_ms) // 1000
        view_s = max(1, (self._view_end_ms - self._view_start_ms) // 1000)
        zoomed = view_s < range_s
        self._syncing_scrollbar = True
        try:
            self._scrollbar.setRange(0, max(0, range_s - view_s))
            self._scrollbar.setPageStep(view_s)
            self._scrollbar.setSingleStep(max(1, view_s // 10))
            self._scrollbar.setValue((self._view_start_ms - self._range_start_ms) // 1000)
        finally:
            self._syncing_scrollbar = False
        self._scrollbar.setVisible(zoomed)
        self._layout_controls()

    def mousePressEvent(self, event: QMouseEvent) -> None:
        if event.button() == Qt.MouseButton.LeftButton:
            ts = self._x_to_ms(event.position().x())
            if ts is not None:
                self._dragging = True
                snapped = self._snap_to_segment(ts)
                self._playhead_ms = snapped
                self.update()
                self.playhead_changed.emit(snapped)
        super().mousePressEvent(event)

    def mouseMoveEvent(self, event: QMouseEvent) -> None:
        if self._dragging and event.buttons() & Qt.MouseButton.LeftButton:
            ts = self._x_to_ms(event.position().x())
            if ts is not None:
                snapped = self._snap_to_segment(ts)
                self._playhead_ms = snapped
                self.update()
                self.playhead_changed.emit(snapped)
        super().mouseMoveEvent(event)

    def mouseReleaseEvent(self, event: QMouseEvent) -> None:
        if event.button() == Qt.MouseButton.LeftButton:
            ts = self._x_to_ms(event.position().x())
            if ts is not None:
                snapped = self._snap_to_segment(ts)
                self._playhead_ms = snapped
                self.update()
                self.playhead_changed.emit(snapped)
                self.seek_requested.emit(snapped)
            self._dragging = False
        super().mouseReleaseEvent(event)

    # ------------------------------------------------------------------
    # Drawing helpers
    # ------------------------------------------------------------------

    def _draw_ruler(self, painter: QPainter, w: int) -> None:
        view_dur = max(1, self._view_end_ms - self._view_start_ms)
        track_left, _, track_w = self._track_bounds(w)
        _, ticks = ruler_ticks(self._view_start_ms, self._view_end_ms, track_w)

        painter.setFont(mono_font(8))
        painter.setPen(_RULER_TEXT)
        painter.save()
        ruler_h = self.ruler_height()
        painter.setClipRect(QRect(track_left, 0, track_w + 1, ruler_h))
        if ruler_h > _RULER_H:
            painter.fillRect(track_left, 0, track_w, _DATE_BAND_H, QColor(COLORS.surface_raised))
            painter.setFont(ui_font(8, QFont.Weight.DemiBold))
            for _start, _end, box, text in self._day_bands(w):
                painter.drawText(box, Qt.AlignmentFlag.AlignCenter, text)
            painter.setFont(mono_font(8))

        for tick in ticks:
            x = int(track_left + (tick - self._view_start_ms) / view_dur * track_w)
            painter.drawLine(x, ruler_h - 6, x, ruler_h)
        for _, rect, text in self._ruler_labels(w):
            painter.drawText(
                rect,
                Qt.AlignmentFlag.AlignLeft | Qt.AlignmentFlag.AlignVCenter,
                text,
            )
        painter.restore()

    def _ruler_labels(self, width: int | None = None) -> list[tuple[int, QRect, str]]:
        """Only draw measured labels that fit without colliding or crossing the gutter."""
        left, right, track_w = self._track_bounds(width)
        duration = max(1, self._view_end_ms - self._view_start_ms)
        step, ticks = ruler_ticks(self._view_start_ms, self._view_end_ms, track_w)
        metrics = QFontMetrics(mono_font(8))
        labels: list[tuple[int, QRect, str]] = []
        previous_right = left - 8
        ruler_h = self.ruler_height()
        bands = self._day_bands(width) if ruler_h > _RULER_H else []
        for tick in ticks:
            if ruler_h > _RULER_H:
                try:
                    text = recorder_time.strftime("%H:%M:%S" if step < 60_000 else "%H:%M", tick)
                except (ValueError, OverflowError, OSError):
                    text = _ms_to_hms(tick)
            else:
                text = tick_label(tick, step)
            label_w = metrics.horizontalAdvance(text) + 4
            if label_w > track_w:
                continue
            x = int(left + (tick - self._view_start_ms) / duration * track_w)
            if bands:
                day_end = next(
                    (end for start, end, _box, _name in bands if start <= tick < end), tick
                )
                limit = min(right, int(left + (day_end - self._view_start_ms) / duration * track_w))
                label_x = max(left, x + 2)
                if label_x + label_w > limit:
                    continue  # never move a midnight label back under the previous day's header
            else:
                label_x = max(left, min(x + 2, right - label_w))
            if label_x < previous_right + 8:
                continue
            rect = QRect(label_x, ruler_h - _RULER_H + 2, label_w, _RULER_H - 2)
            labels.append((tick, rect, text))
            previous_right = rect.right()
        return labels

    def _day_bands(self, width: int | None = None) -> list[tuple[int, int, QRect, str]]:
        """Visible calendar days on the recorder's clock, with labels contained
        in their own span."""
        if self.ruler_height() == _RULER_H:
            return []
        try:
            day = recorder_time.date_of(self._view_start_ms)
            start_year = recorder_time.date_of(self._range_start_ms).year
            end_year = recorder_time.date_of(self._range_end_ms).year
        except (ValueError, OverflowError, OSError):
            return []
        left, right, track_w = self._track_bounds(width)
        duration = max(1, self._view_end_ms - self._view_start_ms)
        metrics = QFontMetrics(ui_font(8, QFont.Weight.DemiBold))
        bands: list[tuple[int, int, QRect, str]] = []
        while True:
            try:
                following = day + datetime.timedelta(days=1)
                start, end = recorder_time.day_bounds_ms(day)
            except (ValueError, OverflowError, OSError):
                break
            if start >= self._view_end_ms:
                break
            x = max(left, int(left + (start - self._view_start_ms) / duration * track_w))
            ex = min(right, int(left + (end - self._view_start_ms) / duration * track_w))
            box = QRect(x + 3, 0, max(0, ex - x - 6), _DATE_BAND_H)
            year = " %Y" if start_year != end_year else ""
            text = day.strftime("%a, %b %d" + year)
            if metrics.horizontalAdvance(text) > box.width():
                text = day.strftime("%b %d" + year)
            if metrics.horizontalAdvance(text) > box.width():
                text = ""  # a tiny partial day has no room for an unambiguous label
            bands.append((start, end, box, text))
            day = following
        return bands

    def _draw_day_boundaries(self, painter: QPainter, track_h: int) -> None:
        painter.save()
        painter.setPen(QPen(QColor(100, 116, 139, 130), 1, Qt.PenStyle.DashLine))
        left, _, track_w = self._track_bounds()
        duration = max(1, self._view_end_ms - self._view_start_ms)
        for start, _end, _box, _text in self._day_bands():
            if self._view_start_ms < start < self._view_end_ms:
                x = int(left + (start - self._view_start_ms) / duration * track_w)
                painter.drawLine(x, 0, x, track_h)
        painter.restore()

    def _draw_segments(self, painter: QPainter, w: int, track_h: int) -> None:
        if not self._segment_rows:
            return

        view_dur = max(1, self._view_end_ms - self._view_start_ms)
        track_left, _, track_w = self._track_bounds(w)
        ruler_h = self.ruler_height()

        # Label gutter background + separator.
        if track_left > _MARGIN:
            painter.fillRect(
                QRect(_MARGIN, ruler_h, track_left - _MARGIN - 2, track_h - ruler_h),
                _ROW_LABEL_BG,
            )
            painter.setPen(_GRID_LINE)
            painter.drawLine(track_left - 2, ruler_h, track_left - 2, track_h)

        painter.setFont(ui_font(8))
        for row, row_y, row_h in self._row_geometry(track_h):
            label = str(row.get("label", "Camera"))
            segments = row.get("segments") or []
            camera_id = str(row.get("camera_id") or "")
            coverage = self._coverage.get(camera_id) if self._coverage_enabled else None
            row_percent = (
                coverage.percent() if coverage is not None and not coverage.local else None
            )
            if track_left > _MARGIN:
                label_w = track_left - _MARGIN - 8
                if row_percent is not None:
                    label_w -= _PERCENT_W
                    painter.setPen(QColor(LEVEL_COLORS[level(row_percent)][0]))
                    painter.drawText(
                        QRect(track_left - 6 - _PERCENT_W, row_y, _PERCENT_W, row_h),
                        Qt.AlignmentFlag.AlignVCenter | Qt.AlignmentFlag.AlignRight,
                        percent_text(row_percent),
                    )
                painter.setPen(_ROW_LABEL_TEXT)
                painter.drawText(
                    QRect(_MARGIN + 4, row_y, max(0, label_w), row_h),
                    Qt.AlignmentFlag.AlignVCenter | Qt.AlignmentFlag.AlignLeft,
                    painter.fontMetrics().elidedText(
                        label, Qt.TextElideMode.ElideRight, max(0, label_w)
                    ),
                )

            # Keep bars visually thick even with many rows.
            seg_h = max(1, row_h - 2)
            seg_y = row_y + max(0, (row_h - seg_h) // 2)
            if coverage is not None:
                self._draw_gaps(painter, camera_id, QRect(track_left, seg_y, track_w, seg_h))
            for seg in segments:
                s = int(seg.get("start_ms", 0))
                e = int(seg.get("end_ms") or s + 60_000)
                s = max(s, self._view_start_ms)
                e = min(e, self._view_end_ms)
                if e <= s:
                    continue
                sx = int(track_left + (s - self._view_start_ms) / view_dur * track_w)
                ex = int(track_left + (e - self._view_start_ms) / view_dur * track_w)
                rw = max(2, ex - sx)
                painter.fillRect(QRect(sx, seg_y, rw, seg_h), _SEGMENT_FILL)
                painter.setPen(_SEGMENT_BORDER)
                if rw > 2 and seg_h > 2:
                    painter.drawRect(QRect(sx, seg_y, rw - 1, seg_h - 1))

            for event in self._motion_events.get(str(row.get("camera_id") or ""), []):
                marker = self._motion_rect(event, row_y, row_h)
                if not marker.isNull():
                    painter.fillRect(marker, _EVENT_FILLS.get(event.kind, _MOTION_FILL))

            painter.setPen(_GRID_LINE)
            painter.drawLine(track_left, row_y + row_h + 1, w - _MARGIN, row_y + row_h + 1)

    def _visible_gaps(self, camera_id: str) -> list[Gap]:
        """The camera's gaps that reach into the view (sorted, so a bisect
        skips the ones before it)."""
        gaps = self._gaps.get(camera_id) or []
        starts = self._gap_starts.get(camera_id) or []
        first = max(0, bisect.bisect_right(starts, self._view_start_ms) - 1)
        last = bisect.bisect_left(starts, self._view_end_ms)
        return [gap for gap in gaps[first:last] if gap.end_ms > self._view_start_ms]

    def _draw_gaps(self, painter: QPainter, camera_id: str, track: QRect) -> None:
        """Hatched blocks where nothing was recorded, under the recordings."""
        view_dur = max(1, self._view_end_ms - self._view_start_ms)
        painter.save()
        painter.setPen(Qt.PenStyle.NoPen)
        for gap in self._visible_gaps(camera_id):
            s = max(gap.start_ms, self._view_start_ms)
            e = min(gap.end_ms, self._view_end_ms)
            sx = int(track.left() + (s - self._view_start_ms) / view_dur * track.width())
            ex = int(track.left() + (e - self._view_start_ms) / view_dur * track.width())
            rect = QRect(sx, track.top(), max(2, ex - sx), track.height())
            painter.fillRect(rect, _GAP_TINTS.get(gap.cause, _GAP_TINTS["unknown"]))
            painter.fillRect(rect, _GAP_HATCHES.get(gap.cause, _GAP_HATCHES["unknown"]))
        painter.restore()

    def _gap_at(self, point: QPoint) -> tuple[dict, Gap] | None:
        """The gap under ``point`` (precomputed lists only: no I/O on hover)."""
        if not self._coverage_enabled or not self._gaps:
            return None
        left, right, width = self._track_bounds()
        if not left <= point.x() <= right:
            return None
        at = self._x_to_ms(point.x())
        if at is None:
            return None
        # Gaps are at least 2 px wide on screen: find them within a pixel.
        slack = max(1, (self._view_end_ms - self._view_start_ms) // max(1, width))
        track_h = self.height() - self._ctrl.height() - _SCROLLBAR_H - 2
        for row, y, height in self._row_geometry(track_h):
            if not y <= point.y() < y + height:
                continue
            camera_id = str(row.get("camera_id") or "")
            gap = gap_at(
                self._gaps.get(camera_id) or [], self._gap_starts.get(camera_id) or [], at, slack
            )
            return (row, gap) if gap is not None else None
        return None

    def _row_geometry(self, track_h: int) -> list[tuple[dict, int, int]]:
        count = max(1, len(self._segment_rows))
        ruler_h = self.ruler_height()
        usable = max(1, track_h - ruler_h - 8)
        gap = min(_ROW_GAP, max(0, usable - count) // (count - 1)) if count > 1 else 0
        height = max(1, (usable - (count - 1) * gap) // count)
        return [
            (row, ruler_h + 4 + i * (height + gap), height)
            for i, row in enumerate(self._segment_rows)
        ]

    def _motion_rect(self, event: Event, row_y: int, row_h: int) -> QRect:
        end = event.end_ms
        if end is None:
            end = min(int(time.time() * 1000), self._range_end_ms)
        # Instant events remain visible at a minimum width even in long ranges.
        if event.start_ms > self._view_end_ms or end < self._view_start_ms:
            return QRect()
        start = max(event.start_ms, self._view_start_ms)
        end = min(max(start, end), self._view_end_ms)
        left, right, width = self._track_bounds()
        duration = max(1, self._view_end_ms - self._view_start_ms)
        x = min(right - 3, int(left + (start - self._view_start_ms) / duration * width))
        end_x = int(left + (end - self._view_start_ms) / duration * width)
        height = min(6, row_h)
        return QRect(x, row_y + row_h - height, min(right - x, max(3, end_x - x)), height)

    def _motion_at(self, point: QPoint) -> tuple[dict, Event] | None:
        track_h = self.height() - self._ctrl.height() - _SCROLLBAR_H - 2
        for row, y, height in self._row_geometry(track_h):
            if not y <= point.y() < y + height:
                continue
            for event in reversed(self._motion_events.get(str(row.get("camera_id") or ""), [])):
                if self._motion_rect(event, y, height).contains(point):
                    return row, event
        return None

    def _draw_playhead(self, painter: QPainter, w: int, track_h: int) -> None:
        if self._range_end_ms <= self._range_start_ms:
            return
        view_dur = max(1, self._view_end_ms - self._view_start_ms)
        if self._playhead_ms < self._view_start_ms or self._playhead_ms > self._view_end_ms:
            return
        track_left, _, track_w = self._track_bounds(w)
        x = int(track_left + (self._playhead_ms - self._view_start_ms) / view_dur * track_w)
        painter.setPen(_PLAYHEAD)
        painter.drawLine(x, 0, x, track_h)

    # ------------------------------------------------------------------
    # Coordinate helpers
    # ------------------------------------------------------------------

    def _x_to_ms(self, x: float) -> int | None:
        track_left, _, track_w = self._track_bounds()
        if track_w <= 0:
            return None
        frac = max(0.0, min(1.0, (x - track_left) / track_w))
        view_dur = self._view_end_ms - self._view_start_ms
        return int(self._view_start_ms + frac * view_dur)

    def _ensure_playhead_visible(self) -> None:
        if self._playhead_ms < self._view_start_ms or self._playhead_ms > self._view_end_ms:
            view_dur = self._view_end_ms - self._view_start_ms
            new_start = self._playhead_ms - view_dur // 2
            new_start = max(
                self._range_start_ms,
                min(new_start, self._range_end_ms - view_dur),
            )
            self._view_start_ms = new_start
            self._view_end_ms = new_start + view_dur
            self._sync_scrollbar()

    # ------------------------------------------------------------------
    # Control handlers
    # ------------------------------------------------------------------

    def toggle_play(self) -> None:
        """Play or pause, as the Play button does (the Space key)."""
        if self._play_btn.isEnabled():
            self._on_play_pause()

    def _on_play_pause(self) -> None:
        if not self._is_playing and self._event_review:
            if self._review_plan().next_at(self._playhead_ms) is None:
                self._stop_at_end()
                return
            self._advance_event_review(self._playhead_ms)
        self._is_playing = not self._is_playing
        if self._is_playing:
            self._play_btn.setText("⏸ Pause")
            self._ticker.start()
        else:
            self._play_btn.setText("▶ Play")
            self._ticker.stop()
        self.play_pause_toggled.emit(self._is_playing)

    def _on_speed(self, rate: float) -> None:
        self._speed = rate
        self._speed_buttons[rate].setChecked(True)
        self.speed_changed.emit(rate)

    def _stop_at_end(self) -> None:
        """The playhead ran out: show Play and pause the video too, so it never
        keeps running behind a timeline that says it stopped."""
        self.stop_playback()
        self.play_pause_toggled.emit(False)

    def _on_tick(self) -> None:
        if not self._is_playing:
            return
        step_ms = int(250 * self._speed)
        new_ts = self._playhead_ms + step_ms
        if self._event_review and self._advance_event_review(new_ts):
            return

        if new_ts >= self._range_end_ms:
            new_ts = self._range_end_ms
            self._stop_at_end()
            self._playhead_ms = new_ts
            self._ensure_playhead_visible()
            self.update()
            self._update_time_label()
            self.playhead_changed.emit(self._playhead_ms)
            return

        # If we've entered a gap, jump to the next segment start.
        if not self._is_in_any_segment(new_ts):
            next_start = self._find_next_segment_start(new_ts)
            if next_start is None:
                # No more footage — stop playback.
                self._stop_at_end()
                return
            new_ts = next_start
            self._playhead_ms = new_ts
            self._ensure_playhead_visible()
            self.update()
            self._update_time_label()
            self.playhead_changed.emit(self._playhead_ms)
            self.seek_requested.emit(self._playhead_ms)
            return

        self._playhead_ms = new_ts
        self._ensure_playhead_visible()
        self.update()
        self._update_time_label()
        self.playhead_changed.emit(self._playhead_ms)

    def _is_in_any_segment(self, ts_ms: int) -> bool:
        """Return True if ts_ms falls within any segment across all camera rows."""
        for row in self._segment_rows:
            for seg in row.get("segments") or []:
                if int(seg["start_ms"]) <= ts_ms < int(seg["end_ms"]):
                    return True
        return False

    def _find_next_segment_start(self, ts_ms: int) -> int | None:
        """Return the earliest segment start_ms strictly after ts_ms, or None."""
        best: int | None = None
        for row in self._segment_rows:
            for seg in row.get("segments") or []:
                s = int(seg["start_ms"])
                if s > ts_ms and (best is None or s < best):
                    best = s
        return best

    def _snap_to_segment(self, ts_ms: int) -> int:
        """Snap ts_ms to a valid segment position.

        - If ts_ms is already inside a segment, return it unchanged.
        - Otherwise snap to the start of the nearest segment so playback always
          begins at a clean in-point (segment end is not a valid play position).
        - If no segments exist, return ts_ms unchanged.
        """
        if self._is_in_any_segment(ts_ms):
            return ts_ms

        best_start: int | None = None
        best_dist = -1
        for row in self._segment_rows:
            for seg in row.get("segments") or []:
                s = int(seg["start_ms"])
                dist = abs(s - ts_ms)
                if best_start is None or dist < best_dist:
                    best_start = s
                    best_dist = dist

        return best_start if best_start is not None else ts_ms

    def recorder_zone_changed(self) -> None:
        """Redraw the ruler, day bands and time label in the recorder's new
        time zone (``recorder_time``)."""
        self._update_time_label()
        self.update()

    def _update_time_label(self) -> None:
        text = _ms_to_hms(self._playhead_ms)
        if self._range_end_ms - self._range_start_ms > 86_400_000 or self._spans_days():
            try:
                day = recorder_time.strftime("%b %d", self._playhead_ms)
                text = f"{day} {text}"
            except (OverflowError, OSError, ValueError):
                pass
        self._time_label.setText(text)
        self._layout_controls()

    def _spans_days(self) -> bool:
        try:
            first = recorder_time.date_of(self._range_start_ms)
            last = recorder_time.date_of(self._range_end_ms)
        except (OverflowError, OSError, ValueError):
            return False
        return first != last

    def _layout_controls(self) -> None:
        self._ctrl.ensurePolished()
        margins = self._ctrl_layout.contentsMargins()
        needed = self._buttons.minimumSizeHint().width() + self._details.minimumSizeHint().width()
        needed += margins.left() + margins.right() + self._ctrl_layout.horizontalSpacing()
        wrapped = needed > self.width()
        if wrapped != self._controls_wrapped:
            self._controls_wrapped = wrapped
            self._ctrl_layout.removeWidget(self._details)
            if wrapped:
                self._ctrl_layout.addWidget(self._details, 1, 0, 1, 2)
            else:
                self._ctrl_layout.addWidget(self._details, 0, 1)
        ctrl_h = self._ctrl.sizeHint().height()
        self._ctrl.setGeometry(0, self.height() - ctrl_h, self.width(), ctrl_h)
        left, _, track_w = self._track_bounds()
        self._scrollbar.setGeometry(
            left, self.height() - ctrl_h - _SCROLLBAR_H - 1, track_w, _SCROLLBAR_H
        )
        ruler_h = self.ruler_height()
        base_min = ruler_h + 20 + _SCROLLBAR_H + ctrl_h
        if self.minimumHeight() != self._last_controls_minimum:
            # Export's trim timeline sets its own 140 px floor. Preserve that
            # while allowing our automatic toolbar minimum to shrink again.
            self._requested_minimum_height = self.minimumHeight()
        minimum = max(self._requested_minimum_height, base_min)
        self._last_controls_minimum = minimum
        if self.minimumHeight() != minimum:
            self.setMinimumHeight(minimum)
        row_count = max(1, len(self._segment_rows))
        track_h = ruler_h + 8 + row_count * _ROW_H + max(0, row_count - 1) * _ROW_GAP + 8
        preferred = track_h + _SCROLLBAR_H + 2 + ctrl_h
        if preferred != self._preferred_height:
            self._preferred_height = preferred
            self.updateGeometry()

    def _update_height(self) -> None:
        self._layout_controls()

    def _track_bounds(self, width: int | None = None) -> tuple[int, int, int]:
        w = self.width() if width is None else width
        label_w = _ROW_LABEL_W if self._segment_rows else 0
        left = _MARGIN + label_w
        right = w - _MARGIN
        if right <= left:
            right = left + 1
        return left, right, right - left

    def _merge_segments(self, segments: list[dict]) -> list[dict]:
        if not segments:
            return []
        items = sorted(segments, key=lambda s: int(s.get("start_ms", 0)))
        merged: list[dict] = []
        for seg in items:
            s = int(seg.get("start_ms", 0))
            e = int(seg.get("end_ms", s + 1))
            if e <= s:
                continue
            if not merged:
                merged.append({"start_ms": s, "end_ms": e})
                continue
            last = merged[-1]
            ls = int(last["start_ms"])
            le = int(last["end_ms"])
            if s <= le:
                last["start_ms"] = min(ls, s)
                last["end_ms"] = max(le, e)
            else:
                merged.append({"start_ms": s, "end_ms": e})
        return merged


# ---------------------------------------------------------------------------
# Utilities
# ---------------------------------------------------------------------------


def _ms_to_hms(ms: int) -> str:
    """Format milliseconds as HH:MM:SS.

    Uses the recorder's wall clock for epoch-like timestamps when possible.
    Falls back safely for out-of-range values to avoid paint-event exceptions.
    """
    total_sec = ms // 1000
    hours = total_sec // 3600
    minutes = (total_sec % 3600) // 60
    seconds = total_sec % 60
    if ms >= 86_400_000:  # >= 24h — likely epoch-like value
        try:
            # datetime supports years up to 9999. Keep UI robust if DB data is malformed.
            if ms <= 253_402_300_799_000:
                return recorder_time.strftime("%H:%M:%S", ms)
        except (OverflowError, OSError, ValueError):
            pass
        # Safe fallback: normalize to time-of-day without datetime conversion.
        day_sec = total_sec % 86_400
        h = day_sec // 3600
        m = (day_sec % 3600) // 60
        s = day_sec % 60
        return f"{h:02d}:{m:02d}:{s:02d}"
    return f"{hours:02d}:{minutes:02d}:{seconds:02d}"
