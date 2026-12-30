"""Video wall widget — grid of CellWidgets with per-camera frame routing."""

from __future__ import annotations

import logging
import math
import time
from collections.abc import Callable, Iterable, Mapping, Sequence
from dataclasses import dataclass, field, replace
from typing import cast

from PySide6.QtCore import QMimeData, QPoint, QRect, QSize, Qt, QTimer, Signal
from PySide6.QtGui import (
    QCloseEvent,
    QColor,
    QCursor,
    QDrag,
    QFont,
    QFontMetrics,
    QHideEvent,
    QKeyEvent,
    QMouseEvent,
    QPainter,
    QPaintEvent,
    QPen,
    QPixmap,
    QResizeEvent,
    QShowEvent,
)
from PySide6.QtWidgets import QGridLayout, QLayout, QWidget

from neurowatch.ipc.frame_reader import FrameReaderThread
from neurowatch.ipc.viewer_client import NativeViewerClient
from neurowatch.models.analytics import (
    AnalysedPictures,
    Drawing,
    TileInfo,
    analysed_target,
    picture_gap_us,
    picture_time,
)
from neurowatch.models.camera import (
    MAIN_STREAM,
    SUB_STREAM,
    CameraConfig,
    WallPosition,
    connection_status,
)
from neurowatch.models.preview_fps import PreviewFps
from neurowatch.models.smart_layout import places as smart_layout
from neurowatch.models.smart_tile import SmartScene, SmartTile, is_smart
from neurowatch.models.wall_layout import (
    Placement,
    Slot,
    Span,
    clamp_span,
    move_to_cell,
    pack,
    page_slots,
    restore,
    swap,
)
from neurowatch.theme import ui_font
from neurowatch.widgets.cell_widget import (
    AUDIO_AVAILABLE,
    AUDIO_NONE,
    AUDIO_ON,
    CAMERA_MIME_PREFIX,
    CellStatus,
    CellWidget,
)
from neurowatch.widgets.native_viewer_surface import BindResult, NativeViewerSurface

logger = logging.getLogger(__name__)

# The default limits (``ui.preview_fps``); ``set_preview_fps`` changes them.
_HIDDEN_PAGE_FPS = float(PreviewFps().hidden)
# A cached frame younger than this came from a running decoder (a page warmed
# before an automatic page change): shown as live, not "refreshing".
_FRESH_FRAME_S = 1.5
# How long the last picture of a SMARTV stays while the cameras' own tiles get
# theirs, and how long a tile takes to its new place (as in the picture).
_SMART_CHANGE_S = 3.0
_GLIDE_S = 0.9
_GLIDE_TICK_MS = 16
# A tile's first GPU surface takes several ms: an opened SMARTV with more
# cameras than the wall has tiles adds this many at a time, never all at once.
_FILL_AT_ONCE = 2
# While tiles move: how many a step get a new picture or a buffer of another
# size. All of them would leave no time to move (36 tiles: 12 steps a second).
_DRAWN_A_STEP = 4
#: A tile takes what its grid cell has: with a minimum of its own, a grid too
#: large for the window lays tiles over each other.
_CELL_MIN = (1, 1)
#: How long a tile waits for a plugin that is still starting (loading its model,
#: opening the stream) before it plays plain video.
_PLUGIN_START_WAIT_S = 20.0
#: Waiting for a slow plugin this long, a tile shows a still of the camera: a quick
#: one has opened by then, and its tile goes straight to its first result.
_STILL_AFTER_S = 1.0
# An analysed-pictures tile whose newest result is this much later than its
# held picture (that result's picture was not held) shows live video again.
_ANALYSED_BEHIND_US = 1_000_000
# After an outage, pictures may come back a moment before the backend's
# camera status does; for this long after they resume, fresh pictures win.
_RECOVERY_GRACE_S = 10.0
# A smart stream on screen without a new picture for this long has stopped.
_SMART_STALE_S = 5.0
# Shape of one grid cell. Cells keep it so a camera's picture fills its tile
# and every gap between tiles is the same; space the wall has to spare is one
# black margin around the whole grid, not bars inside each tile.
_CELL_ASPECT = 16.0 / 9.0
_GRID_SPACING = 1
_GRID_MARGIN = 1
# A sidebar drag that leaves one tile usually enters the next one at once.
_EXTERNAL_PREVIEW_LINGER_MS = 120
# Holding a dragged tile this close to the wall's left or right edge, this
# long, shows the previous or next page, so the tile can go there.
_PAGE_EDGE_PX = 48
_PAGE_FLIP_DELAY_MS = 600
# Width of the picture that follows the pointer when a tile leaves its window.
_DRAG_OUT_PIXMAP_W = 192

#: For a camera shown by another window: its name and where it is now
#: ("Window 2", "the main window"); None when it cannot come to this wall.
ArrivalLookup = Callable[[str], tuple[str, str] | None]


def _cameras_move(count: int) -> str:
    return "1 camera moves" if count == 1 else f"{count} cameras move"


@dataclass
class CameraHandover:
    """What one wall gives another when cameras move between windows: their
    running frame readers, last pictures and connection states."""

    readers: dict[str, FrameReaderThread] = field(default_factory=dict)
    frames: dict[str, tuple[bytes, int, int, str]] = field(default_factory=dict)
    statuses: dict[str, str] = field(default_factory=dict)
    identities: dict[str, tuple[int, int, int]] = field(default_factory=dict)


@dataclass
class _LayoutResult:
    """A proposed wall layout: what a drop or resize would change."""

    placements: list[Placement]  # every tile, sorted by position
    spans: dict[str, Span]
    cam_id: str
    page: int  # page the edited camera lands on
    changed: bool
    partner: str | None = None  # swap partner
    notes: list[str] = field(default_factory=list)
    # Where the camera comes from when another window shows it now (its
    # swap partner goes there); None for a move within this wall.
    origin: str | None = None


@dataclass
class _LayoutDrag:
    kind: str  # "move" | "resize" | "external" (camera dragged from the sidebar)
    cam_id: str
    source: CellWidget | None
    result: _LayoutResult | None = None
    # -1/+1 while held at the left/right edge with a page there, else 0.
    edge: int = 0
    last_pos: QPoint = field(default_factory=QPoint)  # global


@dataclass
class _PreviewTile:
    rect: QRect
    name: str
    role: str  # "active" | "partner" | "other"
    size: str = ""


@dataclass
class _EdgeHint:
    """A page beside this one a dragged tile can go to."""

    side: int  # -1 left, +1 right
    label: str
    active: bool  # the tile is held there: the page shows shortly


@dataclass
class _Preview:
    tiles: list[_PreviewTile]
    empty: list[QRect]
    ghost: tuple[QPoint, str] | None
    message: str
    edges: list[_EdgeHint] = field(default_factory=list)


