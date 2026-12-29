"""Single camera cell — matches reference NVR UI design.

Each cell shows:
  - Top-left: green-background camera name label
  - Top-left (next to name): LIVE green badge or OFFLINE orange badge
  - Center (if offline): large OFFLINE overlay text
  - Bottom-center: timestamp
  - Empty state: "Assign Camera" placeholder
"""

from __future__ import annotations

import math
import time
from collections.abc import Callable, Sequence
from typing import TYPE_CHECKING

from PySide6.QtCore import QEvent, QPoint, QPointF, QRect, QRectF, QSize, Qt, QTimer, Signal
from PySide6.QtGui import (
    QColor,
    QContextMenuEvent,
    QDragEnterEvent,
    QDragLeaveEvent,
    QDragMoveEvent,
    QDropEvent,
    QFont,
    QFontMetrics,
    QHelpEvent,
    QImage,
    QMouseEvent,
    QPainter,
    QPainterPath,
    QPaintEvent,
    QPen,
    QPixmap,
    QPolygon,
    QResizeEvent,
    QWheelEvent,
)
from PySide6.QtWidgets import QApplication, QMenu, QToolTip, QWidget

from neurowatch.models.analytics import Drawing, DrawingHistory, TileInfo
from neurowatch.models.camera import CameraConfig
from neurowatch.models.camera_move import FIND_ACTION_TEXT, can_find
from neurowatch.models.smart_tile import SmartTile
from neurowatch.theme import mono_font, themed_menu, ui_font
from neurowatch.utils import recorder_time
from neurowatch.widgets.analytics_paint import backup_marker_pixmap, marker_pixmap, paint_drawings
from neurowatch.widgets.figures_legend import FiguresLegend
from neurowatch.widgets.native_viewer_surface import NativeViewerSurface

if TYPE_CHECKING:
    from neurowatch.widgets.gpu_video_surface import GpuVideoSurface

_FONTS: dict[str, QFont] = {}


def _overlay_fonts() -> dict[str, QFont]:
    """Tile overlay fonts, created once (a QGuiApplication must exist)."""
    if not _FONTS:
        _FONTS.update(
            name=ui_font(8, QFont.Weight.DemiBold),
            dot=ui_font(10, QFont.Weight.Bold),
            badge=ui_font(7, QFont.Weight.Bold),
            info=mono_font(8),
        )
    return _FONTS


# Colours
_BG = QColor(18, 18, 28)
_NAME_BG = QColor(20, 60, 24)  # dark green label bg
_NAME_TEXT = QColor(240, 250, 240)
_LIVE_BG = QColor(22, 163, 74)  # bright green badge
_SMART_BG = QColor(109, 74, 214)  # violet: a smart stream, not a camera
_LIVE_TEXT = QColor(255, 255, 255)
_OFFLINE_BG = QColor(20, 20, 30, 180)  # semi-transparent dark overlay
_OFFLINE_TEXT = QColor(234, 88, 12)  # orange
_OFFLINE_BADGE_BG = QColor(180, 50, 10)
_TS_BG = QColor(0, 0, 0, 140)
_TS_TEXT = QColor(220, 220, 230)
_EMPTY_TEXT = QColor(150, 150, 175)  # >= 4.5:1 on _BG
#: Over the still of a slow plugin's tile, the longest that fits.
_WAITING_NOTES = ("Waiting for the plugin's first picture", "Waiting for the plugin", "Waiting…")
_ASSIGN_TEXT = QColor(115, 115, 140)  # >= 3:1 on _BG
_GRID_LINE = QColor(28, 28, 44)
_BORDER = QColor(22, 22, 36)  # very subtle, barely visible
_ZOOM_TEXT = QColor(200, 200, 100)

_ZOOM_MIN = 1.0
_ZOOM_MAX = 8.0
_ZOOM_STEP = 0.25

_FALLBACK_HINT = "Scroll to zoom · middle-drag to pan · double-click for single view"
_NATIVE_HINT = "Double-click for single view"
_SMART_HINT = "SMARTV: double-click to open it; a camera with motion or a detection is enlarged"
_SMART_PLAY_HINT = "Right-click and choose Play to watch it in this tile"
#: With more cameras than this, playing one is said to be work.
_SMART_MANY = 16
_LAYOUT_HINT = "Drag to move · drag the corner to resize"

CAMERA_MIME_PREFIX = "neurowatch/cam_id:"

# Resize grip in a tile's bottom-right corner (hit area, logical px).
_GRIP_SIZE = 18
_GRIP = QColor(226, 232, 240, 200)
_GRIP_SHADOW = QColor(0, 0, 0, 150)

# Recording indicator colours
_MOTION_BG = QColor(234, 88, 12, 235)  # #ea580c — motion going on
_MOTION_TEXT = QColor(255, 247, 237)
#: Between the names in the activity badge ("MOTION · CAR").
_ACTIVITY_JOIN = " · "
#: The camera name's width (px) kept before the activity badge gets room for
#: its words, and before it gets room even for its glyph.
_NAME_KEPT = 90
_NAME_KEPT_ALWAYS = 40
_REC_DOT_RED = QColor(239, 68, 68)  # #ef4444 — recording
_REC_DOT_AMBER = QColor(245, 158, 11)  # #f59e0b — scheduled

#: A plugin button while it is on: the violet of the plugin's marker.
_PLUGIN_BUTTON_ON = QColor(109, 40, 217, 235)
_DRAWINGS_TIP = {
    True: "Plugin drawings are on for this camera. Click to hide them and play plain live video.",
    False: "Plugin drawings are off for this camera. Click to show them.",
}
_COUNTS_TIP = {
    True: "Plugin counts are on for this camera. Click to hide them.",
    False: "Plugin counts are off for this camera. Click to show them.",
}
_TOP_MARGIN = 4
_TOP_HEIGHT = 24
_TOP_GAP = 4


#: The camera's audio as a tile shows it (``CellWidget.set_audio``).
AUDIO_NONE, AUDIO_AVAILABLE, AUDIO_ON = "none", "available", "on"


def activity_badge_text(names: Sequence[str], room: int | None, width: Callable[[str], int]) -> str:
    """The activity badge's words: every name ("MOTION · CAR · PERSON"), else
    the first ones and how many more ("MOTION +2"), within ``room`` pixels
    (``None``: no limit) as ``width`` measures; "" when not even one fits."""
    upper = [name.upper() for name in names]
    for count in range(len(upper), 0, -1):
        text = _ACTIVITY_JOIN.join(upper[:count])
        if count < len(upper):
            text += f" +{len(upper) - count}"
        if room is None or width(text) <= room:
            return text
    return ""


def _steady_width(info: str, metrics: QFontMetrics) -> int:
    """The bottom strip's text width with every digit at its widest and room
    for a two-digit rate, so a changing clock or rate never moves the strip."""
    head, separator, rate = info.rpartition("|")
    if separator and rate.endswith(" fps") and len(rate) < len("  00.0 fps"):
        info = f"{head}|  00.0 fps"
    widest = max("0123456789", key=metrics.horizontalAdvance)
    return metrics.horizontalAdvance("".join(widest if c.isdigit() else c for c in info))


def _wall_clock_text() -> str:
    """Now on the recorder's clock (its time zone), for a live tile."""
    return recorder_time.format_ms(time.time() * 1000, "%H:%M:%S", "--:--:--")


class CellStatus:
    OFFLINE = "offline"
    CONNECTING = "connecting"
    STREAMING = "streaming"
    ERROR = "error"
    RECONNECTING = "reconnecting"
    # The camera refused the username or password: retrying cannot help.
    UNAUTHORIZED = "unauthorized"
    # An rtsps:// camera presented another certificate than the one trusted
    # first: refused until the change is accepted in its settings.
    CERTIFICATE_CHANGED = "certificate_changed"
    NO_SUB = "no_sub"  # grid view but camera has no sub stream configured


class CellWidget(QWidget):
    gpu_failed = Signal()
    expand_requested = Signal(str)  # cam_id (double-click)
    single_click_requested = Signal(str)  # cam_id (single left-click)
    # A smart stream's tile, never a camera's signals: its tile id.
    smart_expand_requested = Signal(str)
    smart_clicked = Signal(str)
    smart_open_requested = Signal(str)
    smart_play_requested = Signal(str, bool)
    add_camera_requested = Signal()
    camera_drop_requested = Signal(str)
    ptz_requested = Signal(str)
    picture_health_requested = Signal(str)  # cam_id: its picture health window
    bookmark_requested = Signal(str)  # cam_id: mark this moment
    talk_requested = Signal(str)  # cam_id: talk through its speaker
    edit_requested = Signal(str)  # cam_id
    remove_requested = Signal(str)  # cam_id
    find_requested = Signal(str)  # cam_id: search the network for it (offline)
    stream_requested = Signal(str, object)  # cam_id, stream id or None for Auto
    # The speaker (or its menu item) was clicked: hear this camera, or stop.
    audio_toggle_requested = Signal(str)  # cam_id
    # The plugin buttons (or their menu items): this camera's drawings or counts.
    plugin_drawings_toggle_requested = Signal(str)  # cam_id
    plugin_counts_toggle_requested = Signal(str)  # cam_id
    motion_acknowledge_requested = Signal(str)  # cam_id
    # Wall layout editing. Positions are global so the wall can follow a
    # drag that leaves this tile (the tile keeps the mouse grab meanwhile).
    move_drag_started = Signal(str, QPoint)  # cam_id, global pos
    resize_drag_started = Signal(str, QPoint)  # cam_id, global pos
    layout_drag_moved = Signal(QPoint)  # global pos
    layout_drag_finished = Signal(QPoint)  # global pos
    tile_size_requested = Signal(str, int, int)  # cam_id, row_span, col_span
    # "Move to ▸ <window>": (cam_id, the target's key from set_move_targets).
    move_to_requested = Signal(str, str)
    # A camera dragged from the sidebar hovers over / leaves this tile.
    external_drag_moved = Signal(str, QPoint)  # cam_id, global pos
    external_drag_left = Signal()

    def __init__(self, parent: QWidget | None = None) -> None:
        super().__init__(parent)
        self._refreshing = False
        self._camera: CameraConfig | None = None
        # A smart stream in place of a camera: one of the two is None.
        self._smart: SmartTile | None = None
        self._pixmap: QPixmap | None = None
        self._gpu_surface: GpuVideoSurface | None = None
        self._gpu_disabled = False
        self._zoom: float = 1.0
        self._pan: QPoint = QPoint(0, 0)
        self._pan_origin: QPoint = QPoint(0, 0)
        self._pan_start: QPoint = QPoint(0, 0)
        self._zoom_reset_rect: QRect = QRect()
        self._status: str = CellStatus.OFFLINE
        self._encoding: str = "--"
        self._fps: float | None = None
        self._aspect: str = "free"  # "free" | "16:9" | "4:3"
        self._recording_state: str = "idle"  # "idle" | "recording" | "scheduled"
        # What is going on at the camera now ("Motion", "Car"): the badge.
        self._motion: tuple[str, ...] = ()
        self._motion_pending = False
        self._motion_alert_click_rect = QRect()
        self._motion_alert_click_at = -1.0
        self._mode: str = "live"  # "live" | "playback"
        self._info_shown = True  # the live bottom strip: clock, codec, rate
        self._name_shown = True
        # Stream picked for this view from the context menu; None = Auto.
        self._stream_choice: str | None = None
        # slot -> (what it shows, rendered strip); see _cached_strip().
        self._overlay_cache: dict[str, tuple[tuple[object, ...], QPixmap]] = {}
        self._top_layout_cache: tuple[tuple[object, ...], dict[str, QRect]] | None = None
        self._overlay_ts_ms: int | None = None
        # Optional native VideoOverlay surface — populated by VideoWallWidget
        # when the backend's native viewer runtime is available.  When set,
        # this widget skips its own pixmap-based frame draw (the sub-widget
        # renders the frame natively) but continues to draw overlays.
        self._native_surface: NativeViewerSurface | None = None
        # Layout editing (set by the wall): off in solo view and playback.
        self._layout_editable = False
        self._tile_span: tuple[int, int] = (1, 1)
        self._grid_size: tuple[int, int] = (1, 1)
        # "move" (armed, starts past the drag distance), "moving" or "resizing".
        self._gesture: str | None = None
        self._press_pos = QPoint()
        self._hover_grip = False
        # What an empty slot invites the user to do.
        self._empty_hint = "Click to Add Camera"
        # Other windows this tile can go to: (key, label).
        self._move_targets: list[tuple[str, str]] = []
        self.setMinimumSize(120, 68)
        #: Asked at a double-click: True when its first click already did all
        #: (the wall closed the large tile this one lay under).
        self.second_click: Callable[[], bool] = lambda: False
        self.setStyleSheet("background-color: #12121c;")
        self.setAcceptDrops(True)
        self.setMouseTracking(True)  # corner-grip hover
        # The camera's audio: "none", "available" (muted) or "on" (heard).
        self._audio = AUDIO_NONE
        self._audio_rect = QRect()
        # Analytics plugins: the marker's tooltip line (None: no marker),
        # whether one runs, and their drawings over the picture.
        self._analytics: str | None = None
        self._analytics_running = False
        # Cloud Backup: the symbol's state ("ok", "starting", "failing"; None:
        # no plan, no symbol) and its tooltip line.
        self._backup: str | None = None
        self._backup_text = ""
        self._drawings: list[Drawing] = []
        self._drawings_paused = False
        self._drawing_history = DrawingHistory()
        # Repaints when the soonest drawing runs out: a drawing must leave the
        # picture on time even when no new frame comes to repaint it (a paused
        # or stalled stream, a GPU tile that only repaints on frames).
        self._drawings_expiry = QTimer(self)
        self._drawings_expiry.setSingleShot(True)
        self._drawings_expiry.timeout.connect(self._drop_expired_drawings)
        self._frame_identity = (0, 0, 0)
        # The picture's size, for drawing on GPU and pixmap frames alike.
        self._frame_size: tuple[int, int] = (0, 0)
        # Counts and key of a camera a plugin analyses, over its picture;
        # made when first needed, as most tiles never show one.
        self._plugin_info: FiguresLegend | None = None
        # Opening on a camera a plugin draws on: no picture yet, on purpose.
        self._waiting_for_analysis = False
        # The plugin buttons: on or off, or None without that button.
        self._plugin_drawings: bool | None = None
        self._plugin_counts: bool | None = None

    def set_mode(self, mode: str) -> None:
        """Set display mode: 'live' (default) or 'playback' (changes badge label/color)."""
        self._mode = mode
        self.update()

    # ------------------------------------------------------------------
    # Public API
    # ------------------------------------------------------------------

    @property
    def zoom_supported(self) -> bool:
        """Zoom/pan only exists where this widget paints the video itself.

        A native overlay draws its own pixels, which a Qt-side transform
        cannot follow, so zoom is never offered in that mode.
        """
        return self._native_surface is None

    def set_camera(self, cam: CameraConfig | None) -> None:
        if cam is not None and self._camera is not None and cam.id == self._camera.id:
            # Same camera (e.g. an unrelated wall refresh): keep its last
            # frame and zoom instead of flashing the placeholder.
            self._camera = cam
            self.update()
            return
        # Keep the GL surface for the next camera: recreating it on every
        # page change flashes the tile black while the new context starts.
        # Hidden, it no longer shows the previous camera's picture.
        self._hide_gpu_surface()
        self._camera = cam
        self._smart = None
        self._stream_choice = None
        self._end_gesture()
        self._refresh_tooltip()
        self._pixmap = None
        self._zoom = 1.0
        self._pan = QPoint(0, 0)
        self._status = CellStatus.OFFLINE if cam is None else CellStatus.CONNECTING
        self._encoding = "--"
        self._fps = None
        self._overlay_ts_ms = None
        self._audio = AUDIO_NONE
        self._motion = ()
        self._motion_pending = False
        self._motion_alert_click_rect = QRect()
        self._analytics = None
        self._analytics_running = False
        self._backup = None
        self._backup_text = ""
        self._drawings = []
        self._drawing_history.clear()
        self._drawings_expiry.stop()
        self._frame_identity = (0, 0, 0)
        self._frame_size = (0, 0)
        self.set_plugin_info(TileInfo())
        self._waiting_for_analysis = False
        self._refresh_tooltip()
        self.update()

    def set_smart(self, tile: SmartTile) -> None:
        """Show a smart stream. The tile then has no camera, so what belongs
        to one (sound, PTZ, streams, recording, plugins) is not there. It has
        a picture while it is played, here or by somebody else; else its card.
        One played here keeps its last picture while the next is on its way."""
        if self._smart is None or self._smart.tile_id != tile.tile_id:
            self.set_camera(None)
            self._status = CellStatus.CONNECTING
        if not (tile.playing or tile.play):
            self._hide_gpu_surface()
            self._pixmap = None
            self._status = CellStatus.CONNECTING
        self._smart = tile
        self._refresh_tooltip()
        self.update()

    @property
    def camera(self) -> CameraConfig | None:
        return self._camera

    @property
    def smart(self) -> SmartTile | None:
        return self._smart

    @property
    def tile_id(self) -> str | None:
        """What the wall's layout knows this tile by: its camera's id or its
        smart stream's tile id. Only for moving and sizing tiles."""
        if self._camera is not None:
            return self._camera.id
        return self._smart.tile_id if self._smart is not None else None

    def set_waiting_for_analysis(self, waiting: bool) -> None:
        """Says so while the tile's first analysed picture is on its way: on an
        empty tile, or on the still a slow plugin's tile shows meanwhile."""
        if waiting != self._waiting_for_analysis:
            self._waiting_for_analysis = waiting
            self._repaint_picture()

    def set_plugin_info(self, info: TileInfo) -> None:
        """What the plugins analysing this camera show on this tile."""
        if (info.drawings, info.counts) != (self._plugin_drawings, self._plugin_counts):
            self._plugin_drawings, self._plugin_counts = info.drawings, info.counts
            self.update()
            if self._gpu_surface is not None and self._gpu_surface.isVisible():
                self._gpu_surface.update()
        if self._plugin_info is None:
            if not info.figures and not info.markings:
                return
            self._plugin_info = FiguresLegend(self, floating=True)
        self._plugin_info.set_figures(info.figures)
        self._plugin_info.set_markings(info.markings)
        self._place_plugin_info()

    def _place_plugin_info(self) -> None:
        if self._plugin_info is not None:
            picture = self._frame_rect(*self._frame_size) if self._frame_size[0] else self.rect()
            self._plugin_info.place_in(picture.intersected(self.rect()))

    def set_analytics(self, text: str | None, running: bool = False) -> None:
        """Show the analytics marker beside the camera's name: ``text`` says
        which plugins analyse it (tooltip); None hides it."""
        if (text, running) == (self._analytics, self._analytics_running):
            return
        self._analytics = text
        self._analytics_running = running
        self._refresh_tooltip()
        self.update()

    @property
    def analytics(self) -> str | None:
        return self._analytics

    def set_backup(self, state: str | None, text: str = "") -> None:
        """Show the Cloud Backup symbol after the name (and any analytics
        marker): green ``ok``, grey ``starting``, red ``failing``; None hides it."""
        if (state, text) == (self._backup, self._backup_text):
            return
        self._backup = state
        self._backup_text = text
        self._refresh_tooltip()
        self.update()

    @property
    def backup(self) -> str | None:
        return self._backup

    def set_drawings_paused(self, paused: bool) -> None:
        """Paint no drawings for now: the picture is newer than any result's."""
        if paused != self._drawings_paused:
            self._drawings_paused = paused
            self._repaint_picture()

    def set_drawings(self, drawings: list[Drawing]) -> None:
        """What analytics plugins draw over this camera's picture now."""
        if not drawings and not self._drawings:
            return
        self._drawings = list(drawings)
        self._drawing_history.update(self._drawings)
        self._expire_drawings_later()
        self._repaint_picture()

    def _expire_drawings_later(self) -> None:
        now = time.monotonic()
        # A recorded drawing never expires by the clock (``until`` is infinite):
        # Playback takes it off as its own time passes.
        pending = [until for until in self._drawing_history.until() if now < until < math.inf]
        if not pending:
            self._drawings_expiry.stop()
            return
        # A few milliseconds late, so the paint finds the drawing expired; at
        # most a minute ahead (QTimer takes 32-bit milliseconds), then again.
        delay = round((min(pending) - now) * 1000) + 15
        self._drawings_expiry.start(max(1, min(delay, 60_000)))

    def _drop_expired_drawings(self) -> None:
        now = time.monotonic()
        self._drawing_history.prune(now)
        live = [d for d in self._drawings if d.until > now]
        if len(live) != len(self._drawings):
            self._drawings = live
        # An older drawing kept for a picture still on its way may lapse too.
        self._repaint_picture()
        self._expire_drawings_later()

    def _repaint_picture(self) -> None:
        """Repaint the tile and, on a GPU tile, the surface that draws the
        drawings over the picture (it otherwise repaints only on a frame)."""
        self.update()
        if self._gpu_surface is not None and self._gpu_surface.isVisible():
            self._gpu_surface.update()

    @property
    def drawings(self) -> list[Drawing]:
        return self._drawings

    def set_motion(self, names: Sequence[str] | bool) -> None:
        """Show what is going on at the camera ("Motion", "Car", "Person")
        in the activity badge beside its name, one name after another; empty:
        no badge. ``True`` is plain motion."""
        if isinstance(names, bool):
            names = ("Motion",) if names else ()
        shown = tuple(dict.fromkeys(name for name in names if name))
        if shown != self._motion:
            self._motion = shown
            self._refresh_tooltip()
            self.update()

    @property
    def motion_active(self) -> bool:
        return bool(self._motion)

    @property
    def activity_names(self) -> tuple[str, ...]:
        """The names the activity badge shows (all of them, fitted or not)."""
        return self._motion

    def set_motion_pending(self, pending: bool) -> None:
        """Keep a separate motion alert visible until the user clears it."""
        if pending != self._motion_pending:
            self._motion_pending = pending
            self._refresh_tooltip()
            self.update()

    @property
    def motion_pending(self) -> bool:
        return self._motion_pending

    def motion_alert_rect(self) -> QRect:
        """The alert stays in the top strip, also over native/GPU video."""
        if not self._motion_pending or self._camera is None:
            return QRect()
        return self._top_control_rects().get("motion", QRect())

    def _top_control_rects(self) -> dict[str, QRect]:
        """One common height and center line for the tile's overlay buttons."""
        key = (
            self.width(),
            self._audio,
            self._motion_pending,
            self._plugin_drawings is not None,
            self._plugin_counts is not None,
            self.zoom_supported,
            self._zoom,
            self.devicePixelRatioF(),
        )
        if self._top_layout_cache is not None and self._top_layout_cache[0] == key:
            return self._top_layout_cache[1]
        controls: list[tuple[str, int]] = []
        if self._audio != AUDIO_NONE:
            controls.append(("audio", _TOP_HEIGHT))
        if self._motion_pending:
            controls.append(("motion", _TOP_HEIGHT))
        if self._plugin_counts is not None:
            controls.append(("counts", _TOP_HEIGHT))
        if self._plugin_drawings is not None:
            controls.append(("drawings", _TOP_HEIGHT))
        if self.zoom_supported and self._zoom > 1.0:
            text = f"{self._zoom:.1f}× ↺"
            available = self.width() - 2 * _TOP_MARGIN - _TOP_HEIGHT
            available -= sum(width + _TOP_GAP for _, width in controls)
            controls.append(
                (
                    "zoom",
                    max(
                        _TOP_HEIGHT,
                        min(
                            available,
                            QFontMetrics(_overlay_fonts()["info"]).horizontalAdvance(text) + 12,
                        ),
                    ),
                )
            )
        right = self.width() - _TOP_MARGIN
        rects: dict[str, QRect] = {}
        for name, width in controls:
            rects[name] = QRect(right - width, _TOP_MARGIN, width, _TOP_HEIGHT)
            right -= width + _TOP_GAP
        self._top_layout_cache = (key, rects)
        return rects

    def set_audio(self, state: str) -> None:
        """Show the speaker: ``AUDIO_NONE`` (camera without audio, no
        speaker), ``AUDIO_AVAILABLE`` (muted) or ``AUDIO_ON`` (heard)."""
        if state not in (AUDIO_NONE, AUDIO_AVAILABLE, AUDIO_ON) or state == self._audio:
            return
        self._audio = state
        self._refresh_tooltip()
        self.update()

    @property
    def audio_state(self) -> str:
        return self._audio

    def set_frame_identity(self, seq: int, capture_us: int, observed_us: int = 0) -> None:
        """Identity delivered in the same reader message as this picture."""
        self._frame_identity = (seq, capture_us, observed_us)

    def update_frame(self, data: bytes, width: int, height: int, pixel_format: str = "rgb") -> None:
        """Upload a paced frame to GPU YUV textures or the RGB pixmap fallback."""
        if not data or width == 0 or height == 0:
            return
        if (width, height) != self._frame_size:
            self._frame_size = (width, height)
            self._place_plugin_info()
        if pixel_format.startswith("nv12:"):
            if self._gpu_disabled:
                return
            try:
                from neurowatch.widgets.gpu_video_surface import GpuVideoSurface

                if self._gpu_surface is None:
                    self._gpu_surface = GpuVideoSurface(
                        self, self._frame_rect, self._paint_gpu_overlays
                    )
                    self._gpu_surface.failed.connect(self._on_gpu_failed)
                    self._gpu_surface.setGeometry(self.rect())
                self._gpu_surface.set_frame(data, width, height, int(pixel_format.split(":")[1]))
                self._status = CellStatus.STREAMING
                if self._gpu_surface.isHidden():
                    self._gpu_surface.show()
                    self._gpu_surface.raise_()
                    if self._plugin_info is not None:
                        self._plugin_info.raise_()  # over the picture
                self.update()
            except Exception:
                self._on_gpu_failed()
            return
        self._hide_gpu_surface()
        try:
            if pixel_format == "gray8":
                img = QImage(data, width, height, width, QImage.Format.Format_Grayscale8)
            else:
                # RGB24 from GStreamer: [R][G][B] per pixel.
                # GStreamer "RGB" format matches Qt Format_RGB888 byte-for-byte.
                # stride = width * 3 bytes/pixel.
                img = QImage(data, width, height, width * 3, QImage.Format.Format_RGB888)
            self._pixmap = QPixmap.fromImage(img)
        except Exception:
            self._pixmap = None
        self._status = CellStatus.STREAMING
        self.update()

    def update(self, *args) -> None:
        surface = getattr(self, "_gpu_surface", None)
        if surface is not None and surface.isVisible():
            surface.update()
        else:
            super().update(*args)

    def needs_surface(self, pixel_format: str) -> bool:
        """Its next picture has to make a GPU surface first (slow)."""
        return pixel_format.startswith("nv12:") and self._gpu_surface is None

    def hold_surface(self, size: QSize | None = None) -> bool:
        """While the tile moves, its picture keeps one buffer, made for
        ``size`` (``GpuVideoSurface.hold``). False: it has none to keep."""
        return self._gpu_surface is not None and self._gpu_surface.hold(size)

    def settle_surface(self) -> bool:
        """The tile has its size: so has its picture. Whether that was work."""
        return self._gpu_surface is not None and self._gpu_surface.settle()

    def _hide_gpu_surface(self) -> None:
        if self._gpu_surface is not None:
            self._gpu_surface.hide()

    def release_gpu_surface(self) -> None:
        if self._gpu_surface is not None:
            surface, self._gpu_surface = self._gpu_surface, None
            surface.hide()
            surface.cleanup()
            surface.deleteLater()

    def _on_gpu_failed(self) -> None:
        self._gpu_disabled = True
        self.release_gpu_surface()
        self.gpu_failed.emit()
        self.update()

    def _paint_gpu_overlays(self, painter: QPainter) -> None:
        self._paint_contents(painter, gpu=True)

    def set_status(self, status: str) -> None:
        self._status = status
        self.update()

    def set_stream_info(self, encoding: str | None = None, fps: float | None = None) -> None:
        if encoding:
            self._encoding = encoding
        if fps is not None:
            self._fps = fps

    def set_info_shown(self, shown: bool) -> None:
        """``ui.show_tile_info``: the clock, codec and rate strip of a live
        tile. A playback tile always shows it: its clock is the recording's."""
        if shown != self._info_shown:
            self._info_shown = shown
            self.update()

    def set_name_shown(self, shown: bool) -> None:
        """Whether the label says the camera's name (a SMARTV opened large can
        hide it). The recording dot and the badges stay."""
        if shown != self._name_shown:
            self._name_shown = shown
            self.update()

    def set_aspect(self, mode: str) -> None:
        """Set aspect ratio lock: 'free', '16:9', or '4:3'."""
        self._aspect = mode
        self.update()

    def set_recording(self, state: str) -> None:
        """Update recording indicator. state: 'idle' | 'recording' | 'scheduled'."""
        if self._recording_state != state:
            self._recording_state = state
            self.update()

    def set_layout_state(
        self, editable: bool, span: tuple[int, int], grid: tuple[int, int]
    ) -> None:
        """Whether this tile can be moved/resized, its size and the grid's."""
        changed = (editable, span, grid) != (
            self._layout_editable,
            self._tile_span,
            self._grid_size,
        )
        self._layout_editable = editable
        self._tile_span = span
        self._grid_size = grid
        if not editable:
            self._end_gesture()
        if changed:
            self._refresh_tooltip()
            self.update()

    def set_empty_hint(self, hint: str) -> None:
        """Second line shown on an empty slot."""
        if hint != self._empty_hint:
            self._empty_hint = hint
            self.update()

    def set_move_targets(self, targets: list[tuple[str, str]]) -> None:
        """Windows offered under "Move to" in this tile's menu."""
        self._move_targets = list(targets)

    def cancel_layout_gesture(self) -> None:
        """The wall took the drag elsewhere (out of the window): this tile
        no longer follows the mouse."""
        self._end_gesture()

    @property
    def layout_editable(self) -> bool:
        return self._layout_editable and self.tile_id is not None

    def grip_rect(self) -> QRect:
        """Hit area of the corner resize grip (bottom-right)."""
        rect = self.rect()
        return QRect(
            rect.right() - _GRIP_SIZE + 1, rect.bottom() - _GRIP_SIZE + 1, _GRIP_SIZE, _GRIP_SIZE
        )

    def _can_resize(self) -> bool:
        rows, cols = self._grid_size
        return self.layout_editable and rows * cols > 1

    def _end_gesture(self) -> None:
        if self._gesture is not None:
            self._gesture = None
            self.unsetCursor()

    def attach_native_surface(self, surface: NativeViewerSurface) -> None:
        """Install a native VideoOverlay surface as a child of this cell.

        The surface is placed to cover the video area (a strip is reserved
        at the top for the name/badge overlay so the two do not overlap on
        X11, where native subwindows composite above Qt-painted content).
        """
        if self._native_surface is surface:
            return
        self.detach_native_surface()
        self.release_gpu_surface()
        surface.setParent(self)
        self._native_surface = surface
        self._zoom = _ZOOM_MIN
        self._pan = QPoint(0, 0)
        self._zoom_reset_rect = QRect()
        self._refresh_tooltip()
        self._layout_native_surface()
        surface.show()
        self.update()

    def detach_native_surface(self) -> None:
        surface = self._native_surface
        if surface is None:
            return
        self._native_surface = None
        surface.release()
        surface.hide()
        surface.setParent(None)
        surface.deleteLater()
        self._refresh_tooltip()
        self.update()

    def _refresh_tooltip(self) -> None:
        if self._smart is not None:
            from neurowatch.ipc.auth import may

            hint = f"{_SMART_HINT}\n{_FALLBACK_HINT}"
            if not self._smart.play and may("operator"):
                hint = f"{_SMART_PLAY_HINT}\n{hint}"
            self.setToolTip(f"{hint}\n{_LAYOUT_HINT}" if self.layout_editable else hint)
            return
        if self._camera is None:
            self.setToolTip("")
            return
        hint = _FALLBACK_HINT if self.zoom_supported else _NATIVE_HINT
        if self.layout_editable:
            hint = f"{hint}\n{_LAYOUT_HINT}"
        if getattr(self, "_audio", AUDIO_NONE) != AUDIO_NONE:
            hint = f"{hint}\nSpeaker (top right): hear this camera"
        if getattr(self, "_motion", ()):
            hint = f"{hint}\nGoing on now: {', '.join(self._motion)}"
        if self._motion_pending:
            hint = f"{hint}\nOrange alert (top right): click to acknowledge what was detected"
        if getattr(self, "_analytics", None):
            hint = f"{hint}\n{self._analytics}"
        if getattr(self, "_backup", None):
            hint = f"{hint}\n{self._backup_text}"
        self.setToolTip(hint)

    def _layout_native_surface(self) -> None:
        if self._native_surface is None:
            return
        rect = self.rect()
        # Reserve a slim top strip (badge/name) and a bottom strip
        # (timestamp/info) so Qt-painted overlays remain visible.
        top_reserved = _TOP_MARGIN * 2 + _TOP_HEIGHT
        bottom_reserved = 22
        avail_h = max(1, rect.height() - top_reserved - bottom_reserved)
        self._native_surface.setGeometry(
            rect.left(), rect.top() + top_reserved, rect.width(), avail_h
        )

    def set_overlay_timestamp(self, ts_ms: int | None) -> None:
        if self._overlay_ts_ms == ts_ms:
            return
        self._overlay_ts_ms = ts_ms
        self.update()

    # ------------------------------------------------------------------
    # Qt events
    # ------------------------------------------------------------------

    def paintEvent(self, _event: QPaintEvent) -> None:
        if self._gpu_surface is not None and self._gpu_surface.isVisible():
            return
        painter = QPainter(self)
        self._paint_contents(painter)
        painter.end()

    def _draw_waiting_note(self, painter: QPainter, rect: QRect) -> None:
        """Over a still: this is not live video that stopped."""
        painter.setFont(ui_font(9))
        metrics = painter.fontMetrics()
        room = rect.width() - 24
        text = next(
            (t for t in _WAITING_NOTES if metrics.horizontalAdvance(t) <= room), _WAITING_NOTES[-1]
        )
        pill = QRect(0, 0, metrics.horizontalAdvance(text) + 20, metrics.height() + 10)
        pill.moveCenter(rect.center())
        painter.setPen(Qt.PenStyle.NoPen)
        painter.setBrush(QColor(0, 0, 0, 170))
        painter.drawRoundedRect(pill, 6, 6)
        painter.setPen(QColor(235, 238, 245))
        painter.drawText(pill, Qt.AlignmentFlag.AlignCenter, text)

    def _paint_contents(self, painter: QPainter, gpu: bool = False) -> None:
        # Smooth scaling on every frame is expensive on dense walls.
        painter.setRenderHint(QPainter.RenderHint.SmoothPixmapTransform, self._zoom > 1.0)
        rect = self.rect()

        # GPU video has already cleared and drawn the background.
        if not gpu:
            painter.fillRect(rect, _BG)

        if self.tile_id is None:
            self._draw_empty(painter, rect)
        elif self.shows_card and not gpu:
            self._draw_smart_card(painter, rect)
        else:
            if gpu:
                pass
            elif self._native_surface is not None:
                # The native subwindow draws the video content itself.  Fill
                # the reserved overlay strips so they don't flash the grid
                # placeholder while native rendering is warming up.
                painter.fillRect(rect, _BG)
            elif self._pixmap and not self._pixmap.isNull():
                self._draw_frame(painter, rect)
            else:
                self._draw_grid_placeholder(painter, rect)
                if self._waiting_for_analysis:
                    painter.setPen(_EMPTY_TEXT)
                    painter.setFont(ui_font(10))
                    painter.drawText(rect, Qt.AlignmentFlag.AlignCenter, "Starting analysis…")
            # Over the picture, under the tile's own strips. A native overlay
            # draws its pixels itself, out of reach of Qt painting.
            if (
                self._drawings
                and not self._drawings_paused
                and self._native_surface is None
                and self._frame_size[0]
            ):
                paint_drawings(
                    painter,
                    self._frame_rect(*self._frame_size),
                    self._drawing_history.shown(self._frame_identity, time.monotonic()),
                    frame_identity=self._frame_identity,
                )

            if (
                self._waiting_for_analysis
                and self._status == CellStatus.STREAMING
                and (gpu or (self._pixmap and not self._pixmap.isNull()))
            ):
                self._draw_waiting_note(painter, rect)

            # Dim overlay for OFFLINE / RECONNECTING / NO_SUB states
            if self._status in (
                CellStatus.OFFLINE,
                CellStatus.ERROR,
                CellStatus.UNAUTHORIZED,
                CellStatus.CERTIFICATE_CHANGED,
            ):
                painter.fillRect(rect, QColor(0, 0, 0, 100))
                self._draw_offline_text(painter, rect)
            elif self._status == CellStatus.RECONNECTING:
                painter.fillRect(rect, QColor(0, 0, 0, 80))
                painter.setPen(QColor(250, 180, 30))
                painter.setFont(ui_font(11, QFont.Weight.Bold))
                painter.drawText(rect, Qt.AlignmentFlag.AlignCenter, "Reconnecting…")
            elif self._status == CellStatus.NO_SUB:
                painter.fillRect(rect, QColor(0, 0, 0, 140))
                painter.setPen(QColor(220, 110, 30))
                painter.setFont(ui_font(11, QFont.Weight.Bold))
                painter.drawText(
                    rect.adjusted(0, -14, 0, 0),
                    Qt.AlignmentFlag.AlignCenter,
                    "No Sub Stream",
                )
                painter.setPen(QColor(160, 80, 20))
                painter.setFont(ui_font(8))
                painter.drawText(
                    rect.adjusted(0, 14, 0, 0),
                    Qt.AlignmentFlag.AlignCenter,
                    "Double-click to view in full screen",
                )

            self._draw_name_label(painter, rect)
            self._draw_speaker(painter, rect)
            self._draw_plugin_buttons(painter)
            self._draw_motion_alert(painter)
            if self._info_shown or self._mode == "playback":
                self._draw_bottom_info(painter, rect)
            if self.zoom_supported and self._zoom > 1.0:
                self._zoom_reset_rect = self._draw_zoom_reset_btn(painter, rect)
            else:
                self._zoom_reset_rect = QRect()
            if self._can_resize() and (self._hover_grip or self._gesture == "resizing"):
                self._draw_resize_grip(painter)

        # Outer border
        painter.setPen(QColor(_BORDER))
        painter.setBrush(Qt.BrushStyle.NoBrush)
        painter.drawRect(rect.adjusted(0, 0, -1, -1))

    def resizeEvent(self, event: QResizeEvent) -> None:
        super().resizeEvent(event)
        self._layout_native_surface()
        if self._gpu_surface is not None:
            self._gpu_surface.setGeometry(self.rect())
        self._place_plugin_info()

    def wheelEvent(self, event: QWheelEvent) -> None:
        delta = event.angleDelta().y()
        if delta != 0 and self.zoom_supported:
            step = _ZOOM_STEP if delta > 0 else -_ZOOM_STEP
            self._zoom = max(_ZOOM_MIN, min(_ZOOM_MAX, self._zoom + step))
            if self._zoom == _ZOOM_MIN:
                self._pan = QPoint(0, 0)
            self.update()
            event.accept()
        else:
            super().wheelEvent(event)

    def mousePressEvent(self, event: QMouseEvent) -> None:
        if (
            event.button() == Qt.MouseButton.LeftButton
            and self._camera is not None
            and self.motion_alert_rect().contains(event.position().toPoint())
        ):
            self._motion_alert_click_rect = self.motion_alert_rect()
            self._motion_alert_click_at = time.monotonic()
            self.motion_acknowledge_requested.emit(self._camera.id)
            event.accept()
            return
        if (
            event.button() == Qt.MouseButton.LeftButton
            and self._camera is not None
            and self._audio != AUDIO_NONE
            and self._top_control_rects().get("audio", QRect()).contains(event.position().toPoint())
        ):
            self.audio_toggle_requested.emit(self._camera.id)
            event.accept()
            return
        if event.button() == Qt.MouseButton.LeftButton and self._press_plugin_button(
            event.position().toPoint()
        ):
            event.accept()
            return
        if event.button() == Qt.MouseButton.LeftButton:
            # Check zoom reset badge first
            if self._zoom > 1.0 and self._top_control_rects().get("zoom", QRect()).contains(
                event.position().toPoint()
            ):
                self._zoom = _ZOOM_MIN
                self._pan = QPoint(0, 0)
                self._zoom_reset_rect = QRect()
                self.update()
                event.accept()
                return
            tile_id = self.tile_id
            if (
                tile_id
                and self._can_resize()
                and self.grip_rect().contains(event.position().toPoint())
            ):
                # Resizing starts at once: the grip is an explicit handle.
                self._gesture = "resizing"
                self.setCursor(Qt.CursorShape.SizeFDiagCursor)
                self.resize_drag_started.emit(tile_id, event.globalPosition().toPoint())
                event.accept()
                return
            if tile_id:
                if self._camera is not None:
                    self.single_click_requested.emit(self._camera.id)
                else:
                    self.smart_clicked.emit(tile_id)
                if self.layout_editable:
                    # A move starts only past the drag distance, so clicks and
                    # double-clicks keep working.
                    self._gesture = "move"
                    self._press_pos = event.position().toPoint()
            else:
                self.add_camera_requested.emit()
                event.accept()
                return
        elif event.button() == Qt.MouseButton.MiddleButton and self.zoom_supported:
            self._pan_origin = event.position().toPoint()
            self._pan_start = QPoint(self._pan.x(), self._pan.y())
            event.accept()
            return
        super().mousePressEvent(event)

    def dragEnterEvent(self, event: QDragEnterEvent) -> None:
        text = event.mimeData().text()
        if text.startswith(CAMERA_MIME_PREFIX):
            event.acceptProposedAction()
            self._emit_external_hover(text, event.position().toPoint())
        else:
            super().dragEnterEvent(event)

    def dragMoveEvent(self, event: QDragMoveEvent) -> None:
        text = event.mimeData().text()
        if text.startswith(CAMERA_MIME_PREFIX):
            event.acceptProposedAction()
            self._emit_external_hover(text, event.position().toPoint())
        else:
            super().dragMoveEvent(event)

    def dragLeaveEvent(self, event: QDragLeaveEvent) -> None:
        self.external_drag_left.emit()
        super().dragLeaveEvent(event)

    def _emit_external_hover(self, text: str, pos: QPoint) -> None:
        cam_id = text.removeprefix(CAMERA_MIME_PREFIX)
        if cam_id:
            self.external_drag_moved.emit(cam_id, self.mapToGlobal(pos))

    def dropEvent(self, event: QDropEvent) -> None:
        text = event.mimeData().text()
        if text.startswith(CAMERA_MIME_PREFIX):
            cam_id = text.removeprefix(CAMERA_MIME_PREFIX)
            self.external_drag_left.emit()
            if cam_id:
                self.camera_drop_requested.emit(cam_id)
            event.acceptProposedAction()
            return
        super().dropEvent(event)

    def mouseMoveEvent(self, event: QMouseEvent) -> None:
        if (
            event.buttons() & Qt.MouseButton.MiddleButton
            and self.zoom_supported
            and self._zoom > 1.0
        ):
            delta = event.position().toPoint() - self._pan_origin
            self._pan = self._pan_start + delta
            self.update()
            event.accept()
            return
        if event.buttons() & Qt.MouseButton.LeftButton and self._gesture is not None:
            self._continue_gesture(event)
            event.accept()
            return
        if not event.buttons():
            self._update_grip_hover(event.position().toPoint())
        super().mouseMoveEvent(event)

    def _continue_gesture(self, event: QMouseEvent) -> None:
        global_pos = event.globalPosition().toPoint()
        if self._gesture == "move":
            moved = (event.position().toPoint() - self._press_pos).manhattanLength()
            tile_id = self.tile_id
            if moved < QApplication.startDragDistance() or tile_id is None:
                return
            self._gesture = "moving"
            self.setCursor(Qt.CursorShape.ClosedHandCursor)
            self.move_drag_started.emit(tile_id, global_pos)
        self.layout_drag_moved.emit(global_pos)

    def _update_grip_hover(self, pos: QPoint) -> None:
        hover = self._can_resize() and self.grip_rect().contains(pos)
        if hover == self._hover_grip:
            return
        self._hover_grip = hover
        if hover:
            self.setCursor(Qt.CursorShape.SizeFDiagCursor)
        else:
            self.unsetCursor()
        self.update()

    def leaveEvent(self, event: QEvent) -> None:
        if self._hover_grip and self._gesture is None:
            self._hover_grip = False
            self.unsetCursor()
            self.update()
        super().leaveEvent(event)

    def mouseReleaseEvent(self, event: QMouseEvent) -> None:
        if event.button() == Qt.MouseButton.MiddleButton:
            event.accept()
            return
        if event.button() == Qt.MouseButton.LeftButton and self._gesture is not None:
            dragging = self._gesture in ("moving", "resizing")
            self._end_gesture()
            self._update_grip_hover(event.position().toPoint())
            if dragging:
                self.layout_drag_finished.emit(event.globalPosition().toPoint())
                event.accept()
                return
        super().mouseReleaseEvent(event)

    def _press_plugin_button(self, pos: QPoint) -> bool:
        """A plugin button under ``pos``: switch it, and nothing else happens."""
        if self._camera is None:
            return False
        rects = self._top_control_rects()
        if rects.get("drawings", QRect()).contains(pos):
            self.plugin_drawings_toggle_requested.emit(self._camera.id)
            return True
        if rects.get("counts", QRect()).contains(pos):
            self.plugin_counts_toggle_requested.emit(self._camera.id)
            return True
        return False

    def event(self, event: QEvent) -> bool:
        if event.type() == QEvent.Type.ToolTip and isinstance(event, QHelpEvent):
            rects = self._top_control_rects()
            for name, text in (
                ("drawings", _DRAWINGS_TIP[bool(self._plugin_drawings)]),
                ("counts", _COUNTS_TIP[bool(self._plugin_counts)]),
            ):
                if rects.get(name, QRect()).contains(event.pos()):
                    QToolTip.showText(event.globalPos(), text, self, rects[name])
                    return True
        return super().event(event)

    def mouseDoubleClickEvent(self, event: QMouseEvent) -> None:
        if event.button() == Qt.MouseButton.LeftButton and self.second_click():
            event.accept()
            return
        if event.button() == Qt.MouseButton.LeftButton and self._press_plugin_button(
            event.position().toPoint()
        ):
            # The second click of two quick ones, not "open this tile".
            event.accept()
            return
        if self.motion_alert_rect().contains(event.position().toPoint()) or (
            time.monotonic() - self._motion_alert_click_at
            <= QApplication.doubleClickInterval() / 1000
            and self._motion_alert_click_rect.contains(event.position().toPoint())
        ):
            event.accept()
            return
        if self._smart is not None and event.button() == Qt.MouseButton.LeftButton:
            self.smart_expand_requested.emit(self._smart.tile_id)
            event.accept()
            return
        if self._camera and event.button() == Qt.MouseButton.LeftButton:
            self.expand_requested.emit(self._camera.id)
            event.accept()
            return
        super().mouseDoubleClickEvent(event)

    def contextMenuEvent(self, event: QContextMenuEvent) -> None:
        if self._smart is not None:
            menu = self._build_smart_menu(self._smart.tile_id)
        elif self._camera is not None:
            menu = self._build_context_menu()
        else:
            return
        menu.exec(event.globalPos())
        menu.deleteLater()
        event.accept()

    def _build_smart_menu(self, tile_id: str) -> QMenu:
        """A smart stream's own menu: nothing in it is for a camera."""
        from neurowatch.ipc.auth import may

        menu = themed_menu(self)
        if self._smart is not None and may("operator"):
            on, cameras = not self._smart.play, self._smart.cameras
            text = "Play" if on else "Stop"
            if on and cameras > _SMART_MANY:
                text = f"Play ({cameras} cameras: needs more CPU)"
            menu.addAction(text, lambda: self.smart_play_requested.emit(tile_id, on))
            menu.addSeparator()
        menu.addAction("SMARTV…", lambda: self.smart_open_requested.emit(tile_id))
        self._add_tile_size_menu(menu, tile_id)
        self._add_move_menu(menu, tile_id)
        self._add_picture_menu(menu)
        return menu

    def _build_context_menu(self) -> QMenu:
        assert self._camera is not None
        cam_id = self._camera.id
        menu = themed_menu(self)
        if self._audio != AUDIO_NONE:
            live = self._mode != "playback"
            if self._audio == AUDIO_ON:
                text = "Stop Listening" if live else "Mute Audio"
            else:
                text = "Listen" if live else "Play Audio"
            menu.addAction(text, lambda: self.audio_toggle_requested.emit(cam_id))
            menu.addSeparator()
        if self._plugin_drawings is not None:
            action = menu.addAction(
                "Show Plugin Drawings", lambda: self.plugin_drawings_toggle_requested.emit(cam_id)
            )
            action.setCheckable(True)
            action.setChecked(self._plugin_drawings)
        if self._plugin_counts is not None:
            action = menu.addAction(
                "Show Plugin Counts", lambda: self.plugin_counts_toggle_requested.emit(cam_id)
            )
            action.setCheckable(True)
            action.setChecked(self._plugin_counts)
        if self._plugin_drawings is not None or self._plugin_counts is not None:
            menu.addSeparator()
        from neurowatch.ipc.auth import may

        if may("admin"):
            menu.addAction("Edit Camera", lambda: self.edit_requested.emit(cam_id))
            menu.addAction("Remove Camera", lambda: self.remove_requested.emit(cam_id))
            if self._mode != "playback" and can_find(self._camera.url, self._status):
                menu.addAction(FIND_ACTION_TEXT, lambda: self.find_requested.emit(cam_id))
            menu.addSeparator()
        if self._mode != "playback":
            if may("operator"):
                # The dialog asks the camera what it can do (ptz.capabilities).
                menu.addAction("PTZ Controls…", lambda: self.ptz_requested.emit(cam_id))
            # Read-only for viewers; nothing is asked of the recorder until it opens.
            menu.addAction("Picture Health…", lambda: self.picture_health_requested.emit(cam_id))
            if may("operator"):
                menu.addAction("Add Bookmark…", lambda: self.bookmark_requested.emit(cam_id))
                menu.addAction("Talk…", lambda: self.talk_requested.emit(cam_id))
        self._add_stream_menu(menu, cam_id)
        self._add_tile_size_menu(menu, cam_id)
        self._add_move_menu(menu, cam_id)
        self._add_picture_menu(menu)
        return menu

    def _add_picture_menu(self, menu: QMenu) -> None:
        if not self.zoom_supported:
            # Aspect lock is also a Qt-side transform the overlay cannot follow.
            return
        reset = menu.addAction("Reset Zoom", self._reset_zoom)
        reset.setEnabled(self._zoom > 1.0)
        aspect_menu = menu.addMenu("Aspect Ratio")
        for mode, label in [("free", "Free"), ("16:9", "16:9"), ("4:3", "4:3")]:
            action = aspect_menu.addAction(label)
            action.setCheckable(True)
            action.setChecked(self._aspect == mode)
            action.triggered.connect(lambda _c, m=mode: self.set_aspect(m))

    def set_stream_choice(self, stream_id: str | None) -> None:
        """Mark which stream this view picked (None = Auto) for the menu."""
        self._stream_choice = stream_id

    def _add_stream_menu(self, menu: QMenu, cam_id: str) -> None:
        assert self._camera is not None
        options = self._camera.stream_options()
        if len(options) < 2:
            return
        stream_menu = menu.addMenu("Stream")
        choices: list[tuple[str | None, str]] = [(None, "Auto")]
        choices += [(option.id, option.label()) for option in options]
        for stream_id, label in choices:
            action = stream_menu.addAction(label)
            action.setCheckable(True)
            action.setChecked(self._stream_choice == stream_id)
            action.triggered.connect(
                lambda _c, sid=stream_id: self.stream_requested.emit(cam_id, sid)
            )

    def _add_tile_size_menu(self, menu: QMenu, cam_id: str) -> None:
        if not self._can_resize():
            return
        rows, cols = self._grid_size
        size_menu = menu.addMenu("Tile Size")
        # (row_span, col_span, label); sizes are shown as width × height.
        choices: list[tuple[int, int, str]] = [
            (n, n, f"{n} × {n}") for n in range(1, min(rows, cols) + 1) if n <= 4
        ]
        if cols >= 2:
            choices.append((1, 2, "2 × 1  (wide)"))
        if rows >= 2:
            choices.append((2, 1, "1 × 2  (tall)"))
        for rs, cs, label in choices:
            action = size_menu.addAction(label)
            action.setCheckable(True)
            action.setChecked(self._tile_span == (rs, cs))
            action.triggered.connect(
                lambda _c, r=rs, c=cs: self.tile_size_requested.emit(cam_id, r, c)
            )

    def _add_move_menu(self, menu: QMenu, cam_id: str) -> None:
        if not self._move_targets or self._mode == "playback":
            return
        move_menu = menu.addMenu("Move to")
        for key, label in self._move_targets:
            move_menu.addAction(label, lambda k=key: self.move_to_requested.emit(cam_id, k))

    def _reset_zoom(self) -> None:
        self._zoom = _ZOOM_MIN
        self._pan = QPoint(0, 0)
        self.update()

    # ------------------------------------------------------------------
    # Drawing helpers
    # ------------------------------------------------------------------

    def _draw_frame(self, painter: QPainter, rect: QRect) -> None:
        assert self._pixmap is not None
        painter.drawPixmap(
            self._frame_rect(self._pixmap.width(), self._pixmap.height()), self._pixmap
        )

    def _frame_rect(self, iw: int, ih: int) -> QRect:
        rect = self.rect()
        if not iw or not ih or rect.height() == 0:
            return QRect()
        if self._aspect == "free":
            scale = min(rect.width() / iw, rect.height() / ih) * self._zoom
            dw, dh = int(iw * scale), int(ih * scale)
        else:
            target = 16.0 / 9.0 if self._aspect == "16:9" else 4.0 / 3.0
            cell_ratio = rect.width() / rect.height()
            if cell_ratio >= target:
                # cell wider: pillarbox — fit height, shrink width
                dh = rect.height()
                dw = int(dh * target)
            else:
                # cell taller: letterbox — fit width, shrink height
                dw = rect.width()
                dh = int(dw / target)
            dw = int(dw * self._zoom)
            dh = int(dh * self._zoom)

        x = rect.x() + (rect.width() - dw) // 2 + self._pan.x()
        y = rect.y() + (rect.height() - dh) // 2 + self._pan.y()
        return QRect(x, y, dw, dh)

    def _draw_grid_placeholder(self, painter: QPainter, rect: QRect) -> None:
        painter.setPen(_GRID_LINE)
        step = 24
        for x in range(rect.left(), rect.right(), step):
            painter.drawLine(x, rect.top(), x, rect.bottom())
        for y in range(rect.top(), rect.bottom(), step):
            painter.drawLine(rect.left(), y, rect.right(), y)

    @property
    def shows_card(self) -> bool:
        """A SMARTV without a picture: the logo and its name."""
        if self._smart is None or (self._pixmap is not None and not self._pixmap.isNull()):
            return False
        return self._gpu_surface is None or self._gpu_surface.isHidden()

    def _draw_smart_card(self, painter: QPainter, rect: QRect) -> None:
        name = self._smart.name if self._smart is not None else ""
        dpr = self.devicePixelRatioF()

        def render() -> QPixmap:
            from neurowatch.theme import app_icon

            card = QPixmap(round(rect.width() * dpr), round(rect.height() * dpr))
            card.setDevicePixelRatio(dpr)
            card.fill(_BG)
            side = max(24, min(128, rect.height() * 2 // 5))
            line = max(16, min(34, rect.height() // 8))
            top = rect.top() + (rect.height() - side - line * 3 // 2) // 2
            inside = QPainter(card)
            logo = QRect(rect.center().x() - side // 2, top, side, side)
            app_icon().paint(inside, logo)
            inside.setPen(QColor(226, 232, 240))
            inside.setFont(ui_font(max(8, line // 2), QFont.Weight.DemiBold))
            text = QRect(rect.left() + 8, logo.bottom() + line // 2, rect.width() - 16, line)
            title = inside.fontMetrics().elidedText(
                f"SMARTV - {name}", Qt.TextElideMode.ElideRight, text.width()
            )
            inside.drawText(text, Qt.AlignmentFlag.AlignCenter, title)
            inside.end()
            return card

        key = (name, rect.width(), rect.height(), dpr)
        painter.drawPixmap(rect.topLeft(), self._cached_strip("smart", key, render))

    def _draw_empty(self, painter: QPainter, rect: QRect) -> None:
        self._draw_grid_placeholder(painter, rect)
        painter.setPen(_EMPTY_TEXT)
        painter.setFont(ui_font(10))
        painter.drawText(
            rect.adjusted(0, -16, 0, 0),
            Qt.AlignmentFlag.AlignCenter,
            "Empty Slot",
        )
        painter.setPen(_ASSIGN_TEXT)
        painter.setFont(ui_font(8))
        painter.drawText(
            rect.adjusted(0, 10, 0, 0),
            Qt.AlignmentFlag.AlignCenter,
            self._empty_hint,
        )

    def _draw_offline_text(self, painter: QPainter, rect: QRect) -> None:
        painter.setPen(_OFFLINE_TEXT)
        painter.setFont(ui_font(14, QFont.Weight.Bold))
        if self._status == CellStatus.UNAUTHORIZED:
            painter.drawText(
                rect.adjusted(0, -14, 0, 0), Qt.AlignmentFlag.AlignCenter, "WRONG PASSWORD"
            )
            painter.setFont(ui_font(9))
            painter.drawText(
                rect.adjusted(0, 22, 0, 0),
                Qt.AlignmentFlag.AlignCenter,
                "The camera refused the username or password. Edit the camera to fix them.",
            )
            return
        if self._status == CellStatus.CERTIFICATE_CHANGED:
            painter.drawText(
                rect.adjusted(0, -14, 0, 0), Qt.AlignmentFlag.AlignCenter, "CERTIFICATE CHANGED"
            )
            painter.setFont(ui_font(9))
            painter.drawText(
                rect.adjusted(0, 22, 0, 0),
                Qt.AlignmentFlag.AlignCenter,
                "Not connected: review the new certificate in the camera's settings.",
            )
            return
        text = "ERROR" if self._status == CellStatus.ERROR else "OFFLINE"
        painter.drawText(rect, Qt.AlignmentFlag.AlignCenter, text)

    def set_refreshing(self, refreshing: bool) -> None:
        """Mark the shown picture as an old one, kept while this camera's
        decoder restarts after it was off-screen."""
        if refreshing == self._refreshing:
            return
        self._refreshing = refreshing
        self.update()

    def _badge(self) -> tuple[str, QColor]:
        if self._mode == "playback" and self._status == CellStatus.STREAMING:
            return "PLAY", QColor(80, 60, 160)  # purple for playback
        if self._status == CellStatus.STREAMING and self._refreshing:
            return "REFRESHING", QColor(70, 90, 120)
        if self._status == CellStatus.STREAMING:
            return ("SMARTV", _SMART_BG) if self._smart is not None else ("LIVE", _LIVE_BG)
        if self._status == CellStatus.CONNECTING:
            return "CONNECTING", QColor(100, 100, 40)
        if self._status == CellStatus.RECONNECTING:
            return "RECONNECTING", QColor(140, 90, 10)
        if self._status == CellStatus.NO_SUB:
            return "NO SUB", QColor(120, 55, 10)
        if self._status == CellStatus.ERROR:
            return "ERROR", _OFFLINE_BADGE_BG
        if self._status == CellStatus.UNAUTHORIZED:
            return "WRONG PASSWORD", _OFFLINE_BADGE_BG
        if self._status == CellStatus.CERTIFICATE_CHANGED:
            return "CERTIFICATE CHANGED", _OFFLINE_BADGE_BG
        return "OFFLINE", _OFFLINE_BADGE_BG

    def _cached_strip(
        self, slot: str, key: tuple[object, ...], render: Callable[[], QPixmap]
    ) -> QPixmap:
        """Text overlays are laid out once per change, not once per video frame."""
        cached = self._overlay_cache.get(slot)
        if cached is None or cached[0] != key:
            cached = (key, render())
            self._overlay_cache[slot] = cached
        return cached[1]

    def _draw_name_label(self, painter: QPainter, rect: QRect) -> None:
        shown = self._camera or self._smart
        if shown is None:
            return
        name = (shown.name or "Camera") if self._name_shown else ""
        badge_label, badge_bg = self._badge()
        dpr = self.devicePixelRatioF()
        motion = self._motion
        controls = self._top_control_rects()
        right = min(
            (box.left() - _TOP_GAP for box in controls.values()),
            default=rect.right() - _TOP_MARGIN + 1,
        )
        marker = self._analytics is not None
        backup = self._backup is not None
        markers = int(marker) + int(backup)
        max_width = max(1, right - _TOP_MARGIN - (_TOP_HEIGHT + 3) * markers)
        key = (name, self._recording_state, badge_label, badge_bg.rgba(), motion, dpr, max_width)
        strip = self._cached_strip(
            "label",
            key,
            lambda: self._render_label_strip(
                name, self._recording_state, badge_label, badge_bg, dpr, motion, max_width
            ),
        )
        painter.drawPixmap(rect.left() + _TOP_MARGIN, rect.top() + _TOP_MARGIN, strip)
        left = rect.left() + _TOP_MARGIN + round(strip.width() / dpr) + 3
        if marker:
            self._draw_analytics_marker(
                painter, QRect(left, rect.top() + _TOP_MARGIN, _TOP_HEIGHT, _TOP_HEIGHT)
            )
            left += _TOP_HEIGHT + 3
        if backup:
            self._draw_backup_marker(
                painter, QRect(left, rect.top() + _TOP_MARGIN, _TOP_HEIGHT, _TOP_HEIGHT)
            )

    def analytics_marker_rect(self) -> QRect:
        """Where the analytics marker is drawn (empty without one), for tests."""
        if self._analytics is None or self._camera is None:
            return QRect()
        strip = self._overlay_cache.get("label")
        if strip is None:
            return QRect()
        dpr = self.devicePixelRatioF()
        left = _TOP_MARGIN + round(strip[1].width() / dpr) + 3
        return QRect(left, _TOP_MARGIN, _TOP_HEIGHT, _TOP_HEIGHT)

    def backup_marker_rect(self) -> QRect:
        """Where the Cloud Backup symbol is drawn (empty without one), for tests."""
        if self._backup is None or self._camera is None:
            return QRect()
        strip = self._overlay_cache.get("label")
        if strip is None:
            return QRect()
        dpr = self.devicePixelRatioF()
        left = _TOP_MARGIN + round(strip[1].width() / dpr) + 3
        if self._analytics is not None:
            left += _TOP_HEIGHT + 3
        return QRect(left, _TOP_MARGIN, _TOP_HEIGHT, _TOP_HEIGHT)

    def _draw_backup_marker(self, painter: QPainter, box: QRect) -> None:
        dpr = self.devicePixelRatioF()
        state = self._backup or "starting"
        marker = self._cached_strip(
            "backup",
            (state, box.width(), dpr),
            lambda: backup_marker_pixmap(box.width(), dpr, state),
        )
        painter.save()
        painter.setRenderHint(QPainter.RenderHint.SmoothPixmapTransform, True)
        painter.drawPixmap(box, marker)
        painter.restore()

    def _draw_analytics_marker(self, painter: QPainter, box: QRect) -> None:
        """The analytics marker: violet while a plugin runs on the camera,
        grey while none does. Rendered once at high resolution, then cached."""
        dpr = self.devicePixelRatioF()
        running = self._analytics_running
        marker = self._cached_strip(
            "analytics",
            (running, box.width(), dpr),
            lambda: marker_pixmap(box.width(), dpr, running),
        )
        painter.save()
        painter.setRenderHint(QPainter.RenderHint.SmoothPixmapTransform, True)
        painter.drawPixmap(box, marker)
        painter.restore()

    def _render_label_strip(
        self,
        name: str,
        recording_state: str,
        badge_label: str,
        badge_bg: QColor,
        dpr: float,
        activity: tuple[str, ...] = (),
        max_width: int | None = None,
    ) -> QPixmap:
        fonts = _overlay_fonts()
        padding_x = 6
        fm = QFontMetrics(fonts["name"])
        text_w = fm.horizontalAdvance(name) + padding_x * 2 if name else 0
        gap = 3 if name else 0  # between the name and the status badge
        text_h = _TOP_HEIGHT
        dot = {"recording": _REC_DOT_RED, "scheduled": _REC_DOT_AMBER}.get(recording_state)
        dot_w = text_h + 1 if dot is not None else 0
        bw = QFontMetrics(fonts["badge"]).horizontalAdvance(badge_label) + 8
        # Activity badge: a sensor glyph (dot and two waves) and what is going
        # on, as many names as fit ("MOTION · CAR", else "MOTION +1").
        glyph_w = 14
        motion = bool(activity)
        badge_fm = QFontMetrics(fonts["badge"])
        # The camera's name comes first: the badge takes only the room left
        # after a readable part of it (all of a short name).
        name_first = min(text_w, _NAME_KEPT)
        name_least = min(text_w, _NAME_KEPT_ALWAYS)
        activity_text = activity_badge_text(
            activity,
            None if max_width is None else max_width - (dot_w + bw + 6 + name_first) - glyph_w - 10,
            badge_fm.horizontalAdvance,
        )
        mw = badge_fm.horizontalAdvance(activity_text) + glyph_w + 10
        compact_motion = False
        if max_width is not None:
            if motion and (not activity_text or max_width < dot_w + bw + mw + 6 + name_first):
                compact_motion = True
                mw = _TOP_HEIGHT
            if motion and max_width < dot_w + bw + mw + 6 + name_least:
                motion = False
            fixed_width = dot_w + gap + bw + (3 + mw if motion else 0)
            available = max(0, max_width - fixed_width)
            if available < text_w:
                text_w = available
                name = fm.elidedText(
                    name, Qt.TextElideMode.ElideRight, max(0, text_w - 2 * padding_x)
                )
        width = dot_w + text_w + gap + bw + (3 + mw if motion else 0)
        if max_width is not None:
            width = min(width, max_width)

        strip = QPixmap(max(1, round(width * dpr)), max(1, round(text_h * dpr)))
        strip.setDevicePixelRatio(dpr)
        strip.fill(Qt.GlobalColor.transparent)
        painter = QPainter(strip)
        # Recording indicator dot — drawn before the name label
        if dot is not None:
            painter.setRenderHint(QPainter.RenderHint.Antialiasing, True)
            painter.setPen(Qt.PenStyle.NoPen)
            painter.setBrush(dot)
            painter.drawEllipse(QPointF(text_h / 2, text_h / 2), 4, 4)
        # Name label background
        name_rect = QRect(dot_w, 0, text_w, text_h)
        painter.fillRect(name_rect, _NAME_BG)
        painter.setPen(_NAME_TEXT)
        painter.setFont(fonts["name"])
        painter.drawText(
            name_rect.adjusted(padding_x, 0, -padding_x, 0),
            Qt.AlignmentFlag.AlignVCenter | Qt.AlignmentFlag.AlignLeft,
            name,
        )
        # Status badge right of name
        badge_rect = QRect(dot_w + text_w + gap, 0, bw, text_h)
        painter.fillRect(badge_rect, badge_bg)
        painter.setPen(_LIVE_TEXT)
        painter.setFont(fonts["badge"])
        painter.drawText(badge_rect, Qt.AlignmentFlag.AlignCenter, badge_label)
        if motion:
            mx = dot_w + text_w + gap + bw + 3
            painter.setRenderHint(QPainter.RenderHint.Antialiasing, True)
            painter.setPen(Qt.PenStyle.NoPen)
            painter.setBrush(_MOTION_BG)
            painter.drawRoundedRect(QRect(mx, 0, mw, text_h), 3, 3)
            cy = text_h / 2
            painter.setBrush(_MOTION_TEXT)
            painter.drawEllipse(QPointF(mx + 6, cy), 2, 2)
            wave = QPen(_MOTION_TEXT, 1.4)
            wave.setCapStyle(Qt.PenCapStyle.RoundCap)
            painter.setPen(wave)
            painter.setBrush(Qt.BrushStyle.NoBrush)
            painter.drawArc(QRectF(mx + 3, cy - 4, 8, 8), -50 * 16, 100 * 16)
            painter.drawArc(QRectF(mx + 2, cy - 7, 13, 14), -50 * 16, 100 * 16)
            painter.setPen(_MOTION_TEXT)
            painter.setFont(fonts["badge"])
            if not compact_motion:
                painter.drawText(
                    QRect(mx + glyph_w + 4, 0, mw - glyph_w - 6, text_h),
                    Qt.AlignmentFlag.AlignVCenter | Qt.AlignmentFlag.AlignLeft,
                    activity_text,
                )
        painter.end()
        return strip

    def _draw_motion_alert(self, painter: QPainter) -> None:
        box = self.motion_alert_rect()
        if box.isNull():
            return
        self._draw_top_button(painter, "motion", "motion", box)

    def _draw_speaker(self, painter: QPainter, rect: QRect) -> None:
        """The audio button at the top right: a muted speaker (struck through)
        on a camera with audio, a green one with sound waves while it is
        heard. Click to hear this camera, or to stop."""
        self._audio_rect = self._top_control_rects().get("audio", QRect())
        if self._audio_rect.isNull():
            return
        self._draw_top_button(painter, "audio", f"audio:{self._audio}", self._audio_rect)

    def _draw_plugin_buttons(self, painter: QPainter) -> None:
        """This camera's plugin drawings and counts: violet (as the plugin's
        marker) while shown, dark and struck through while not."""
        rects = self._top_control_rects()
        for name, on in (("drawings", self._plugin_drawings), ("counts", self._plugin_counts)):
            box = rects.get(name)
            if box is not None:
                self._draw_top_button(painter, name, f"{name}:{'on' if on else 'off'}", box)

    def _draw_top_button(self, painter: QPainter, slot: str, kind: str, box: QRect) -> None:
        dpr = self.devicePixelRatioF()
        strip = self._cached_strip(
            slot,
            (kind, box.width(), dpr),
            lambda: self._render_top_button(kind, box.width(), dpr),
        )
        painter.drawPixmap(box.topLeft(), strip)

    def _render_top_button(self, kind: str, width: int, dpr: float) -> QPixmap:
        """Render vector outlines at the screen's native density, once per change."""
        strip = QPixmap(max(1, round(width * dpr)), max(1, round(_TOP_HEIGHT * dpr)))
        strip.setDevicePixelRatio(dpr)
        strip.fill(Qt.GlobalColor.transparent)
        painter = QPainter(strip)
        painter.setRenderHint(QPainter.RenderHint.Antialiasing, True)
        on = kind == f"audio:{AUDIO_ON}"
        plugin_on = kind in ("drawings:on", "counts:on")
        background = (
            _MOTION_BG
            if kind == "motion"
            else _PLUGIN_BUTTON_ON
            if plugin_on
            else (QColor(22, 128, 61, 235) if on else QColor(0, 0, 0, 170))
        )
        painter.setPen(Qt.PenStyle.NoPen)
        painter.setBrush(background)
        painter.drawRoundedRect(QRectF(0, 0, width, _TOP_HEIGHT), 4, 4)
        pen = QPen(_MOTION_TEXT if kind == "motion" else QColor(240, 240, 248), 1.6)
        pen.setCapStyle(Qt.PenCapStyle.RoundCap)
        pen.setJoinStyle(Qt.PenJoinStyle.RoundJoin)
        painter.setPen(pen)
        painter.setBrush(Qt.BrushStyle.NoBrush)
        if kind == "motion":
            bell = QPainterPath()
            bell.moveTo(6.5, 16.5)
            bell.cubicTo(8, 14.5, 8, 13, 8, 10)
            bell.cubicTo(8, 7.4, 9.6, 5.5, 12, 5.5)
            bell.cubicTo(14.4, 5.5, 16, 7.4, 16, 10)
            bell.cubicTo(16, 13, 16, 14.5, 17.5, 16.5)
            bell.closeSubpath()
            painter.drawPath(bell)
            painter.drawLine(QPointF(12, 3.5), QPointF(12, 5.5))
            clapper = QPainterPath()
            clapper.moveTo(10.5, 19)
            clapper.cubicTo(11, 20.3, 13, 20.3, 13.5, 19)
            painter.drawPath(clapper)
        elif kind.startswith("audio:"):
            speaker = QPainterPath()
            speaker.moveTo(4.5, 9)
            speaker.lineTo(7.5, 9)
            speaker.lineTo(11.5, 5.5)
            speaker.lineTo(11.5, 18.5)
            speaker.lineTo(7.5, 15)
            speaker.lineTo(4.5, 15)
            speaker.closeSubpath()
            painter.drawPath(speaker)
            if on:
                painter.drawArc(QRectF(12.5, 8, 4, 8), -60 * 16, 120 * 16)
                painter.drawArc(QRectF(12.5, 5.5, 8, 13), -60 * 16, 120 * 16)
            else:
                painter.drawLine(QPointF(15.5, 9.5), QPointF(19.5, 14.5))
                painter.drawLine(QPointF(19.5, 9.5), QPointF(15.5, 14.5))
        elif kind.startswith(("drawings:", "counts:")):
            if kind.startswith("drawings:"):
                # A detection box: its corners, and a small object inside.
                painter.drawRoundedRect(QRectF(5.5, 7, 13, 10), 1.5, 1.5)
                painter.drawLine(QPointF(5.5, 4.5), QPointF(9, 4.5))
                painter.drawLine(QPointF(15, 19.5), QPointF(18.5, 19.5))
            else:
                # Sigma, as the total's own icon.
                sigma = QPainterPath()
                sigma.moveTo(16.5, 6.5)
                sigma.lineTo(7.5, 6.5)
                sigma.lineTo(12.5, 12)
                sigma.lineTo(7.5, 17.5)
                sigma.lineTo(16.5, 17.5)
                painter.drawPath(sigma)
            if not plugin_on:
                painter.setPen(QPen(QColor(0, 0, 0, 200), 3.6))
                painter.drawLine(QPointF(5, 19), QPointF(19, 5))
                painter.setPen(pen)
                painter.drawLine(QPointF(5, 19), QPointF(19, 5))
        else:
            painter.setFont(_overlay_fonts()["info"])
            painter.setPen(_ZOOM_TEXT)
            if width < QFontMetrics(_overlay_fonts()["info"]).horizontalAdvance(kind) + 12:
                kind = "↺"
            painter.drawText(QRect(0, 0, width, _TOP_HEIGHT), Qt.AlignmentFlag.AlignCenter, kind)
        painter.end()
        return strip

    def _draw_zoom_reset_btn(self, painter: QPainter, rect: QRect) -> QRect:
        btn_rect = self._top_control_rects().get("zoom", QRect())
        self._draw_top_button(painter, "zoom", f"{self._zoom:.1f}× ↺", btn_rect)
        return btn_rect

    def _draw_resize_grip(self, painter: QPainter) -> None:
        """Three diagonal ridges in the bottom-right corner."""
        r = self.grip_rect().adjusted(3, 3, -3, -3)
        painter.save()
        painter.setRenderHint(QPainter.RenderHint.Antialiasing, True)
        painter.setPen(Qt.PenStyle.NoPen)
        painter.setBrush(_GRIP_SHADOW)
        painter.drawPolygon(
            QPolygon(
                [
                    r.topRight() + QPoint(1, -1),
                    r.bottomRight() + QPoint(1, 1),
                    r.bottomLeft() + QPoint(-1, 1),
                ]
            )
        )
        painter.setBrush(Qt.BrushStyle.NoBrush)
        painter.setPen(_GRIP)
        for offset in (3, 7, 11):
            painter.drawLine(r.right() - offset, r.bottom(), r.right(), r.bottom() - offset)
        painter.restore()

    def _draw_bottom_info(self, painter: QPainter, rect: QRect) -> None:
        # The recorder's time zone, as its recordings, events and watermarks.
        if self._mode == "playback" and self._overlay_ts_ms is not None:
            ts = recorder_time.format_ms(self._overlay_ts_ms, "%H:%M:%S", "--:--:--")
        else:
            ts = _wall_clock_text()
        fps_text = f"{self._fps:.1f} fps" if self._fps and self._fps > 0 else "-- fps"
        info = f"{ts}  |  {self._encoding}  |  {fps_text}"
        max_w = rect.width() - 8
        dpr = self.devicePixelRatioF()
        strip = self._cached_strip(
            "info", (info, max_w, dpr), lambda: self._render_info_strip(info, max_w, dpr)
        )
        tw = round(strip.width() / dpr)
        th = round(strip.height() / dpr)
        painter.drawPixmap(rect.center().x() - tw // 2, rect.bottom() - th - 2, strip)

    def _render_info_strip(self, info: str, max_w: int, dpr: float) -> QPixmap:
        font = _overlay_fonts()["info"]
        fm = QFontMetrics(font)
        tw = max(1, min(max_w, _steady_width(info, fm) + 12))
        th = fm.height() + 4
        strip = QPixmap(round(tw * dpr), round(th * dpr))
        strip.setDevicePixelRatio(dpr)
        strip.fill(Qt.GlobalColor.transparent)
        painter = QPainter(strip)
        painter.fillRect(QRect(0, 0, tw, th), _TS_BG)
        painter.setPen(_TS_TEXT)
        painter.setFont(font)
        painter.drawText(
            QRect(6, 0, tw - 12, th),
            Qt.AlignmentFlag.AlignVCenter | Qt.AlignmentFlag.AlignLeft,
            info,
        )
        painter.end()
        return strip