class _LayoutPreviewOverlay(QWidget):
    """Shows the page a drop or resize would produce, above the live tiles.

    Painted by Qt, so on X11 a native video overlay window still draws over
    it; the tile outlines and the message strip remain visible there.
    """

    _WASH = QColor(6, 8, 16, 215)
    _ACCENT = QColor(96, 165, 250)
    _ACCENT_FILL = QColor(59, 130, 246, 70)
    _PARTNER = QColor(245, 158, 11)
    _PARTNER_FILL = QColor(245, 158, 11, 45)
    _OTHER = QColor(148, 163, 184, 130)
    _OTHER_FILL = QColor(255, 255, 255, 14)
    _TEXT = QColor(226, 232, 240)
    _MUTED = QColor(148, 163, 184)
    _PILL = QColor(15, 23, 42, 235)

    def __init__(self, parent: QWidget) -> None:
        super().__init__(parent)
        self.setAttribute(Qt.WidgetAttribute.WA_TransparentForMouseEvents, True)
        self.setAttribute(Qt.WidgetAttribute.WA_NoSystemBackground, True)
        self.setStyleSheet("background: transparent;")
        self._preview: _Preview | None = None
        self.hide()

    @property
    def preview(self) -> _Preview | None:
        return self._preview

    def set_preview(self, preview: _Preview | None) -> None:
        self._preview = preview
        self.update()

    def paintEvent(self, _event: QPaintEvent) -> None:
        preview = self._preview
        if preview is None:
            return
        painter = QPainter(self)
        painter.setRenderHint(QPainter.RenderHint.Antialiasing, True)
        painter.fillRect(self.rect(), self._WASH)

        dashed = QPen(self._OTHER, 1, Qt.PenStyle.DashLine)
        painter.setBrush(Qt.BrushStyle.NoBrush)
        painter.setPen(dashed)
        for rect in preview.empty:
            painter.drawRoundedRect(rect.adjusted(4, 4, -4, -4), 6, 6)

        name_font = ui_font(10, QFont.Weight.DemiBold)
        size_font = ui_font(9)
        for tile in preview.tiles:
            line, fill, width = {
                "active": (self._ACCENT, self._ACCENT_FILL, 2),
                "partner": (self._PARTNER, self._PARTNER_FILL, 2),
            }.get(tile.role, (self._OTHER, self._OTHER_FILL, 1))
            rect = tile.rect.adjusted(3, 3, -3, -3)
            painter.setPen(QPen(line, width))
            painter.setBrush(fill)
            painter.drawRoundedRect(rect, 6, 6)
            painter.setPen(self._TEXT if tile.role != "other" else self._MUTED)
            painter.setFont(name_font)
            text_rect = rect.adjusted(6, 0, -6, -14 if tile.size else 0)
            name = QFontMetrics(name_font).elidedText(
                tile.name, Qt.TextElideMode.ElideRight, text_rect.width()
            )
            painter.drawText(text_rect, Qt.AlignmentFlag.AlignCenter, name)
            if tile.size:
                painter.setFont(size_font)
                painter.drawText(
                    rect.adjusted(6, 18, -6, 0), Qt.AlignmentFlag.AlignCenter, tile.size
                )

        for edge in preview.edges:
            self._draw_edge(painter, edge)

        if preview.ghost is not None:
            pos, name = preview.ghost
            self._draw_pill(
                painter, name, QPoint(pos.x() + 14, pos.y() + 14), self._ACCENT, anchor="top-left"
            )
        if preview.message:
            bottom = QPoint(self.rect().center().x(), self.rect().bottom() - 14)
            self._draw_pill(painter, preview.message, bottom, None, anchor="bottom-center")
        painter.end()

    def _draw_edge(self, painter: QPainter, edge: _EdgeHint) -> None:
        band = QRect(0, 0, _PAGE_EDGE_PX, self.height()).adjusted(3, 3, -3, -3)
        if edge.side > 0:
            band.moveRight(self.width() - 4)
        painter.setPen(QPen(self._ACCENT, 2 if edge.active else 1, Qt.PenStyle.DashLine))
        painter.setBrush(self._ACCENT_FILL if edge.active else self._OTHER_FILL)
        painter.drawRoundedRect(band, 6, 6)
        painter.setPen(self._TEXT if edge.active else self._MUTED)
        painter.setFont(ui_font(18, QFont.Weight.DemiBold))
        arrow = band.adjusted(0, 0, 0, -24)
        glyph = "\u2039" if edge.side < 0 else "\u203a"
        painter.drawText(arrow, Qt.AlignmentFlag.AlignCenter, glyph)
        painter.setFont(ui_font(8, QFont.Weight.DemiBold))
        painter.drawText(band.adjusted(0, 24, 0, 0), Qt.AlignmentFlag.AlignCenter, edge.label)

    def _draw_pill(
        self, painter: QPainter, text: str, at: QPoint, border: QColor | None, *, anchor: str
    ) -> None:
        font = ui_font(9, QFont.Weight.DemiBold)
        fm = QFontMetrics(font)
        max_w = max(80, self.width() - 32)
        text = fm.elidedText(text, Qt.TextElideMode.ElideRight, max_w - 24)
        w, h = fm.horizontalAdvance(text) + 24, fm.height() + 12
        if anchor == "bottom-center":
            rect = QRect(at.x() - w // 2, at.y() - h, w, h)
        else:
            rect = QRect(at.x(), at.y(), w, h)
            rect.moveRight(min(rect.right(), self.width() - 4))
            rect.moveBottom(min(rect.bottom(), self.height() - 4))
        painter.setPen(QPen(border, 1) if border is not None else Qt.PenStyle.NoPen)
        painter.setBrush(self._PILL)
        painter.drawRoundedRect(rect, h / 2, h / 2)
        painter.setPen(self._TEXT)
        painter.setFont(font)
        painter.drawText(rect, Qt.AlignmentFlag.AlignCenter, text)


class VideoWallWidget(QWidget):
    """Displays a page of cameras in a configurable rows x cols grid."""

    cell_expand_requested = Signal(str)  # cam_id (double-click)
    cell_single_click = Signal(str)  # cam_id (single-click)
    # Smart streams' tiles (tile ids), apart from every camera signal.
    smart_expand_requested = Signal(str)
    smart_clicked = Signal(str)
    smart_open_requested = Signal(str)
    smart_play_requested = Signal(str, bool)
    cell_add_camera_requested = Signal()
    camera_status_changed = Signal(str, str)  # cam_id, status
    # A drag, drop or resize changed the wall layout: (placements:
    # list[Placement] sorted by position, chosen spans: dict[str, (row_span,
    # col_span)], page to show). The owner stores them in each camera's
    # wall_position, applies them with set_cameras() and saves them.
    layout_edit_requested = Signal(object, object, int)
    camera_quality_requested = Signal(str, str)  # cam_id, stream: "main", "sub" or a stream id
    # Cameras the backend must decode for this wall (visible, not native).
    view_demand_changed = Signal(list)
    # A tile's speaker was clicked: hear this camera live, or stop (cam_id).
    listen_toggled = Signal(str)
    # A tile's plugin buttons: its camera's drawings or counts, on or off.
    plugin_drawings_toggled = Signal(str)
    plugin_counts_toggled = Signal(str)
    motion_acknowledge_requested = Signal(str)
    cell_ptz_requested = Signal(str)
    cell_picture_health_requested = Signal(str)
    cell_bookmark_requested = Signal(str)
    cell_talk_requested = Signal(str)
    cell_edit_requested = Signal(str)  # cam_id (right-click → Edit)
    cell_remove_requested = Signal(str)  # cam_id (right-click → Remove)
    cell_find_requested = Signal(str)  # cam_id (right-click → Find Camera, offline)
    # A tile held at the wall's edge brought another page into view (0-based);
    # the drag goes on there.
    drag_page_changed = Signal(int)
    # A camera another window shows was dropped here: (cam_id, placements:
    # list[Placement] of this wall with it in and any swap partner out, spans,
    # page to show, partner cam_id or None). The owner moves it (and the
    # partner the other way) and applies the layout.
    camera_arrival_requested = Signal(str, object, object, int, object)
    # A tile's "Move to" menu: (cam_id, target key from set_move_targets).
    cell_move_requested = Signal(str, str)

    def __init__(
        self,
        parent: QWidget | None = None,
        viewer_client: NativeViewerClient | None = None,
    ) -> None:
        super().__init__(parent)
        from neurowatch.widgets.gpu_video_surface import gpu_video_available, reserve_gl_window

        self._gpu_enabled = gpu_video_available()
        if self._gpu_enabled:
            # Video tiles are GL widgets created on the first frame, after the
            # window is shown; without this the window is recreated then.
            reserve_gl_window(self)
        self._rows = 3
        self._cols = 3
        self._stretch_rows = 0
        self._stretch_cols = 0
        self._cameras: list[CameraConfig] = []
        self._page = 0
        self._solo_camera_id: str | None = None
        # Smart streams by tile id, never among the cameras: they are laid
        # out with them and share nothing else.
        self._smart: dict[str, SmartTile] = {}
        self._solo_smart_id: str | None = None
        self._cell_by_smart: dict[str, int] = {}
        self._smart_readers: dict[str, FrameReaderThread] = {}
        self._smart_frames: dict[str, tuple[bytes, int, int, str]] = {}
        self._smart_frame_at: dict[str, float] = {}
        self._smart_pending: dict[str, tuple[bytes, int, int, str]] = {}
        self._smart_demand: tuple[object, ...] = ()
        # One opened large: the picture made for a player when there is one
        # (_smart_live), else its cameras' own tiles, laid out here.
        self._smart_live = False
        self._large_video = False  # ``ui.smartv_large``
        self._live_by = 0.0  # when the video of an opened one must have come
        self._scene: SmartScene | None = None
        self._scene_shown = False
        self._scene_due: float | None = None
        # Cameras of the scene whose tile is in another window: shown here
        # too, on whatever stream that window chose.
        self._guests: list[CameraConfig] = []
        # What the page behind decoded, kept until the scene is known.
        self._demand_before: list[str] = []
        self._glide: list[tuple[CellWidget, QRect, QRect]] = []
        self._glide_from = 0.0
        # Tiles whose picture keeps its buffer meanwhile, those that need a
        # larger one, and when each camera's picture was last drawn in it.
        self._held: list[CellWidget] = []
        self._to_size: list[tuple[CellWidget, QSize]] = []
        self._drawn_moving: dict[str, float] = {}
        self._to_fill: list[str] = []
        self._cells: list[CellWidget] = []
        self._demand: tuple[str, ...] = ()
        self._readers: dict[str, FrameReaderThread] = {}
        # Hidden pages keep a low-rate reader and the last frame per camera.
        # Their decoders stop (see desktop_demand), so the cached frame is shown
        # marked "refreshing" until the camera's decoder delivers again.
        self._last_frame_by_id: dict[str, tuple[bytes, int, int, str]] = {}
        self._frame_identities: dict[str, tuple[int, int, int]] = {}
        self._last_frame_at: dict[str, float] = {}  # cam_id -> monotonic time
        # Cameras shown as not streaming, and when their pictures came back.
        self._down_ids: set[str] = set()
        self._resumed_at: dict[str, float] = {}
        # FrameReaderThreads can collectively deliver hundreds of queued Qt
        # signals per second on a dense wall.  Keep only the newest frame for
        # each visible camera and upload pixmaps in one paced GUI-thread pass;
        # otherwise RGB->QPixmap work inside every signal handler lets stale
        # frame events build up and a nominal 15 FPS wall can collapse to 3 FPS.
        self._pending_frames: dict[str, tuple[bytes, int, int, str]] = {}
        self._streaming_ids: set[str] = set()
        # Camera connectivity outlives a page's local preview reader.
        self._status_by_id: dict[str, str] = {}
        # cam_id -> (last_frame_ts, smoothed_fps, last_ui_emit_ts)
        self._fps_state: dict[str, tuple[float, float, float]] = {}
        # The rate each camera's tile last showed, so a page shown again opens
        # with it instead of "-- fps" until the next measurement.
        self._shown_fps: dict[str, float] = {}
        self._encoding_by_id: dict[str, str] = {}
        # cam_id -> the camera's audio track ("AAC", …), when it has one.
        self._audio_by_id: dict[str, str] = {}
        # Cameras whose tiles show the MOTION badge (motion going on).
        # Camera → the names of what is going on there (the tile's badge).
        self._motion_ids: dict[str, tuple[str, ...]] = {}
        self._pending_motion_ids: set[str] = set()
        # Analytics plugins: each camera's marker (tooltip line, running) and
        # the drawings shown over its picture.
        self._analytics_by_id: dict[str, tuple[str, bool]] = {}
        # Cloud Backup symbols: {camera_id: (state, tooltip line)}.
        self._backup_by_id: dict[str, tuple[str, str]] = {}
        self._drawings_by_id: dict[str, list[Drawing]] = {}
        # The results that pace an analysed-pictures tile: every layer of the
        # plugins drawing on it, chosen or not, empty results included.
        self._clock_by_id: dict[str, list[Drawing]] = {}
        # What each analysed camera's tile shows over its picture.
        self._plugin_info_by_id: dict[str, TileInfo] = {}
        # Cameras whose tile shows no drawings: plain live video, nothing held.
        self._plain_ids: set[str] = set()
        # Cameras whose plugin will draw on them but is still starting.
        self._awaited_ids: set[str] = set()
        # ``ui.drawings_on_analysed``: a tile showing a plugin's drawings
        # shows the pictures the plugin analysed, held here until its
        # results arrive (cameras a plugin analyses only).
        self._drawings_on_analysed = True
        self._tile_info_shown = True  # ``ui.show_tile_info``
        self._analysed: dict[str, AnalysedPictures] = {}
        self._listening: str | None = None
        self._auto_fit: bool = True
        self._no_sub_ids: set[str] = set()  # cameras in grid view with no sub stream
        self._quality_by_id: dict[str, str] = {}  # cam_id -> stream (last emitted)
        # Streams picked from a tile's menu for the current view only; cleared
        # whenever the view changes (page, grid or solo).
        self._view_stream: dict[str, str] = {}
        self._cell_by_cam_id: dict[str, int] = {}
        self._cam_by_id: dict[str, CameraConfig] = {}
        # Preview frame-rate limits, and what they were last applied to.
        self._preview_fps = PreviewFps()
        self._shown_ids: set[str] = set()
        self._shown_count = 0
        self._single_view = False
        # Tiles of every page (wall order), and the slots laid out right now.
        self._placement_list: list[Placement] = []
        self._placements: dict[str, Placement] = {}
        self._slot_geometry: list[Slot] = []
        self._layout_drag: _LayoutDrag | None = None
        self._layout_editing_enabled = True
        self._empty_hint = "Click to Add Camera"
        # Other windows a tile can go to: (key, label) for the "Move to" menu;
        # with some, a tile dragged out of this window can be dropped on them.
        self._move_targets: list[tuple[str, str]] = []
        self._arrivals: ArrivalLookup | None = None
        #: The main window's wall: its last camera is not swapped away.
        self.keeps_a_camera = False

        # Native viewer client (lazy — never instantiated at import time so
        # unit tests can inject a stub without hitting the backend socket).
        self._viewer_client = viewer_client
        # cam_id -> NativeViewerSurface currently rendering that camera.
        self._native_surfaces: dict[str, NativeViewerSurface] = {}
        # cam_ids that failed native attach and fell back to raw frames.
        self._native_fallback: set[str] = set()
        # Tri-state cache of capability probe: None = not yet probed,
        # True = backend reports native available, False = unavailable.
        self._native_available: bool | None = None

        self._grid = QGridLayout(self)
        self._grid.setSpacing(_GRID_SPACING)
        self._grid.setContentsMargins(_GRID_MARGIN, _GRID_MARGIN, _GRID_MARGIN, _GRID_MARGIN)
        # The spare margins _fit_cells adds follow the wall's size; they must
        # not become its minimum (see minimumSizeHint).
        self._grid.setSizeConstraint(QLayout.SizeConstraint.SetNoConstraint)
        self.setStyleSheet("background-color: #080810;")
        # Without this a widget of our own ignores that colour, and the light
        # theme's window shows as white lines between the tiles.
        self.setAttribute(Qt.WidgetAttribute.WA_StyledBackground, True)

        self._render_timer = QTimer(self)
        self._render_timer.setTimerType(Qt.TimerType.PreciseTimer)
        self._render_timer.timeout.connect(self._flush_pending_frames)
        self._render_timer.start(33)
        self._glide_timer = QTimer(self)
        self._glide_timer.setTimerType(Qt.TimerType.PreciseTimer)
        self._glide_timer.setInterval(_GLIDE_TICK_MS)
        self._glide_timer.timeout.connect(self._glide_on)
        self._click_closed = False  # the last click on a tile closed the large one
        self._fill_timer = QTimer(self)
        self._fill_timer.setInterval(_GLIDE_TICK_MS)
        self._fill_timer.timeout.connect(self._fill_on)

        self._overlay = _LayoutPreviewOverlay(self)
        self._external_linger = QTimer(self)
        self._external_linger.setSingleShot(True)
        self._external_linger.setInterval(_EXTERNAL_PREVIEW_LINGER_MS)
        self._external_linger.timeout.connect(self._end_external_preview)
        self._page_flip = QTimer(self)
        self._page_flip.setSingleShot(True)
        self._page_flip.setInterval(_PAGE_FLIP_DELAY_MS)
        self._page_flip.timeout.connect(self._flip_page_under_drag)

        self._rebuild_cells()

    # ------------------------------------------------------------------
    # Public API
    # ------------------------------------------------------------------

    def set_grid(self, rows: int, cols: int) -> None:
        """Rebuild the grid with the given dimensions."""
        if rows == self._rows and cols == self._cols:
            return
        self._end_layout_drag()
        self._rows = rows
        self._cols = cols
        self._page = 0
        self._view_stream.clear()
        self._update_placements()
        self._rebuild_cells()
        self._assign_cameras()

    def set_cameras(
        self,
        cameras: list[CameraConfig],
        page: int | None = None,
        smart: Iterable[SmartTile] | None = None,
    ) -> None:
        """Replace the full camera list and show ``page`` (default: the first).

        Cameras are ordered by their saved wall position; each one's tile
        covers ``CameraConfig.tile_span`` grid cells. ``smart``: the smart
        streams beside them from now on, in the same step (None: as they are).
        """
        self._end_layout_drag()
        if smart is not None:
            self._take_smart({tile.tile_id: tile for tile in smart})
        self._cameras = self._sorted_cameras(list(cameras))
        own = {cam.id for cam in self._cameras}
        self._guests = [cam for cam in self._guests if cam.id not in own]
        self._cam_by_id = {cam.id: cam for cam in (*self._cameras, *self._guests)}
        self._update_placements()
        self._encoding_by_id = {
            cam_id: self._infer_encoding(cam) for cam_id, cam in self._cam_by_id.items()
        }
        self._shown_fps = {k: v for k, v in self._shown_fps.items() if k in self._cam_by_id}
        # Prune quality state only for cameras that are gone.  Preserving entries
        # for existing cameras prevents needless pipeline restarts (and the SHM
        # race they trigger) when set_cameras() is called for an unrelated reason
        # such as adding/editing another camera.
        current_ids = set(self._cam_by_id)
        self._quality_by_id = {k: v for k, v in self._quality_by_id.items() if k in current_ids}
        self._status_by_id = {k: v for k, v in self._status_by_id.items() if k in current_ids}
        target_page = 0 if page is None else max(0, min(page, self.page_count - 1))
        if self._page != target_page:
            self._view_stream.clear()  # another page is a new view
        options = {cam.id: {o.id for o in cam.stream_options()} for cam in cameras}
        self._view_stream = {
            k: v for k, v in self._view_stream.items() if v in options.get(k, set())
        }
        self._last_frame_by_id = {
            k: v for k, v in self._last_frame_by_id.items() if k in current_ids
        }
        self._last_frame_at = {k: v for k, v in self._last_frame_at.items() if k in current_ids}
        self._analysed = {k: v for k, v in self._analysed.items() if k in current_ids}
        self._resumed_at = {k: v for k, v in self._resumed_at.items() if k in current_ids}
        self._down_ids &= current_ids
        if self._solo_camera_id not in current_ids:
            self._solo_camera_id = None
        self._page = target_page
        self._assign_cameras()

    def hand_over(self, cam_ids: Iterable[str]) -> CameraHandover:
        """Give up ``cam_ids`` to another wall (see ``adopt``) before they are
        removed from this one. Their readers keep running, so the other wall
        shows their last picture at once instead of waiting for a new reader
        and a first frame."""
        handover = CameraHandover()
        for cam_id in set(cam_ids):
            reader = self._readers.pop(cam_id, None)
            if reader is not None:
                self._disconnect_reader(reader)
                handover.readers[cam_id] = reader
            frame = self._last_frame_by_id.get(cam_id)
            if cam_id in self._frame_identities:
                handover.identities[cam_id] = self._frame_identities[cam_id]
            if frame is not None:
                handover.frames[cam_id] = frame
            status = self._status_by_id.get(cam_id)
            if status is not None:
                handover.statuses[cam_id] = status
            self._pending_frames.pop(cam_id, None)
            self._fps_state.pop(cam_id, None)
            self._streaming_ids.discard(cam_id)
        return handover

    def adopt(self, handover: CameraHandover) -> None:
        """Take cameras another wall handed over. Call right before the
        set_cameras() that lists them: any camera assignment in between stops
        readers of cameras this wall does not list. Their tiles open on the
        last picture, marked refreshing until the next frame."""
        for cam_id, reader in handover.readers.items():
            previous = self._readers.pop(cam_id, None)
            if previous is not None and previous is not reader:
                previous.stop()
            if hasattr(reader, "set_accept_nv12"):
                reader.set_accept_nv12(self._gpu_enabled)
            self._connect_reader(reader)
            self._readers[cam_id] = reader
        self._frame_identities.update(handover.identities)
        for cam_id, frame in handover.frames.items():
            if self._gpu_enabled or not frame[3].startswith("nv12:"):
                self._last_frame_by_id[cam_id] = frame
        self._status_by_id.update(handover.statuses)

    def drop_readers(self, readers: Iterable[object]) -> list[str]:
        """Stop those of ``readers`` this wall holds and forget them: after an
        ``adopt`` that failed half-way, the wall may not list the cameras it
        took. Any later assignment that lists one starts a fresh reader.
        Returns their cameras."""
        wanted = {id(reader) for reader in readers}
        dropped = sorted(c for c, held in self._readers.items() if id(held) in wanted)
        for cam_id in dropped:
            reader = self._readers.pop(cam_id)
            self._disconnect_reader(reader)
            reader.stop()
            self._pending_frames.pop(cam_id, None)
            self._fps_state.pop(cam_id, None)
            self._streaming_ids.discard(cam_id)
        return dropped

    def set_solo_camera(self, cam_id: str | None) -> None:
        """Show one camera without discarding the wall's hidden-page streams."""
        if cam_id is not None and not any(cam.id == cam_id for cam in self._cameras):
            return
        if self._solo_camera_id == cam_id and self._solo_smart_id is None:
            return
        self._end_layout_drag()
        self._solo_camera_id = cam_id
        self._solo_smart_id = None
        self._end_scene()
        self._page = 0
        self._view_stream.clear()
        self._assign_cameras()

    # ------------------------------------------------------------------
    # Smart streams: tiles that are not cameras
    # ------------------------------------------------------------------

    def set_smart_tiles(self, tiles: Iterable[SmartTile]) -> bool:
        """The smart streams this wall shows beside its cameras; whether that
        changed anything. While a tile is dragged only whether one plays is
        taken: ask again for the rest."""
        smart = {tile.tile_id: tile for tile in tiles}
        if smart == self._smart:
            return False
        before = self._smart

        def laid_out(tiles: dict[str, SmartTile]) -> dict[str, SmartTile]:
            return {i: replace(t, playing=False, play=False, cameras=0) for i, t in tiles.items()}

        if laid_out(smart) == laid_out(before):
            self._smart = smart
            self._smart_played([i for i, tile in smart.items() if tile != before[i]])
            return False
        if self._layout_drag is not None:
            return False
        self._take_smart(smart)
        self._update_placements()
        self._page = max(0, min(self._page, self.page_count - 1))
        self._assign_cameras()
        return True

    def _take_smart(self, smart: dict[str, SmartTile]) -> None:
        """These from the next layout on; what the others had stops."""
        for tile_id in list(self._smart_readers):
            old, new = self._smart.get(tile_id), smart.get(tile_id)
            if old is None or new is None or old.key != new.key:
                self._smart_readers.pop(tile_id).stop()
                self._smart_frames.pop(tile_id, None)
                self._smart_pending.pop(tile_id, None)
        self._smart = smart
        if self._solo_smart_id not in smart:
            self._solo_smart_id = None
            self._end_scene()

    @property
    def smart_tiles(self) -> list[SmartTile]:
        return list(self._smart.values())

    def smart_places(self, placements: Iterable[Placement] | None = None) -> dict[str, tuple]:
        """Stream id -> position, of those in ``placements`` (default: now)."""
        return {
            self._smart[p.cam_id].stream_id: (p.page, *p.slot)
            for p in (self._placement_list if placements is None else placements)
            if p.cam_id in self._smart
        }

    def place_smart(self, places: Mapping[str, tuple] | None) -> None:
        """Their places from the next layout on; None: any free one."""
        for tile_id, tile in self._smart.items():
            position = None if places is None else places.get(tile.stream_id, tile.position)
            self._smart[tile_id] = replace(tile, position=position)

    def set_solo_smart(self, tile_id: str) -> None:
        """Show one smart stream alone, as ``set_solo_camera`` does a camera.
        The grid stays as it is: its tiles are used again, and building others
        would stop the window for as long as a second."""
        if tile_id not in self._smart or tile_id == self._solo_smart_id:
            return
        self._end_layout_drag()
        self._end_scene()
        self._demand_before = self.desktop_demand()
        self._smart_live = self._large_video
        self._live_by = time.monotonic() + _SMART_CHANGE_S
        self._solo_camera_id = None
        self._solo_smart_id = tile_id
        self._page = 0
        self._view_stream.clear()
        self._assign_cameras()

    @property
    def solo(self) -> bool:
        """One tile is shown alone, a camera's or a smart stream's."""
        return self._solo_camera_id is not None or self._solo_smart_id is not None

    def smart_demand(self) -> list[str]:
        """The smart streams (not tile ids) on this wall's shown page."""
        return sorted(
            self._smart[tile_id].stream_id
            for tile_id in self._page_tile_ids()
            if tile_id in self._smart
        )

    def smart_kept(self) -> list[str]:
        """The smart streams played in a tile of this wall, on whatever page:
        they go on, or the page would come back with their cameras appearing
        one by one."""
        return sorted(tile.stream_id for tile in self._smart.values() if tile.play)

    def _smart_played(self, changed: Iterable[str]) -> None:
        """Somebody began or stopped playing these: only their tiles change."""
        for tile_id in changed:
            tile, index = self._smart[tile_id], self._cell_by_smart.get(tile_id)
            if not tile.playing:
                reader = self._smart_readers.pop(tile_id, None)
                if reader is not None:
                    reader.stop()
                self._smart_pending.pop(tile_id, None)
                if not tile.play:
                    # One played here is only off its page: that picture is
                    # shown again until the next one comes.
                    self._smart_frames.pop(tile_id, None)
                    self._smart_frame_at.pop(tile_id, None)
            ended = tile_id == self._solo_smart_id and self._smart_live and not tile.playing
            if ended and self._on_screen():
                self._lay_out_instead()  # hidden, it only waits to be shown again
            elif index is not None and index < len(self._cells):
                self._cells[index].set_smart(tile)
        self._retune()
        self._publish_demand()

    def _on_screen(self) -> bool:
        return self.isVisible() and not self.window().isMinimized()

    def _lay_out_instead(self) -> None:
        """There is no video of the one opened large: the cameras' tiles. Its
        last picture stays until they have theirs."""
        self._smart_live = False
        self._scene_due = time.monotonic() + _SMART_CHANGE_S
        self._demand_before = []

    def set_large_video(self, on: bool) -> None:
        """``ui.smartv_large``: one opened large from now on shows the one
        video the recorder makes, not the cameras' own tiles."""
        self._large_video = on

    @property
    def smart_made(self) -> str | None:
        """The stream opened large that this wall shows as one video."""
        tile = self._smart.get(self._solo_smart_id or "")
        return tile.stream_id if tile is not None and self._smart_live else None

    @property
    def smart_open(self) -> str | None:
        """The stream opened large that this wall lays out itself."""
        tile = self._smart.get(self._solo_smart_id or "")
        return tile.stream_id if tile is not None and not self._smart_live else None

    def set_smart_scene(
        self,
        scene: SmartScene,
        cameras: Iterable[CameraConfig],
        walls: Iterable[VideoWallWidget] = (),
    ) -> None:
        """Which cameras the opened one shows now; ``cameras``: all there are.
        ``walls``: every window's, for the last pictures of cameras this one
        does not hold: their tiles would be empty until the next."""
        if scene.stream_id != self.smart_open:
            return  # closed, or another one, since it was asked for
        known, own = {cam.id: cam for cam in cameras}, {cam.id for cam in self._cameras}
        scene = replace(scene, cameras=tuple(i for i in scene.cameras if i in known))
        before, self._scene = self._scene, scene
        guests = [known[i] for i in scene.cameras if i not in own]
        same = before is not None and before.cameras == scene.cameras and guests == self._guests
        if not same:
            self._set_guests(guests)
            self._borrow_pictures(walls)
        if not self._scene_shown and scene.cameras:
            now = time.monotonic()
            fresh = all(
                now - self._last_frame_at.get(i, -math.inf) < _FRESH_FRAME_S for i in scene.cameras
            )
            if self._scene_due is not None and now < self._scene_due and not fresh:
                self._run_camera_readers()
                self._publish_demand()
                return
            self._scene_shown = True
            self._assign_cameras()
        elif not same:
            self._scene_shown = bool(scene.cameras)
            self._assign_cameras()
        elif before is not None and before != scene:
            self._request_streams()
            self._retune()
            for cell in self._cells:
                cell.set_name_shown(scene.show_names)
            self._arrange_scene(glide=True)

    def _set_guests(self, guests: list[CameraConfig]) -> None:
        gone = {cam.id for cam in self._guests} - {cam.id for cam in guests}
        self._guests = guests
        self._cam_by_id = {cam.id: cam for cam in (*self._cameras, *guests)}
        for cam in guests:
            self._encoding_by_id.setdefault(cam.id, self._infer_encoding(cam))
        for cam_id in gone - set(self._cam_by_id):
            for kept in (self._encoding_by_id, self._last_frame_by_id, self._last_frame_at):
                kept.pop(cam_id, None)

    def _borrow_pictures(self, walls: Iterable[VideoWallWidget]) -> None:
        """The newest picture any other window has of each guest without one."""
        others = [wall for wall in walls if wall is not self]
        for cam in self._guests:
            if cam.id in self._last_frame_by_id:
                continue
            held = [
                wall
                for wall in others
                if cam.id in wall._last_frame_by_id
                and (self._gpu_enabled or not wall._last_frame_by_id[cam.id][3].startswith("nv12:"))
            ]
            if not held:
                continue
            newest = max(held, key=lambda wall: wall._last_frame_at.get(cam.id, -math.inf))
            self._last_frame_by_id[cam.id] = newest._last_frame_by_id[cam.id]
            self._last_frame_at[cam.id] = newest._last_frame_at.get(cam.id, -math.inf)
            if cam.id in newest._frame_identities:
                self._frame_identities[cam.id] = newest._frame_identities[cam.id]

    def _end_scene(self) -> None:
        """Back to tiles in the grid (with the next assignment)."""
        self._stop_glide()
        self._scene, self._scene_shown, self._scene_due = None, False, None
        self._smart_live, self._demand_before = False, []
        self._set_guests([])

    def _scene_ids(self) -> list[str]:
        """The cameras laid out now, one per cell in order."""
        if not self._scene_shown or self._scene is None:
            return []
        return [i for i in self._scene.cameras if i in self._cam_by_id]

    def _arrange_scene(self, *, glide: bool) -> None:
        """Every camera to its place, by the rules of the recorder's picture.
        A cell stays with its camera: only places change."""
        ids = self._scene_ids()
        scene = self._scene
        if not ids or scene is None:
            return
        area = self.rect().marginsRemoved(self._grid.contentsMargins())
        ends = [
            QRect(area.x() + x, area.y() + y, max(1, w - 1), max(1, h - 1))
            for x, y, w, h in smart_layout(ids, scene.forward, area.width(), area.height())
        ]
        self._stop_glide()
        for cell, cam_id in zip(self._cells, ids, strict=False):
            if cam_id in scene.forward:
                cell.raise_()
        moves = [
            (cell, cell.geometry(), end)
            for cell, end in zip(self._cells, ends, strict=False)
            if cell.geometry() != end
        ]
        if glide and self.isVisible():
            self._glide, self._glide_from = moves, time.monotonic()
            self._hold_surfaces(moves)
            self._glide_timer.start()
            return
        for cell, _start, end in moves:
            cell.setGeometry(end)

    def _hold_surfaces(self, moves: list[tuple[CellWidget, QRect, QRect]]) -> None:
        """Their pictures change size once: those that grow on the way, the
        largest first, the others when they have arrived."""
        self._drawn_moving = {}
        for cell, start, end in moves:
            if not cell.hold_surface():
                continue
            if cell not in self._held:
                self._held.append(cell)
            if end.width() > start.width():
                self._to_size.append((cell, end.size()))
        self._to_size.sort(key=lambda one: -one[1].width())

    def _draw_moving(self) -> None:
        """A few pictures on the way: the large tiles' first, then those that
        waited longest."""
        now, self._to_size = self._to_size[:_DRAWN_A_STEP], self._to_size[_DRAWN_A_STEP:]
        for cell, size in now:
            cell.hold_surface(size)
        forward = self._scene.forward if self._scene is not None else ()
        due = sorted(
            (i for i in self._pending_frames if i in self._cell_by_cam_id),
            key=lambda i: (i not in forward, self._drawn_moving.get(i, 0.0)),
        )
        for cam_id in due[: _DRAWN_A_STEP - len(now)]:
            self._drawn_moving[cam_id] = time.monotonic()
            frame = self._pending_frames.pop(cam_id)
            if cam_id not in self._to_fill:
                self._render_frame(cam_id, frame)

    def _settle(self) -> None:
        """They have arrived: a buffer of its own size for each."""
        left = _DRAWN_A_STEP
        while self._held and left > 0:
            left -= self._held.pop().settle_surface()
        if not self._held:
            self._glide_timer.stop()

    def _glide_on(self) -> None:
        if not self._glide:
            self._settle()
            return
        part = min(1.0, (time.monotonic() - self._glide_from) / _GLIDE_S)
        eased = part * part * (3 - 2 * part)
        for cell, start, end in self._glide:
            ends = (
                (start.x(), end.x()),
                (start.y(), end.y()),
                (start.width(), end.width()),
                (start.height(), end.height()),
            )
            x, y, width, height = (round(a + (b - a) * eased) for a, b in ends)
            cell.setGeometry(x, y, width, height)
        if part >= 1.0:
            self._stop_glide()
        elif self._held:
            self._draw_moving()

    def _fill_on(self) -> None:
        """The first picture of the next tiles that have no surface yet."""
        now, self._to_fill = self._to_fill[:_FILL_AT_ONCE], self._to_fill[_FILL_AT_ONCE:]
        for cam_id in now:
            frame = self._last_frame_by_id.get(cam_id)
            if frame is not None:
                self._render_frame(cam_id, frame)
        if not self._to_fill:
            self._fill_timer.stop()

    def _stop_glide(self) -> None:
        """No tile moves by itself any more; ``_settle`` does the rest."""
        self._glide, self._to_size = [], []
        if not self._held:
            self._glide_timer.stop()

    def check_smart(self) -> None:
        """Say so on a shown tile whose pictures have stopped."""
        now = time.monotonic()
        large = self._smart.get(self._solo_smart_id or "")
        if self._smart_live and large is not None and large.playing:
            self._live_by = now + _SMART_CHANGE_S
        elif self._smart_live and now > self._live_by and self._on_screen():
            self._lay_out_instead()  # the recorder does not make it
            self._publish_demand()
        for tile_id, index in self._cell_by_smart.items():
            last = self._smart_frame_at.get(tile_id)
            if last is not None and now - last > _SMART_STALE_S and index < len(self._cells):
                self._cells[index].set_status(CellStatus.RECONNECTING)

    def _assign_smart(self, index: int, tile: SmartTile, editable: bool) -> None:
        cell, tile_id = self._cells[index], tile.tile_id
        cell.set_smart(tile)
        placement = self._placements.get(tile_id)
        span = placement.span if placement is not None else (1, 1)
        cell.set_layout_state(editable, span, (self._rows, self._cols))
        self._cell_by_smart[tile_id] = index
        cached = self._smart_frames.get(tile_id)
        if cached is not None:
            cell.update_frame(*cached)
            age = time.monotonic() - self._smart_frame_at.get(tile_id, -math.inf)
            cell.set_refreshing(age > _FRESH_FRAME_S)

    def _smart_fps(self, tile_id: str) -> float:
        """As smooth as in a small wall however many tiles there are: the
        picture is made at its own rate anyway. One nobody sees is only kept
        warm, as a hidden page's cameras are."""
        if tile_id not in self._cell_by_smart or not self.isVisible():
            return float(self._preview_fps.hidden)
        target = self._target_ui_fps(self._shown_count, single_view=self._single_view)
        return max(target, self._target_ui_fps(1))

    def _warm_smart_readers(self) -> None:
        for tile_id, reader in self._smart_readers.items():
            reader.set_max_emit_fps(self._smart_fps(tile_id))

    def _run_smart_readers(self) -> None:
        """One reader each. For another page only of one that is played there:
        the recorder hands over no other."""
        wanted = {
            tile_id
            for tile_id, tile in self._smart.items()
            if tile.playing and (tile.play or tile_id in self._cell_by_smart)
        }
        for tile_id in [i for i in self._smart_readers if i not in wanted]:
            self._smart_readers.pop(tile_id).stop()
        for tile_id in [i for i in self._smart_pending if i not in self._cell_by_smart]:
            self._smart_pending.pop(tile_id)
        for tile_id, tile in self._smart.items():
            if tile_id not in wanted:
                continue  # there is no picture to read
            fps = self._smart_fps(tile_id)
            reader = self._smart_readers.get(tile_id)
            if reader is not None:
                reader.set_max_emit_fps(fps)
                continue
            if tile_id in self._smart_frames:
                self._smart_frame_at[tile_id] = time.monotonic()  # none is late yet
            reader = FrameReaderThread(tile.key, max_emit_fps=fps)
            if hasattr(reader, "set_accept_nv12"):
                reader.set_accept_nv12(self._gpu_enabled)
            reader.frame_ready.connect(self._on_smart_frame)
            reader.start()
            self._smart_readers[tile_id] = reader

    def _on_smart_frame(
        self, key: str, data: bytes, width: int, height: int, pixel_format: str
    ) -> None:
        tile_id = next((i for i, tile in self._smart.items() if tile.key == key), None)
        if tile_id is None or not self._smart[tile_id].playing:
            return
        if pixel_format.startswith("nv12:") and not self._gpu_enabled:
            return
        first = tile_id not in self._smart_frames
        frame = (data, width, height, pixel_format)
        self._smart_frames[tile_id] = frame
        self._smart_frame_at[tile_id] = time.monotonic()
        if tile_id not in self._cell_by_smart:
            return
        if first:
            self._render_smart(tile_id, frame)
        else:
            self._smart_pending[tile_id] = frame  # painted by the next tick

    def _render_smart(self, tile_id: str, frame: tuple[bytes, int, int, str]) -> None:
        index = self._cell_by_smart.get(tile_id)
        if index is None or index >= len(self._cells):
            return
        cell = self._cells[index]
        cell.set_stream_info(f"{frame[1]}×{frame[2]}", self._update_fps(tile_id))
        cell.update_frame(*frame)
        cell.set_refreshing(False)

    def set_page(self, page: int) -> None:
        page = max(0, min(page, self.page_count - 1))
        if page == self._page:
            return
        self._end_layout_drag()
        self._page = page
        self._view_stream.clear()
        self._assign_cameras()

    def set_view_stream(self, cam_id: str, stream_id: str | None) -> None:
        """Show ``stream_id`` for ``cam_id`` in the current view; None = Auto.

        The pick lasts until the view changes (page, grid or solo).
        """
        cam = next((c for c in self._cameras if c.id == cam_id), None)
        if cam is None:
            return
        if stream_id is not None and all(o.id != stream_id for o in cam.stream_options()):
            return
        if self._view_stream.get(cam_id) == stream_id:
            return
        if stream_id is None:
            self._view_stream.pop(cam_id, None)
        else:
            self._view_stream[cam_id] = stream_id
        logger.info("View stream for cam_id=%s: %s", cam_id, stream_id or "auto")
        if cam_id in self._native_surfaces:
            # A native overlay decodes its own stream: re-attach with the pick.
            self._release_native_surface(cam_id)
            self._native_fallback.discard(cam_id)
        self._assign_cameras()

    def _stream_for(self, cam: CameraConfig, use_sub: bool) -> str:
        picked = self._view_stream.get(cam.id)
        if picked is not None:
            return picked
        if self._scene_shown and self._scene is not None and self._scene.main_stream:
            use_sub = use_sub and cam.id not in self._scene.forward
        return SUB_STREAM if use_sub and cam.sub_url else MAIN_STREAM

    @property
    def page(self) -> int:
        return self._page

    @property
    def solo_camera_id(self) -> str | None:
        """The camera shown alone, or None while the grid shows."""
        return self._solo_camera_id

    @property
    def page_count(self) -> int:
        if self.solo or not self._placement_list:
            return 1
        return self._placement_list[-1].page + 1

    @property
    def capacity(self) -> int:
        """The most tiles a page can show: the grid's cells, or the one camera."""
        return 1 if self._solo_camera_id is not None else self._rows * self._cols

    @property
    def visible_count(self) -> int:
        """Cameras shown right now."""
        return len(self._page_cameras())

    def placements(self) -> list[Placement]:
        """Every camera's tile, in wall order, for the current grid (smart
        streams' are ``smart_places``)."""
        return [p for p in self._placement_list if not is_smart(p.cam_id)]

    def tile_placements(self) -> list[Placement]:
        """``placements`` with the smart streams' tiles among them."""
        return list(self._placement_list)

    def desktop_demand(self) -> list[str]:
        """Cameras the backend must decode for this wall: those visible in a
        cell that is not drawn by a native overlay (which decodes on its own).
        Hidden pages are not decoded. An opened SMARTV names its cameras, and
        until they are known those shown before it: none stops to start again."""
        cameras = self._page_cameras()
        if self.smart_open is not None and not self._scene_shown:
            wanted = self._scene.cameras if self._scene is not None else self._demand_before
            cameras = [self._cam_by_id[i] for i in wanted if i in self._cam_by_id]
        return sorted(
            cam.id
            for cam in cameras
            if cam.id not in self._native_surfaces and cam.id not in self._no_sub_ids
        )

    def page_demand(self, page: int) -> list[str]:
        """Cameras ``page`` decodes once shown. Decoding them shortly before
        an automatic page change lets that page open on current pictures.
        None in solo view, or while native overlays draw this wall (they
        decode on their own once attached)."""
        if self.solo or self._native_surfaces:
            return []
        return sorted(p.cam_id for p in self.placements() if p.page == page)

    def _publish_demand(self) -> None:
        demand = tuple(self.desktop_demand())
        smart = (*self.smart_demand(), self.smart_open, self.smart_made, *self.smart_kept())
        if (demand, smart) != (self._demand, self._smart_demand):
            self._demand, self._smart_demand = demand, smart
            self.view_demand_changed.emit(list(demand))

    @property
    def has_native_surfaces(self) -> bool:
        """True while any visible cell is drawn by a native overlay window."""
        return bool(self._native_surfaces)

    def _page_tile_ids(self) -> list[str]:
        """The tiles shown, cameras and smart streams, one per cell in order."""
        if self._solo_smart_id is not None:
            return self._scene_ids() or [self._solo_smart_id]
        if self._solo_camera_id is not None:
            return [self._solo_camera_id] if self._solo_camera_id in self._cam_by_id else []
        return [p.cam_id for p in self._placement_list if p.page == self._page]

    def _page_cameras(self) -> list[CameraConfig]:
        """Only the cameras among them."""
        return [self._cam_by_id[i] for i in self._page_tile_ids() if i in self._cam_by_id]

    def _update_placements(self) -> None:
        self._placement_list = self._tiles_for_grid(self._rows, self._cols)
        self._placements = {p.cam_id: p for p in self._placement_list}

    def placements_for_grid(self, rows: int, cols: int) -> list[Placement]:
        """Every camera's tile as this wall lays it out in ``rows`` x ``cols``,
        changing nothing (``placements`` is this for the current grid). While
        one camera is shown alone the wall is 1x1; this gives its grid's."""
        return [p for p in self._tiles_for_grid(rows, cols) if not is_smart(p.cam_id)]

    def _tiles_for_grid(self, rows: int, cols: int) -> list[Placement]:
        """Cameras' and smart streams' tiles together."""
        order, spans = self._layout_order_spans()
        saved = {tile_id: (at.page, at.row, at.col) for tile_id, at in self._saved_places() if at}
        return restore(order, saved, spans, rows, cols)

    def _saved_places(self) -> list[tuple[str, WallPosition | None]]:
        """Every tile and its saved place, in wall order, those without last."""
        tiles = [(c.id, c.wall_position) for c in self._cameras]
        if self._smart:
            tiles += [(tile_id, tile.wall_position) for tile_id, tile in self._smart.items()]
            tiles.sort(key=lambda t: (0, t[1].page, t[1].row, t[1].col) if t[1] else (1, 0, 0, 0))
        return tiles

    def _layout_order_spans(self) -> tuple[list[str], dict[str, Span]]:
        spans = {c.id: c.tile_span for c in self._cameras}
        spans |= {tile_id: tile.tile_span for tile_id, tile in self._smart.items()}
        return [tile_id for tile_id, _ in self._saved_places()], spans

    def _page_slots(self) -> list[Slot]:
        """Slots of the shown page: its tiles (in _page_cameras order), then
        one empty slot per free grid cell."""
        if self.solo:
            return [(0, 0, self._rows, self._cols)]
        return page_slots(self._placement_list, self._page, self._rows, self._cols)

    def _apply_geometry(self) -> None:
        """Lay the cell pool out as the shown page's slots (tiles may span
        several grid cells). Cells are reused, never recreated, here."""
        self._fit_cells()
        shown = len(self._scene_ids())
        if shown:
            for i, cell in enumerate(self._cells):
                self._grid.removeWidget(cell)
                cell.setVisible(i < shown)
            self._slot_geometry = []
            self._arrange_scene(glide=False)
            return
        slots = self._page_slots()[: len(self._cells)]
        if slots == self._slot_geometry:
            return
        for cell in self._cells:
            self._grid.removeWidget(cell)
        for i, cell in enumerate(self._cells):
            if i < len(slots):
                row, col, row_span, col_span = slots[i]
                self._grid.addWidget(cell, row, col, row_span, col_span)
                cell.setVisible(True)
            else:
                cell.setVisible(False)
        self._slot_geometry = slots
        self._grid.invalidate()
        self._grid.activate()

    # ------------------------------------------------------------------
    # Private helpers
    # ------------------------------------------------------------------

    def _new_cell(self, index: int) -> CellWidget:
        # Ours from the start: one without a parent becomes a window of its own
        # when it is shown before (or without) being put in the grid.
        cell = CellWidget(self)
        cell.setMinimumSize(*_CELL_MIN)
        cell.second_click = self._take_second_click
        cell.set_info_shown(self._tile_info_shown)
        cell.gpu_failed.connect(self._disable_gpu)
        cell.expand_requested.connect(self.cell_expand_requested)
        cell.single_click_requested.connect(self._on_cell_clicked)
        cell.smart_expand_requested.connect(self.smart_expand_requested)
        cell.smart_clicked.connect(self._on_smart_clicked)
        cell.smart_open_requested.connect(self.smart_open_requested)
        cell.smart_play_requested.connect(self.smart_play_requested)
        cell.add_camera_requested.connect(self.cell_add_camera_requested)
        cell.camera_drop_requested.connect(lambda cam_id, idx=index: self.drop_camera(cam_id, idx))
        cell.edit_requested.connect(self.cell_edit_requested)
        cell.ptz_requested.connect(self.cell_ptz_requested)
        cell.picture_health_requested.connect(self.cell_picture_health_requested)
        cell.bookmark_requested.connect(self.cell_bookmark_requested)
        cell.talk_requested.connect(self.cell_talk_requested)
        cell.remove_requested.connect(self.cell_remove_requested)
        cell.find_requested.connect(self.cell_find_requested)
        cell.stream_requested.connect(self.set_view_stream)
        cell.audio_toggle_requested.connect(self.listen_toggled)
        cell.plugin_drawings_toggle_requested.connect(self.plugin_drawings_toggled)
        cell.plugin_counts_toggle_requested.connect(self.plugin_counts_toggled)
        cell.motion_acknowledge_requested.connect(self.motion_acknowledge_requested)
        cell.tile_size_requested.connect(self.set_tile_size)
        cell.move_to_requested.connect(self.cell_move_requested)
        cell.set_move_targets(self._move_targets)
        cell.move_drag_started.connect(
            lambda cam_id, pos, c=cell: self._begin_layout_drag("move", cam_id, c, pos)
        )
        cell.resize_drag_started.connect(
            lambda cam_id, pos, c=cell: self._begin_layout_drag("resize", cam_id, c, pos)
        )
        cell.layout_drag_moved.connect(lambda pos, c=cell: self._update_layout_drag(c, pos))
        cell.layout_drag_finished.connect(lambda pos, c=cell: self._finish_layout_drag(c, pos))
        cell.external_drag_moved.connect(self._on_external_drag_moved)
        cell.external_drag_left.connect(self._external_linger.start)
        cell.set_empty_hint(self._empty_hint)
        cell.hide()  # _apply_geometry shows the cells a page uses
        return cell

    def _drop_cell(self, cell: CellWidget) -> None:
        """Gone now: a hidden-but-parented cell would linger (with its last
        frame) until the event loop runs deleteLater."""
        self._grid.removeWidget(cell)
        self._glide = [move for move in self._glide if move[0] is not cell]
        self._to_size = [one for one in self._to_size if one[0] is not cell]
        self._held = [held for held in self._held if held is not cell]
        cell.release_gpu_surface()
        cell.hide()
        cell.setParent(None)
        cell.deleteLater()

    def _match_cells(self, count: int) -> None:
        """A SMARTV laid out has a cell per camera, more than its 1x1 grid."""
        while len(self._cells) < count:
            self._cells.append(self._new_cell(len(self._cells)))
        while len(self._cells) > count:
            self._drop_cell(self._cells.pop())

    def _rebuild_cells(self) -> None:
        """Tear down and recreate the grid of CellWidgets."""
        # Clear old stretch factors so removed rows/cols stop consuming space.
        for r in range(self._stretch_rows):
            self._grid.setRowStretch(r, 0)
        for c in range(self._stretch_cols):
            self._grid.setColumnStretch(c, 0)

        # Frame readers are independent of CellWidgets. Keep them alive while
        # rebuilding the visible grid so layout and solo-mode changes do not
        # throw away already-warmed hidden-page streams.
        self._fps_state.clear()

        # A camera that keeps the same cell index in the new layout (e.g. a
        # grid geometry change that doesn't reorder the page) must keep its
        # native session alive — releasing/reattaching tears down the
        # backend GStreamer pipeline and stalls that stream for seconds on
        # X11. self._rows/_cols/_page already reflect the new geometry here,
        # so _page_cameras() predicts the post-rebuild assignment.
        next_cell = {
            tile_id: i for i, tile_id in enumerate(self._page_tile_ids()) if not is_smart(tile_id)
        }
        preserved_surfaces: dict[str, NativeViewerSurface] = {}
        for cam_id, surface in list(self._native_surfaces.items()):
            if next_cell.get(cam_id) == self._cell_by_cam_id.get(cam_id):
                preserved_surfaces[cam_id] = surface
                # Orphan now so the old CellWidget's teardown below does not
                # cascade-delete it as a child widget.
                surface.setParent(None)
            else:
                self._release_native_surface(cam_id)
        self._native_fallback.clear()
        self._no_sub_ids.clear()
        self._cell_by_cam_id.clear()
        self._cell_by_smart.clear()

        for widget in self._cells:
            self._drop_cell(widget)
        self._cells.clear()
        self._slot_geometry = []

        for i in range(max(self._rows * self._cols, len(self._scene_ids()))):
            self._cells.append(self._new_cell(i))

        # Reattach preserved surfaces to their (same-index) new cell. This is
        # a pure Qt reparent — no viewer.detach/viewer.attach call — so the
        # backend pipeline keeps running uninterrupted.
        for cam_id, surface in preserved_surfaces.items():
            idx = next_cell[cam_id]
            self._cells[idx].attach_native_surface(surface)
            self._cell_by_cam_id[cam_id] = idx

        # Row/col stretch controlled by auto_fit flag
        stretch = 1 if self._auto_fit else 0
        for r in range(self._rows):
            self._grid.setRowStretch(r, stretch)
        for c in range(self._cols):
            self._grid.setColumnStretch(c, stretch)

        self._stretch_rows = self._rows
        self._stretch_cols = self._cols
        self._apply_geometry()

    def _assign_cameras(self) -> None:
        """Map the current page and keep every other page warm at low FPS."""
        cap = self._rows * self._cols
        page_tiles = self._page_tile_ids()
        scene = bool(self._scene_ids())
        self._match_cells(max(cap, len(page_tiles)))
        self._apply_geometry()
        page_cams = self._page_cameras()
        editable = self._layout_editable()
        grid = (self._rows, self._cols)
        # Every grid preset prefers substreams. Only an explicitly expanded
        # camera uses main; selecting a 1x1 grid must not promote every camera.
        use_sub = self._solo_camera_id is None

        logger.debug(
            "Assigning cameras: page=%d, cam_count=%d, use_sub=%s",
            self._page,
            len(page_cams),
            use_sub,
        )
        # Empty grid slots cost nothing.  Base the preview rate on cameras that
        # are actually visible, not the preset's theoretical capacity (for
        # example, the default 4x8 layout with only 16 cameras).
        self._shown_count, self._single_view = (
            len(page_tiles),
            (cap <= 1 or self.solo) and not scene,
        )
        target_fps = self._target_ui_fps(self._shown_count, single_view=self._single_view)
        # Sample at twice the delivery rate.  This avoids phase-locking a 15
        # FPS producer to a 15 FPS GUI timer and accidentally rendering every
        # other frame, while the reader remains the actual FPS limiter.
        self._render_timer.setInterval(max(8, round(500.0 / target_fps)))
        self._pending_frames.clear()
        self._smart_pending.clear()
        self._to_fill.clear()

        current_ids = set(self._cam_by_id)

        # A removed camera is the only reason a warm reader should be stopped.
        for cam_id in list(self._readers.keys()):
            if cam_id not in current_ids:
                logger.debug("Stopping frame reader for removed cam_id=%s", cam_id)
                self._readers[cam_id].stop()
                del self._readers[cam_id]
                self._streaming_ids.discard(cam_id)
                self._fps_state.pop(cam_id, None)

        next_cell = {i: at for at, i in enumerate(page_tiles) if i in self._cam_by_id}
        for cam_id in list(self._native_surfaces.keys()):
            # A surface is a child of its cell, so a camera that moves to
            # another cell must re-attach there instead of keeping video in
            # the cell that now shows a different camera.
            if (
                scene
                or cam_id not in next_cell
                or next_cell[cam_id] != self._cell_by_cam_id.get(cam_id)
            ):
                self._release_native_surface(cam_id)
                self._streaming_ids.discard(cam_id)
                self._fps_state.pop(cam_id, None)
        # Cameras that fell back last cycle: reset so we re-probe fresh.
        self._native_fallback = {cid for cid in self._native_fallback if cid in next_cell}

        self._no_sub_ids = set()

        # Configure every camera for the economical sub stream in the wall.
        # In explicit solo mode only the selected camera is
        # promoted to main quality; hidden cameras remain warm on sub quality.
        self._request_streams()

        # Assign cameras to cells
        self._cell_by_cam_id.clear()
        self._cell_by_smart.clear()
        # A SMARTV opened large may hide its cameras' names; every other view
        # shows them.
        names = not scene or self._scene is None or self._scene.show_names
        for i, cell in enumerate(self._cells):
            cell.set_name_shown(names)
            tile_id = page_tiles[i] if i < len(page_tiles) else ""
            if tile_id in self._smart:
                self._assign_smart(i, self._smart[tile_id], editable)
                continue
            cam = self._cam_by_id.get(tile_id)
            if cam is not None and (cell.camera is None or cell.camera.id != cam.id):
                # Coming into view: what it held is old, and it opens afresh.
                held = self._analysed.get(cam.id)
                if held is not None:
                    held.clear()
            cell.set_camera(cam)
            if cam is None:
                cell.set_layout_state(False, (1, 1), grid)
                continue
            placement = self._placements.get(cam.id)
            span = placement.span if placement is not None else (1, 1)
            cell.set_layout_state(editable, span, grid)
            cell.set_stream_choice(self._view_stream.get(cam.id))
            self._cell_by_cam_id[cam.id] = i
            cell.set_status(self._status_by_id.get(cam.id, CellStatus.CONNECTING))
            cell.set_motion(self._motion_ids.get(cam.id, ()))
            cell.set_motion_pending(cam.id in self._pending_motion_ids)
            marker = self._analytics_by_id.get(cam.id)
            cell.set_analytics(*(marker if marker is not None else (None, False)))
            backup = self._backup_by_id.get(cam.id)
            cell.set_backup(*(backup if backup is not None else (None, "")))
            cell.set_drawings(self._drawings_by_id.get(cam.id, []))
            cell.set_plugin_info(self._plugin_info_by_id.get(cam.id, TileInfo()))

            if cam.id in self._no_sub_ids:
                # No sub stream configured — show error overlay, no reader
                cell.set_status(CellStatus.NO_SUB)
                continue

            cell.set_stream_info(
                self._encoding_by_id.get(cam.id, "AUTO"), self._shown_fps.get(cam.id)
            )
            cell.set_audio(self._audio_state(cam.id))
            cached = self._last_frame_by_id.get(cam.id)
            if cached is not None and self._shows_analysed(cam.id):
                # This tile shows only pictures with their results: a cached one
                # would flash without its drawings.
                cached = None
            if cached is not None and scene and cell.needs_surface(cached[3]):
                self._to_fill.append(cam.id)
                cached = None
            if cached is not None:
                data, width, height, pixel_format = cached
                # The tile may have shown another camera: drawings match this one.
                cell.set_frame_identity(*self._frame_identities.get(cam.id, (0, 0, 0)))
                cell.update_frame(data, width, height, pixel_format)
                cell.set_status(self._status_by_id.get(cam.id, CellStatus.STREAMING))
                # An old picture until its decoder delivers, unless the page
                # was warmed and the picture is current.
                age = time.monotonic() - self._last_frame_at.get(cam.id, -math.inf)
                cell.set_refreshing(age > _FRESH_FRAME_S)

            # Prefer the native VideoOverlay path whenever the backend
            # reports it is available and the previous attempt did not
            # already fail.  Otherwise fall through to the raw-frame reader.
            if not scene and cam.id not in self._native_fallback and self._native_ready():
                if self._try_start_native(cam, cell):
                    continue
                # attach failed — remember so we don't retry on every reassign.
                self._native_fallback.add(cam.id)

            if cam.id in self._native_surfaces:
                # Already streaming natively — nothing to do.
                continue

        # Native surfaces cover only visible cells. All other cameras retain a
        # low-rate raw reader so their first frame is already cached when their
        # page becomes visible. Fallback-visible cameras run at wall FPS.
        native_ids = set(self._native_surfaces)
        visible_ids = set(next_cell)
        self._shown_ids = visible_ids
        desired_reader_ids = current_ids - native_ids
        for cam_id in list(self._readers):
            if cam_id not in desired_reader_ids:
                self._readers[cam_id].stop()
                del self._readers[cam_id]
                self._fps_state.pop(cam_id, None)

        self._run_camera_readers()
        self._retune()
        if self._to_fill:
            self._fill_timer.start()
        else:
            self._fill_timer.stop()
        self._publish_demand()

    def _request_streams(self) -> None:
        """Ask for the stream each camera shows now, on a change only. Never
        for a guest: the window with its tile chooses."""
        use_sub = self._solo_camera_id is None
        quality_cams = self._page_cameras() if not use_sub else self._cameras
        for quality_cam in quality_cams:
            target = self._stream_for(quality_cam, use_sub)
            if self._quality_by_id.get(quality_cam.id) == target:
                continue
            self._quality_by_id[quality_cam.id] = target
            self._shown_fps.pop(quality_cam.id, None)  # the other stream's rate
            logger.info("Stream switch for cam_id=%s: %s", quality_cam.id, target)
            # Another stream: pictures held from this one are no use to its
            # results, and a tile keeps what it shows until the new one matches.
            held = self._analysed.get(quality_cam.id)
            if held is not None:
                held.clear()
            self.camera_quality_requested.emit(quality_cam.id, target)

    def _run_camera_readers(self) -> None:
        """A reader for every camera no native overlay draws."""
        for cam in self._cam_by_id.values():
            if cam.id in self._native_surfaces:
                continue
            reader_fps = self._reader_fps(cam.id)
            if cam.id not in self._readers:
                logger.debug(
                    "Starting frame reader for cam_id=%s at %.1f FPS",
                    cam.id,
                    reader_fps,
                )
                reader = FrameReaderThread(cam.id, max_emit_fps=reader_fps)
                if hasattr(reader, "set_accept_nv12"):
                    reader.set_accept_nv12(self._gpu_enabled)
                self._connect_reader(reader)
                reader.start()
                self._readers[cam.id] = reader
            else:
                self._readers[cam.id].set_max_emit_fps(reader_fps)

    def _reader_fps(self, cam_id: str) -> float:
        if cam_id not in self._shown_ids:
            return float(self._preview_fps.hidden)
        target = self._target_ui_fps(self._shown_count, single_view=self._single_view)
        if self._scene_shown and self._scene is not None and cam_id in self._scene.cameras:
            # SMARTV is what is being watched: however many cameras it has,
            # they are as smooth as in a small wall.
            return max(target, self._target_ui_fps(1))
        return target

    def _retune(self) -> None:
        """Every running reader, and the paint tick, at the rate it needs now."""
        target = self._target_ui_fps(self._shown_count, single_view=self._single_view)
        fastest = max([target, *(self._reader_fps(i) for i in self._scene_ids())])
        if any(tile.playing and i in self._cell_by_smart for i, tile in self._smart.items()):
            fastest = max(fastest, self._target_ui_fps(1))
        self._render_timer.setInterval(max(8, round(500.0 / fastest)))
        for cam_id, reader in self._readers.items():
            reader.set_max_emit_fps(self._reader_fps(cam_id))
        self._run_smart_readers()

    # ------------------------------------------------------------------
    # Layout editing: drag a tile to swap/move it, drag its corner to resize
    # ------------------------------------------------------------------

    def set_empty_slot_hint(self, hint: str) -> None:
        """What empty slots say under "Empty Slot"."""
        self._empty_hint = hint
        for cell in self._cells:
            cell.set_empty_hint(hint)

    def set_layout_editing_enabled(self, enabled: bool) -> None:
        """Allow moving and resizing tiles with the mouse (default on)."""
        if enabled == self._layout_editing_enabled:
            return
        self._layout_editing_enabled = enabled
        self._end_layout_drag()
        self._assign_cameras()

    def _layout_editable(self) -> bool:
        return self._layout_editing_enabled and not self.solo and self._rows * self._cols > 1

    @property
    def layout_drag_active(self) -> bool:
        return self._layout_drag is not None

    def drop_camera(self, cam_id: str, slot_index: int) -> None:
        """A camera dropped on a slot (from the sidebar): swap it with the
        slot's camera, or move it into an empty slot."""
        self._end_external_preview()
        if not self._layout_editable():
            return
        if cam_id not in self._placements:
            # Shown by another window: it comes here.
            arrival = self.arrival_result(cam_id, slot_index)
            if arrival is not None:
                logger.info(
                    "Camera arrives: cam_id=%s from %s, partner=%s",
                    cam_id,
                    arrival.origin,
                    arrival.partner,
                )
                self.camera_arrival_requested.emit(
                    cam_id, arrival.placements, arrival.spans, arrival.page, arrival.partner
                )
            return
        result = self._move_result(cam_id, slot_index)
        if result is not None and result.changed:
            self._request_layout(result)

    # ------------------------------------------------------------------
    # Cameras moving between windows
    # ------------------------------------------------------------------

    def set_move_targets(self, targets: Sequence[tuple[str, str]]) -> None:
        """Other windows a tile can go to, as (key, label): offered in each
        tile's "Move to" menu (``cell_move_requested``). With any, a tile
        dragged out of this window becomes a drag other windows accept."""
        self._move_targets = list(targets)
        for cell in self._cells:
            cell.set_move_targets(self._move_targets)

    def set_arrivals(self, lookup: ArrivalLookup | None) -> None:
        """How to name cameras other windows show, so one can be dropped here."""
        self._arrivals = lookup

    def _arrival(self, cam_id: str) -> tuple[str, str] | None:
        if cam_id in self._placements or self._arrivals is None:
            return None
        return self._arrivals(cam_id)

    def arrival_result(self, cam_id: str, slot_index: int | None) -> _LayoutResult | None:
        """This wall with ``cam_id`` (shown by another window) added: on a
        tile it swaps with it (taking that tile's place and size; the tile's
        camera goes where ``cam_id`` was), on an empty slot it takes that cell,
        and with no slot it takes the first free cell (a new page if none)."""
        known = self._arrival(cam_id)
        if known is None:
            return None
        origin = known[1]
        spans = self._layout_order_spans()[1]
        page_tiles = self._page_tile_ids()
        if slot_index is not None and not 0 <= slot_index < len(self._slot_geometry):
            return None
        if slot_index is not None and slot_index < len(page_tiles):
            target = page_tiles[slot_index]
            if (
                self.keeps_a_camera
                and is_smart(cam_id)
                and [c.id for c in self._cameras] == [target]
            ):
                return None  # a swap would take the last one
            placements = [
                replace(p, cam_id=cam_id) if p.cam_id == target else p for p in self._placement_list
            ]
            spans[cam_id] = spans.pop(target, (1, 1))
            return self._layout_result(placements, spans, cam_id, partner=target, origin=origin)
        spans[cam_id] = (1, 1)
        if slot_index is None:
            saved = {p.cam_id: (p.page, p.row, p.col) for p in self._placement_list}
            order = [p.cam_id for p in self._placement_list] + [cam_id]
            placements = restore(order, saved, spans, self._rows, self._cols)
        else:
            row, col = self._slot_geometry[slot_index][:2]
            order = move_to_cell(self._placement_list, cam_id, self._page, row, col, self._cols)
            placements = pack(order, spans, self._rows, self._cols)
        return self._layout_result(placements, spans, cam_id, origin=origin)

    def _drag_leaves_window(self, global_pos: QPoint) -> bool:
        """The pointer left this wall's window while other windows could take
        the tile."""
        if not self._move_targets:
            return False
        window = self.window()
        return not window.rect().contains(window.mapFromGlobal(global_pos))

    def _carry_drag_out(self, drag: _LayoutDrag) -> None:
        """The dragged tile left this window: go on as a drag and drop that
        any window's tiles accept (the desktop carries it between windows,
        which also works where windows cannot see each other's places).
        Dropped back here, it is an ordinary move."""
        cam_id, source = drag.cam_id, drag.source
        pixmap: QPixmap | None = None
        if source is not None and source.width() > 0:
            pixmap = source.grab().scaledToWidth(
                _DRAG_OUT_PIXMAP_W, Qt.TransformationMode.SmoothTransformation
            )
        self._end_layout_drag()
        if source is not None:
            source.cancel_layout_gesture()
        logger.info("Tile drag leaves the window: cam_id=%s", cam_id)
        self._start_drag_out(cam_id, pixmap)

    def _start_drag_out(self, cam_id: str, pixmap: QPixmap | None) -> None:
        mime = QMimeData()
        mime.setText(f"{CAMERA_MIME_PREFIX}{cam_id}")
        qdrag = QDrag(self)
        qdrag.setMimeData(mime)
        if pixmap is not None and not pixmap.isNull():
            qdrag.setPixmap(pixmap)
            qdrag.setHotSpot(QPoint(pixmap.width() // 2, pixmap.height() // 2))
        qdrag.exec(Qt.DropAction.MoveAction)

    def set_tile_size(self, cam_id: str, row_span: int, col_span: int) -> None:
        """Resize ``cam_id``'s tile; later tiles reflow and may change page."""
        if not self._layout_editable() or cam_id not in self._placements:
            return
        span = clamp_span((row_span, col_span), self._rows, self._cols)
        result = self._resize_result(cam_id, span)
        if result.changed:
            self._request_layout(result)

    def _request_layout(self, result: _LayoutResult) -> None:
        logger.info("Wall layout edit: cam_id=%s lands on page %d", result.cam_id, result.page)
        self.layout_edit_requested.emit(result.placements, result.spans, result.page)

    def _resize_result(self, cam_id: str, span: Span) -> _LayoutResult:
        """Give ``cam_id`` a new size and pack the wall densely again: tiles
        fill the space a smaller tile frees, or move on for a larger one."""
        order = [p.cam_id for p in self._placement_list]
        spans = self._layout_order_spans()[1]
        spans[cam_id] = span
        return self._layout_result(pack(order, spans, self._rows, self._cols), spans, cam_id)

    def _move_result(self, cam_id: str, slot_index: int) -> _LayoutResult | None:
        if cam_id not in self._placements or not 0 <= slot_index < len(self._slot_geometry):
            return None
        page_tiles = self._page_tile_ids()
        if slot_index < len(page_tiles):
            target = page_tiles[slot_index]
            if target == cam_id:
                return None
            spans = self._layout_order_spans()[1]
            placements, spans = swap(self._placement_list, spans, cam_id, target)
            return self._layout_result(placements, spans, cam_id, partner=target)
        row, col = self._slot_geometry[slot_index][:2]
        order = move_to_cell(self._placement_list, cam_id, self._page, row, col, self._cols)
        spans = self._layout_order_spans()[1]
        return self._layout_result(pack(order, spans, self._rows, self._cols), spans, cam_id)

    def _layout_result(
        self,
        placements: list[Placement],
        spans: dict[str, Span],
        cam_id: str,
        partner: str | None = None,
        origin: str | None = None,
    ) -> _LayoutResult:
        by_id = {p.cam_id: p for p in placements}
        changed = placements != self._placement_list or spans != self._layout_order_spans()[1]
        landing = by_id[cam_id].page
        notes: list[str] = []
        if landing != self._page:
            notes.append(f"{self._camera_name(cam_id)} moves to page {landing + 1}")
        if origin is not None and partner is not None:
            notes.append(f"{self._camera_name(partner)} goes to {origin}")
        before = set(self._page_tile_ids())
        after = {p.cam_id for p in placements if p.page == self._page}
        left = sorted(before - after - {cam_id} - ({partner} if origin else set()))
        if left:
            pages = {by_id[i].page for i in left}
            where = "the next page" if pages == {self._page + 1} else "other pages"
            notes.append(f"{_cameras_move(len(left))} to {where}")
        arrived = len(after - before - {cam_id})
        if arrived:
            notes.append(f"{_cameras_move(arrived)} onto this page")
        return _LayoutResult(
            placements=placements,
            spans=spans,
            cam_id=cam_id,
            page=landing,
            changed=changed,
            partner=partner,
            notes=notes,
            origin=origin,
        )

    def _slot_rect(self, slot: Slot) -> QRect:
        row, col, row_span, col_span = slot
        first = self._grid.cellRect(row, col)
        last = self._grid.cellRect(row + row_span - 1, col + col_span - 1)
        return first.united(last)

    def _slot_at(self, pos: QPoint) -> int | None:
        for i, slot in enumerate(self._slot_geometry):
            if self._slot_rect(slot).contains(pos):
                return i
        return None

    def _span_at(self, cam_id: str, pos: QPoint) -> Span:
        """Tile size whose bottom-right corner is the grid cell under ``pos``
        (clamped to the grid); the tile's top-left stays put."""
        placement = self._placements[cam_id]
        row = max(
            [r for r in range(self._rows) if self._grid.cellRect(r, 0).top() <= pos.y()],
            default=0,
        )
        col = max(
            [c for c in range(self._cols) if self._grid.cellRect(0, c).left() <= pos.x()],
            default=0,
        )
        return (
            max(1, min(row - placement.row + 1, self._rows - placement.row)),
            max(1, min(col - placement.col + 1, self._cols - placement.col)),
        )

    def _begin_layout_drag(
        self, kind: str, cam_id: str, source: CellWidget | None, global_pos: QPoint
    ) -> None:
        if not self._layout_editable():
            return
        if cam_id not in self._placements and (kind != "external" or self._arrival(cam_id) is None):
            return
        if self._layout_drag is not None:
            self._end_layout_drag()
        self._layout_drag = _LayoutDrag(kind, cam_id, source)
        self._overlay.setGeometry(self.rect())
        self._overlay.show()
        self._overlay.raise_()
        if kind != "external":
            self.grabKeyboard()  # Esc cancels
        self._update_layout_drag(source, global_pos)

    def _update_layout_drag(
        self, source: CellWidget | None, global_pos: QPoint, *, button_held: bool = True
    ) -> None:
        drag = self._layout_drag
        if drag is None or drag.source is not source:
            return
        drag.last_pos = global_pos
        pos = self.mapFromGlobal(global_pos)
        if drag.kind == "resize":
            span = self._span_at(drag.cam_id, pos)
            drag.result = self._resize_result(drag.cam_id, span)
        else:
            if button_held and drag.kind == "move" and self._drag_leaves_window(global_pos):
                self._carry_drag_out(drag)
                return
            slot = self._slot_at(pos) if self.rect().contains(pos) else None
            if slot is None:
                drag.result = None
            elif drag.cam_id in self._placements:
                drag.result = self._move_result(drag.cam_id, slot)
            else:
                drag.result = self.arrival_result(drag.cam_id, slot)
            self._track_page_edge(drag, pos)
        self._overlay.set_preview(self._build_preview(drag, pos))

    # A tile held at the left or right edge goes to the page on that side.

    def _edge_at(self, pos: QPoint) -> int:
        """-1/+1 when ``pos`` is at the left/right edge and a page lies there."""
        if not 0 <= pos.y() < self.height():
            return 0
        if pos.x() < _PAGE_EDGE_PX and self._page > 0:
            return -1
        if pos.x() >= self.width() - _PAGE_EDGE_PX and self._page < self.page_count - 1:
            return 1
        return 0

    def _track_page_edge(self, drag: _LayoutDrag, pos: QPoint) -> None:
        edge = self._edge_at(pos)
        if edge == drag.edge:
            return
        drag.edge = edge
        if edge:
            self._page_flip.start()
        else:
            self._page_flip.stop()

    def _flip_page_under_drag(self) -> None:
        drag = self._layout_drag
        if drag is None or not drag.edge:
            return
        page = max(0, min(self._page + drag.edge, self.page_count - 1))
        if page == self._page:
            return
        self._page = page
        self._view_stream.clear()
        self._assign_cameras()
        if drag.kind != "external" and QWidget.mouseGrabber() is not self:
            # The dragged tile's cell now shows another camera (or none) and
            # stops following the mouse: the wall carries the drag on.
            self.grabMouse(QCursor(Qt.CursorShape.ClosedHandCursor))
        self._overlay.raise_()
        logger.debug("Drag of cam_id=%s shows page %d", drag.cam_id, page)
        self.drag_page_changed.emit(page)
        drag.edge = 0  # held there still: the next page follows after a pause
        self._update_layout_drag(drag.source, drag.last_pos, button_held=False)

    def mouseMoveEvent(self, event: QMouseEvent) -> None:
        drag = self._layout_drag
        if drag is not None and QWidget.mouseGrabber() is self:
            self._update_layout_drag(drag.source, event.globalPosition().toPoint())
            event.accept()
            return
        super().mouseMoveEvent(event)

    def mouseReleaseEvent(self, event: QMouseEvent) -> None:
        drag = self._layout_drag
        if (
            drag is not None
            and QWidget.mouseGrabber() is self
            and event.button() == Qt.MouseButton.LeftButton
        ):
            self._finish_layout_drag(drag.source, event.globalPosition().toPoint())
            event.accept()
            return
        super().mouseReleaseEvent(event)

    def _finish_layout_drag(self, source: CellWidget | None, global_pos: QPoint) -> None:
        drag = self._layout_drag
        if drag is None or drag.source is not source:
            return
        self._update_layout_drag(source, global_pos, button_held=False)
        result = drag.result
        self._end_layout_drag()
        if result is not None and result.changed:
            self._request_layout(result)

    def _end_layout_drag(self) -> None:
        self._external_linger.stop()
        self._page_flip.stop()
        if self._layout_drag is None:
            return
        self._layout_drag = None
        if QWidget.keyboardGrabber() is self:
            self.releaseKeyboard()
        if QWidget.mouseGrabber() is self:
            self.releaseMouse()
        self._overlay.set_preview(None)
        self._overlay.hide()

    def _on_external_drag_moved(self, cam_id: str, global_pos: QPoint) -> None:
        self._external_linger.stop()
        drag = self._layout_drag
        if drag is None:
            self._begin_layout_drag("external", cam_id, None, global_pos)
        elif drag.kind == "external" and drag.cam_id == cam_id:
            self._update_layout_drag(None, global_pos)

    def _end_external_preview(self) -> None:
        if self._layout_drag is not None and self._layout_drag.kind == "external":
            self._end_layout_drag()

    def _build_preview(self, drag: _LayoutDrag, pos: QPoint) -> _Preview:
        result = drag.result
        placements = result.placements if result is not None else self._placement_list
        tiles: list[_PreviewTile] = []
        for p in placements:
            if p.page != self._page:
                continue
            role = "other"
            if p.cam_id == drag.cam_id:
                role = "active"
            elif result is not None and p.cam_id == result.partner:
                role = "partner"
            size = (
                f"{p.col_span} × {p.row_span}" if drag.kind == "resize" and role == "active" else ""
            )
            tiles.append(
                _PreviewTile(self._slot_rect(p.slot), self._camera_name(p.cam_id), role, size)
            )
        empty = [
            self._slot_rect(slot)
            for slot in page_slots(placements, self._page, self._rows, self._cols)[len(tiles) :]
        ]
        name = self._camera_name(drag.cam_id)
        ghost = None if drag.kind == "resize" else (pos, name)
        if drag.kind == "resize":
            span = result.spans[drag.cam_id] if result is not None else (1, 1)
            parts = [f"{name}: {span[1]} × {span[0]}"]
        elif result is None:
            parts = ["Drop on a tile to swap, or on an empty slot to move"]
        elif result.origin is not None:
            parts = [f"Move {name} here from {result.origin}"]
        elif result.partner is not None:
            parts = [f"Swap {name} ↔ {self._camera_name(result.partner)}"]
        else:
            parts = [f"Move {name} here"]
        if result is not None:
            parts += result.notes
        edges: list[_EdgeHint] = []
        if drag.kind != "resize":
            if drag.edge:
                parts.append(f"Hold to show page {self._page + drag.edge + 1}")
            if self._page > 0:
                edges.append(_EdgeHint(-1, f"Page {self._page}", drag.edge < 0))
            if self._page < self.page_count - 1:
                edges.append(_EdgeHint(1, f"Page {self._page + 2}", drag.edge > 0))
        if drag.kind != "external":
            parts.append("Esc to cancel")
        return _Preview(tiles, empty, ghost, "  ·  ".join(parts), edges)

    def _camera_name(self, cam_id: str) -> str:
        if cam_id in self._smart:
            return self._smart[cam_id].name
        cam = self._cam_by_id.get(cam_id)
        if cam is None:
            known = self._arrival(cam_id)
            return known[0] if known is not None else "Camera"
        return cam.name or "Camera"

    def keyPressEvent(self, event: QKeyEvent) -> None:
        if self._layout_drag is not None and event.key() == Qt.Key.Key_Escape:
            self._end_layout_drag()
            event.accept()
            return
        super().keyPressEvent(event)

    def _on_cell_clicked(self, cam_id: str) -> None:
        large = self.solo
        self.cell_single_click.emit(cam_id)
        self._click_closed = large and not self.solo

    def _on_smart_clicked(self, tile_id: str) -> None:
        large = self.solo
        self.smart_clicked.emit(tile_id)
        self._click_closed = large and not self.solo

    def _take_second_click(self) -> bool:
        """Whether a double-click's second click is to do nothing: its first
        closed the large tile, and this one hits whatever was underneath."""
        closed, self._click_closed = self._click_closed, False
        return closed

    def _fit_cells(self) -> None:
        """Size the grid so each cell is _CELL_ASPECT, centred in the wall.

        In solo view the one tile spans the whole grid, so it is the tile
        that keeps the shape."""
        rows, cols = (1, 1) if self.solo else (self._rows, self._cols)
        width = self.width() - 2 * _GRID_MARGIN - (cols - 1) * _GRID_SPACING
        height = self.height() - 2 * _GRID_MARGIN - (rows - 1) * _GRID_SPACING
        if width <= 0 or height <= 0:
            return
        cell_w = min(width / cols, height / rows * _CELL_ASPECT)
        spare_w = max(0, round(width - cell_w * cols))
        spare_h = max(0, round(height - cell_w / _CELL_ASPECT * rows))
        left, top = spare_w // 2, spare_h // 2
        margins = (
            _GRID_MARGIN + left,
            _GRID_MARGIN + top,
            _GRID_MARGIN + spare_w - left,
            _GRID_MARGIN + spare_h - top,
        )
        current = self._grid.contentsMargins()
        if margins != (current.left(), current.top(), current.right(), current.bottom()):
            self._grid.setContentsMargins(*margins)

    def minimumSizeHint(self) -> QSize:  # noqa: N802
        hint = super().minimumSizeHint()
        m = self._grid.contentsMargins()
        spare_w = m.left() + m.right() - 2 * _GRID_MARGIN
        spare_h = m.top() + m.bottom() - 2 * _GRID_MARGIN
        return QSize(max(0, hint.width() - spare_w), max(0, hint.height() - spare_h))

    def showEvent(self, event: QShowEvent) -> None:
        super().showEvent(event)
        self._warm_smart_readers()

    def hideEvent(self, event: QHideEvent) -> None:
        super().hideEvent(event)  # another tab: a played SMARTV goes on
        self._warm_smart_readers()

    def resizeEvent(self, event: QResizeEvent) -> None:
        super().resizeEvent(event)
        self._fit_cells()
        self._arrange_scene(glide=False)
        if self._overlay.isVisible():
            self._overlay.setGeometry(self.rect())

    # ------------------------------------------------------------------
    # Native viewer helpers
    # ------------------------------------------------------------------

    def _ensure_viewer_client(self) -> NativeViewerClient | None:
        """Lazily construct the viewer client — never at import/test time."""
        if self._viewer_client is None:
            try:
                self._viewer_client = NativeViewerClient()
            except Exception as e:  # pragma: no cover — defensive
                logger.info("NativeViewerClient unavailable: %s", e)
                self._viewer_client = None
        return self._viewer_client

    def _native_ready(self) -> bool:
        """Return True if the backend reports the native viewer is usable."""
        if self._native_available is not None:
            return self._native_available
        client = self._ensure_viewer_client()
        if client is None:
            self._native_available = False
            return False
        try:
            self._native_available = client.is_available()
        except Exception as e:  # pragma: no cover — defensive
            logger.info("viewer.capabilities probe failed: %s", e)
            self._native_available = False
        return bool(self._native_available)

    def _try_start_native(self, cam: CameraConfig, cell: CellWidget) -> bool:
        """Attempt to install a native viewer surface for ``cam`` in ``cell``.

        Returns True when the surface has been installed (either ATTACHED
        immediately or PENDING until the cell is mapped).  Returns False
        only on a hard FAILED result from ``bind()`` — the caller must
        then fall back to the raw-frame reader path.
        """
        client = self._ensure_viewer_client()
        if client is None:
            return False
        surface = self._native_surfaces.get(cam.id)
        created = surface is None
        if surface is None:
            surface = NativeViewerSurface(client)
            cell.attach_native_surface(surface)
        # Native overlays decode independently of the SHM supervisor. Always
        # pass the resolved stream, including Auto's sub/main choice. bind()
        # preserves an unchanged session and rebinds when its stream changes,
        # even if a grid rebuild kept this camera in the same cell.
        stream = self._stream_for(cam, self._solo_camera_id is None)
        result = surface.bind(cam.id, stream)
        if result is BindResult.FAILED:
            # Hard error from the backend — tear the surface back out so
            # the legacy raw-frame path can own the cell instead.
            self._native_surfaces.pop(cam.id, None)
            cell.detach_native_surface()
            return False
        self._native_surfaces[cam.id] = surface
        if created:
            logger.info(
                "Native viewer surface installed for cam_id=%s (%s)",
                cam.id,
                result.value,
            )
        return True

    def _release_native_surface(self, cam_id: str) -> None:
        surface = self._native_surfaces.pop(cam_id, None)
        if surface is None:
            return
        cell = self._cell_for_cam_id(cam_id)
        if cell is not None:
            cell.detach_native_surface()
        else:
            surface.release()
            surface.setParent(None)
            surface.deleteLater()

    def _cell_for_cam_id(self, cam_id: str) -> CellWidget | None:
        idx = self._cell_by_cam_id.get(cam_id)
        if idx is None or idx >= len(self._cells):
            return None
        return self._cells[idx]

    def _connect_reader(self, reader: FrameReaderThread) -> None:
        if hasattr(reader, "identified_frame_ready"):
            reader.identified_frame_ready.connect(self._on_identified_frame_ready)
        else:
            reader.frame_ready.connect(self._on_frame_ready)

    def _disconnect_reader(self, reader: FrameReaderThread) -> None:
        if hasattr(reader, "identified_frame_ready"):
            reader.identified_frame_ready.disconnect(self._on_identified_frame_ready)
        else:
            reader.frame_ready.disconnect(self._on_frame_ready)

    def _on_identified_frame_ready(
        self,
        cam_id: str,
        data: bytes,
        width: int,
        height: int,
        pixel_format: str,
        seq: int,
        capture_us: int,
        observed_us: int = 0,
    ) -> None:
        if cam_id not in self._encoding_by_id:
            return
        self._frame_identities[cam_id] = (seq, capture_us, observed_us)
        self._on_frame_ready(cam_id, data, width, height, pixel_format)

    def _on_frame_ready(
        self, cam_id: str, data: bytes, width: int, height: int, pixel_format: str
    ) -> None:
        """Cache the latest frame; defer repeated pixmap uploads to one GUI tick."""
        if cam_id not in self._encoding_by_id:
            return  # Ignore a queued frame from a camera that was removed.
        if pixel_format.startswith("nv12:") and not self._gpu_enabled:
            return  # Ignore queued GPU frames after requesting RGB fallback.
        first_frame = cam_id not in self._last_frame_by_id
        self._last_frame_by_id[cam_id] = (data, width, height, pixel_format)
        self._last_frame_at[cam_id] = time.monotonic()
        if cam_id in self._down_ids:
            self._down_ids.discard(cam_id)
            self._resumed_at[cam_id] = self._last_frame_at[cam_id]
        self._status_by_id[cam_id] = CellStatus.STREAMING
        if cam_id not in self._streaming_ids:
            self._streaming_ids.add(cam_id)
            self.camera_status_changed.emit(cam_id, "streaming")

        cell_idx = self._cell_by_cam_id.get(cam_id)
        if cell_idx is None or cell_idx >= len(self._cells):
            return
        frame = (data, width, height, pixel_format)
        if self._hold_for_analysis(cam_id, frame):
            return
        if first_frame:
            # Do not leave a newly connected camera blank until the next tick.
            self._render_frame(cam_id, frame)
            return
        # Assignment replaces any frame that the GUI has not painted yet.
        # This is the backpressure boundary between decoder threads and Qt.
        self._pending_frames[cam_id] = frame

    def _disable_gpu(self) -> None:
        self._gpu_enabled = False
        for reader in (*self._readers.values(), *self._smart_readers.values()):
            if hasattr(reader, "set_accept_nv12"):
                reader.set_accept_nv12(False)
        for frames in (self._smart_frames, self._smart_pending):
            for tile_id in [i for i, frame in frames.items() if frame[3].startswith("nv12:")]:
                del frames[tile_id]
        # A queued/cached YUV frame must not re-enable a failed renderer.
        self._pending_frames = {
            key: value
            for key, value in self._pending_frames.items()
            if not value[3].startswith("nv12:")
        }
        self._last_frame_by_id = {
            key: value
            for key, value in self._last_frame_by_id.items()
            if not value[3].startswith("nv12:")
        }
        self._analysed.clear()
        for cell in self._cells:
            cell._gpu_disabled = True
            cell.release_gpu_surface()
            cell.update()

    def _flush_pending_frames(self) -> None:
        """Render at most one current frame per visible camera per timer pass."""
        smart, self._smart_pending = self._smart_pending, {}
        for tile_id, picture in smart.items():
            self._render_smart(tile_id, picture)
        if not self._pending_frames or (self._glide and self._held):
            return  # none, or ``_draw_moving`` takes them
        pending = self._pending_frames
        self._pending_frames = {}
        for cam_id in tuple(self._cell_by_cam_id):
            frame = pending.get(cam_id)
            if frame is not None and cam_id not in self._to_fill:
                self._render_frame(cam_id, frame)

    def _render_frame(
        self,
        cam_id: str,
        frame: tuple[bytes, int, int, str],
        identity: tuple[int, int, int] | None = None,
    ) -> None:
        """Upload one already-coalesced frame to its currently assigned cell."""
        cell_idx = self._cell_by_cam_id.get(cam_id)
        if cell_idx is None or cell_idx >= len(self._cells):
            return
        data, width, height, pixel_format = frame
        fps = self._update_fps(cam_id)
        if fps is not None:
            self._shown_fps[cam_id] = fps
        self._cells[cell_idx].set_stream_info(self._encoding_by_id.get(cam_id, "AUTO"), fps)
        if identity is None:
            identity = self._frame_identities.get(cam_id, (0, 0, 0))
        self._cells[cell_idx].set_frame_identity(*identity)
        self._cells[cell_idx].update_frame(data, width, height, pixel_format)
        self._cells[cell_idx].set_refreshing(False)

    def set_auto_fit(self, enabled: bool) -> None:
        """Toggle equal-stretch auto-fit mode for all grid cells."""
        if self._auto_fit == enabled:
            return
        self._auto_fit = enabled
        stretch = 1 if enabled else 0
        for r in range(self._rows):
            self._grid.setRowStretch(r, stretch)
        for c in range(self._cols):
            self._grid.setColumnStretch(c, stretch)
        self._grid.invalidate()

    def set_cell_status(self, cam_id: str, status: str) -> str:
        """Update the status of the cell showing the given camera, and return
        the status applied.

        While a camera recovers (its pictures resumed after it was shown as not
        streaming, less than ``_RECOVERY_GRACE_S`` ago), fresh pictures win: a
        poll saying otherwise is the backend's status lagging behind the
        reconnect, and showing it would flip the tile and the camera list
        between offline and live. A camera that was live and stops is shown as
        it is at once."""
        status = connection_status(status)
        if status != CellStatus.STREAMING and self._recovering(cam_id):
            status = CellStatus.STREAMING
        if status != CellStatus.STREAMING:
            self._down_ids.add(cam_id)
            if status != CellStatus.CONNECTING:  # opening again is not an outage
                self._shown_fps.pop(cam_id, None)
        self._status_by_id[cam_id] = status
        if status == CellStatus.STREAMING:
            self._streaming_ids.add(cam_id)
        else:
            self._streaming_ids.discard(cam_id)
            # Do not let a frame queued just before an outage repaint the cell
            # and change CellWidget's local state back to STREAMING.
            self._pending_frames.pop(cam_id, None)
        if cam_id in self._no_sub_ids:
            return status  # keep the NO_SUB overlay — don't let the poll override it
        cell = self._cell_for_cam_id(cam_id)
        if cell is not None:
            cell.set_status(status)
        return status

    def _recovering(self, cam_id: str) -> bool:
        """Pictures resumed after an outage, recently, and are still arriving."""
        now = time.monotonic()
        resumed = self._resumed_at.get(cam_id)
        last = self._last_frame_at.get(cam_id)
        return (
            resumed is not None
            and last is not None
            and now - resumed <= _RECOVERY_GRACE_S
            and now - last <= _FRESH_FRAME_S
        )

    def set_cell_recording(self, cam_id: str, state: str) -> None:
        """Update recording indicator on the cell showing the given camera."""
        cell = self._cell_for_cam_id(cam_id)
        if cell is not None:
            cell.set_recording(state)

    def set_pending_motion_cameras(self, camera_ids: set[str]) -> None:
        """Show pending activity by camera, including after page changes."""
        changed = self._pending_motion_ids ^ camera_ids
        self._pending_motion_ids = set(camera_ids)
        for cam_id in changed:
            cell = self._cell_for_cam_id(cam_id)
            if cell is not None:
                cell.set_motion_pending(cam_id in camera_ids)

    def set_motion_cameras(self, cameras: Mapping[str, Sequence[str]]) -> None:
        """Cameras with activity going on → its names ("Motion", "Car"):
        their tiles show them in the activity badge, one after another."""
        new = {cam_id: tuple(names) for cam_id, names in cameras.items() if names}
        changed = {
            cam_id
            for cam_id in set(self._motion_ids) | set(new)
            if self._motion_ids.get(cam_id) != new.get(cam_id)
        }
        self._motion_ids = new
        for cam_id in changed:
            cell = self._cell_for_cam_id(cam_id)
            if cell is not None:
                cell.set_motion(new.get(cam_id, ()))

    def set_analytics(self, markers: dict[str, tuple[str, bool]]) -> None:
        """Cameras an analytics plugin analyses: ``{camera_id: (tooltip line,
        running)}``. Their tiles show a marker beside the name."""
        changed = set(self._analytics_by_id) | set(markers)
        self._analytics_by_id = dict(markers)
        for cam_id in changed:
            cell = self._cell_for_cam_id(cam_id)
            if cell is not None:
                marker = markers.get(cam_id)
                cell.set_analytics(*(marker if marker is not None else (None, False)))

    def set_backup(self, marks: dict[str, tuple[str, str]]) -> None:
        """Cameras with a Cloud Backup plan: ``{camera_id: (state, tooltip
        line)}`` (``models.backup_status.backup_tile_marks``). Their tiles
        show the backup symbol beside the name."""
        if marks == self._backup_by_id:
            return
        changed = set(self._backup_by_id) | set(marks)
        self._backup_by_id = dict(marks)
        for cam_id in changed:
            cell = self._cell_for_cam_id(cam_id)
            if cell is not None:
                mark = marks.get(cam_id)
                cell.set_backup(*(mark if mark is not None else (None, "")))

    def set_drawings(
        self,
        drawings: dict[str, list[Drawing]],
        clock: dict[str, list[Drawing]] | None = None,
    ) -> None:
        """What analytics plugins draw over each camera's picture now.

        ``clock`` (default: the drawings) holds the results that decide which
        analysed picture a tile shows next: all layers of the plugins on the
        camera, also those not drawn here and results with nothing to draw.
        Only ``drawings`` are painted."""
        changed = set(self._drawings_by_id) | set(drawings) | set(self._clock_by_id)
        self._drawings_by_id = {cam_id: list(d) for cam_id, d in drawings.items()}
        self._clock_by_id = {
            cam_id: list(d) for cam_id, d in (drawings if clock is None else clock).items()
        }
        changed |= set(self._clock_by_id)
        for cam_id in changed:
            cell = self._cell_for_cam_id(cam_id)
            if cell is not None:
                cell.set_drawings(self._drawings_by_id.get(cam_id, []))
                self._show_analysed(cam_id)

    def set_plugin_info(self, info: dict[str, TileInfo]) -> None:
        """Each analysed camera's counts, key and buttons, on its own tile only."""
        changed = set(self._plugin_info_by_id) | set(info)
        self._plugin_info_by_id = dict(info)
        for cam_id in changed:
            cell = self._cell_for_cam_id(cam_id)
            if cell is not None:
                cell.set_plugin_info(info.get(cam_id, TileInfo()))

    def set_awaited_cameras(self, camera_ids: set[str]) -> None:
        """Cameras whose plugin is still starting and will draw on them: a tile
        opening now waits for it instead of showing plain video first."""
        self._awaited_ids = set(camera_ids)

    def set_plain_cameras(self, camera_ids: set[str]) -> None:
        """Cameras whose tile shows no drawings (its button): they play plain
        live video, and no pictures are held for them."""
        for cam_id in camera_ids - self._plain_ids:
            self._analysed.pop(cam_id, None)
        self._plain_ids = set(camera_ids)

    def set_tile_info_shown(self, shown: bool) -> None:
        """``ui.show_tile_info``: each tile's clock, codec and rate strip."""
        self._tile_info_shown = shown
        for cell in self._cells:
            cell.set_info_shown(shown)

    def set_drawings_on_analysed(self, enabled: bool) -> None:
        """``ui.drawings_on_analysed``: while a tile shows a plugin's
        drawings, show only the pictures the plugin analysed, each with its
        own drawings (the plugin's frame rate, behind live by its delay);
        off: live video, each drawing until the next."""
        if enabled == self._drawings_on_analysed:
            return
        self._drawings_on_analysed = enabled
        self._analysed.clear()  # the next picture shows live again

    def _shows_analysed(self, cam_id: str) -> bool:
        """Results are current for this camera and its tile shows their pictures."""
        return (
            self._drawings_on_analysed
            and cam_id not in self._plain_ids
            and (
                cam_id in self._awaited_ids
                or analysed_target(self._clock_by_id.get(cam_id, []), time.monotonic()) is not None
            )
        )

    def _hold_for_analysis(self, cam_id: str, frame: tuple[bytes, int, int, str]) -> bool:
        """Keep a picture of a camera a plugin analyses; True when the tile
        shows analysed pictures and this one waits for its result."""
        analysed = (
            self._analytics_by_id.get(cam_id, ("", False))[1]
            or bool(self._clock_by_id.get(cam_id))
            or cam_id in self._awaited_ids
        )
        if not self._drawings_on_analysed or not analysed or cam_id in self._plain_ids:
            self._analysed.pop(cam_id, None)
            self._pause_drawings(cam_id, False)
            self._wait_for_analysis(cam_id, False)
            return False
        pictures = self._analysed.setdefault(cam_id, AnalysedPictures())
        if pictures.size not in (None, frame[1:3]):
            # The stream asked for has arrived, seconds later: results have moved
            # on meanwhile, which must not read as their pictures being lost.
            pictures.clear()
        elif pictures.slow and pictures.came_back(self._frame_identities.get(cam_id, (0, 0, 0))):
            # Another tab was open: afresh, or it would play live until the next result.
            pictures.reopen()
        pictures.size = (frame[1], frame[2])
        pictures.add(self._frame_identities.get(cam_id, (0, 0, 0)), frame, len(frame[0]))
        target = analysed_target(self._clock_by_id.get(cam_id, []), time.monotonic())
        if target is not None:
            pictures.note_result(target)
        if target is None and cam_id in self._awaited_ids and not pictures.opened:
            # The app has just started: results are coming, not absent.
            now = time.monotonic()
            if pictures.starting_since is None:
                pictures.starting_since = now
            if now - pictures.starting_since < _PLUGIN_START_WAIT_S:
                self._wait_for_analysis(cam_id, True)
                return True
        if target is None:
            pictures.shown = None  # no current result: live video
            pictures.live_since = None
            pictures.opened = True
            self._pause_drawings(cam_id, False)
            self._wait_for_analysis(cam_id, False)
            return False
        # A result may be ahead of this tile's pictures (another stream).
        self._show_analysed(cam_id)
        if pictures.shown is not None and picture_gap_us(picture_time(target), pictures.shown) > (
            _ANALYSED_BEHIND_US
        ):
            # Results whose pictures are no longer held (too late, or too
            # large to keep): live video rather than a frozen picture. A slow
            # plugin's tile stays on its picture for the next result first.
            if not pictures.slow or time.monotonic() - pictures.shown_at > pictures.patience_s:
                pictures.shown = None
        # Live until the first analysed picture is found, then only those.
        if pictures.shown is None:
            # What results there are describe earlier pictures: over this one
            # their boxes would miss the vehicles. None for now, unless their
            # pictures never come (results too late to hold them for).
            now = time.monotonic()
            if pictures.live_since is None:
                pictures.live_since = now
            waiting = now - pictures.live_since < pictures.patience_s
            if waiting and not pictures.opened:
                # Opening a camera a plugin is drawing on: nothing yet rather than
                # plain video that then gains its drawings a moment later. A slow
                # plugin takes seconds: a still of the camera meanwhile.
                self._wait_for_analysis(cam_id, True)
                if (
                    pictures.slow
                    and not pictures.still
                    and now - pictures.live_since >= _STILL_AFTER_S
                ):
                    pictures.still = True
                    self._pause_drawings(cam_id, True)
                    self._render_frame(cam_id, frame)
                return True
            self._pause_drawings(cam_id, waiting)
            self._wait_for_analysis(cam_id, False)
            pictures.opened = True
            return False
        pictures.live_since = None
        self._pause_drawings(cam_id, False)
        return True

    def _wait_for_analysis(self, cam_id: str, waiting: bool) -> None:
        cell = self._cell_for_cam_id(cam_id)
        if cell is not None:
            cell.set_waiting_for_analysis(waiting)

    def _pause_drawings(self, cam_id: str, paused: bool) -> None:
        cell = self._cell_for_cam_id(cam_id)
        if cell is not None:
            cell.set_drawings_paused(paused)

    def _show_analysed(self, cam_id: str) -> None:
        """Show the picture the newest result describes, once it is held."""
        pictures = self._analysed.get(cam_id)
        if pictures is None:
            return
        ready = pictures.next_result(
            analysed_target(self._clock_by_id.get(cam_id, []), time.monotonic())
        )
        if ready is None:
            return
        target, frame = ready
        pictures.shown = picture_time(target)
        pictures.shown_at = time.monotonic()
        pictures.live_since = None
        pictures.opened = True
        self._pause_drawings(cam_id, False)
        self._wait_for_analysis(cam_id, False)
        self._pending_frames.pop(cam_id, None)
        # The result's own identity: every layer drawn for that picture matches.
        identity = (target.frame or 0, target.time_us or 0, target.observed_us or 0)
        self._render_frame(cam_id, cast("tuple[bytes, int, int, str]", frame), identity)

    def set_camera_audio(self, cam_id: str, audio: str | None) -> None:
        """The camera's audio track (``AAC``, …), or None: its tile shows a
        speaker only when it has one."""
        if audio:
            if self._audio_by_id.get(cam_id) == audio:
                return
            self._audio_by_id[cam_id] = audio
        elif self._audio_by_id.pop(cam_id, None) is None:
            return
        cell = self._cell_for_cam_id(cam_id)
        if cell is not None:
            cell.set_audio(self._audio_state(cam_id))

    def set_listening(self, cam_id: str | None) -> None:
        """The camera heard live right now (one for the whole app), or None."""
        if cam_id == self._listening:
            return
        previous, self._listening = self._listening, cam_id
        for changed in (previous, cam_id):
            if changed is not None and (cell := self._cell_for_cam_id(changed)) is not None:
                cell.set_audio(self._audio_state(changed))

    def has_audio(self, cam_id: str) -> bool:
        return cam_id in self._audio_by_id

    def visible_camera_ids(self) -> set[str]:
        """Cameras with a tile on screen in this wall (its shown page or the
        solo camera)."""
        return {cam.id for cam in self._page_cameras()}

    def _audio_state(self, cam_id: str) -> str:
        if cam_id not in self._audio_by_id:
            return AUDIO_NONE
        return AUDIO_ON if cam_id == self._listening else AUDIO_AVAILABLE

    def set_camera_codec(
        self, cam_id: str, codec: str, width: object = None, height: object = None
    ) -> None:
        """Update the detected codec (and input resolution, when known) label."""
        if not codec:
            return
        label = codec
        if isinstance(width, int) and isinstance(height, int) and width > 0 and height > 0:
            label = f"{codec} {width}×{height}"
        if self._encoding_by_id.get(cam_id) == label:
            return  # re-sent on every poll
        self._encoding_by_id[cam_id] = label
        cell = self._cell_for_cam_id(cam_id)
        if cell is not None:
            cell.set_stream_info(label, None)
            cell.update()

    def _sorted_cameras(self, cameras: list[CameraConfig]) -> list[CameraConfig]:
        def sort_key(cam: CameraConfig) -> tuple[int, int, int, int]:
            if cam.wall_position is None:
                return (1, 0, 0, 0)
            wp = cam.wall_position
            return (0, wp.page, wp.row, wp.col)

        return sorted(cameras, key=sort_key)

    def _update_fps(self, cam_id: str) -> float | None:
        now = time.monotonic()
        last = self._fps_state.get(cam_id)
        if last is None:
            self._fps_state[cam_id] = (now, 0.0, now)
            return None

        last_ts, smoothed, last_emit = last
        dt = now - last_ts
        if dt <= 0.001:
            return None

        if dt > 2.0:
            # Stream resumed after a pause; keep previous UI value until new stable samples.
            self._fps_state[cam_id] = (now, smoothed, last_emit)
            return None

        # Time-based low-pass filter (approx. 2.5 s time constant).
        instant = 1.0 / dt
        alpha = math.exp(-dt / 2.5)
        next_smoothed = instant if smoothed <= 0 else (smoothed * alpha + instant * (1.0 - alpha))
        self._fps_state[cam_id] = (now, next_smoothed, last_emit)

        # Rate-limit UI updates to reduce visual jitter.
        if now - last_emit < 0.35:
            return None

        self._fps_state[cam_id] = (now, next_smoothed, now)
        return next_smoothed

    def _infer_encoding(self, cam: CameraConfig) -> str:
        protocol = (cam.protocol or "").strip().lower()
        url = (cam.url or "").strip().lower()

        # Prefer explicit hints in URL/path when available.
        if any(token in url for token in ("h265", "hevc")):
            return "H265"
        if any(token in url for token in ("h264", "avc")):
            return "H264"
        if any(token in url for token in ("mjpeg", "mjpg", "jpeg")):
            return "MJPEG"

        if protocol and protocol != "auto":
            mapped = {
                "rtsp": "CODEC?",
                "mjpeg": "MJPEG",
                "rtmp": "CODEC?",
                "file": "CODEC?",
                "v4l2": "CODEC?",
            }
            return mapped.get(protocol, protocol.upper())

        if url.startswith(("rtsp://", "rtsps://")):
            return "CODEC?"
        if url.startswith(("http://", "https://")):
            return "MJPEG"
        if url.startswith("rtmp://"):
            return "CODEC?"
        if url.startswith("/dev/video"):
            return "CODEC?"
        if url.startswith("/"):
            return "CODEC?"
        return "CODEC?"

    def _target_ui_fps(self, visible_count: int, *, single_view: bool = False) -> float:
        """The preview limit for the tiles on screen (``ui.preview_fps``: single
        view, up to 16 tiles, more). It limits preview delivery only, never the
        source or recording frame rate."""
        return self._preview_fps.visible(visible_count, single_view=single_view)

    def set_preview_fps(self, limits: PreviewFps) -> None:
        """Use new preview limits, retuning running readers in place (no
        reader restarts, no reconnects)."""
        if limits == self._preview_fps:
            return
        self._preview_fps = limits
        self._retune()

    def mark_quality_unsynced(self, cam_id: str) -> None:
        """Force a quality re-sync on next camera assignment."""
        self._quality_by_id.pop(cam_id, None)

    def shutdown(self) -> None:
        """Stop readers and detach native sessions before Qt destroys the cells."""
        self._end_layout_drag()
        self._render_timer.stop()
        self._fill_timer.stop()
        self._held.clear()
        self._stop_glide()
        for cell in self._cells:
            cell.release_gpu_surface()
        self._pending_frames.clear()
        for reader in self._readers.values():
            reader.stop()
        self._readers.clear()
        for reader in self._smart_readers.values():
            reader.stop()
        self._smart_readers.clear()
        for cam_id in list(self._native_surfaces):
            self._release_native_surface(cam_id)

    def closeEvent(self, event: QCloseEvent) -> None:
        self.shutdown()
        super().closeEvent(event)
