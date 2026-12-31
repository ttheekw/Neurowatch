from __future__ import annotations

import logging
import sys
from collections.abc import Callable
from copy import deepcopy
from pathlib import Path
from typing import Any

from PySide6.QtCore import QSize, Qt, QTime, QTimer, QUrl, Signal
from PySide6.QtGui import QDesktopServices
from PySide6.QtWidgets import (
    QCheckBox,
    QComboBox,
    QCompleter,
    QDialog,
    QDialogButtonBox,
    QFileDialog,
    QFormLayout,
    QFrame,
    QGridLayout,
    QHBoxLayout,
    QLabel,
    QLineEdit,
    QListWidget,
    QPushButton,
    QRadioButton,
    QScrollArea,
    QSizePolicy,
    QSlider,
    QSpinBox,
    QStackedWidget,
    QTimeEdit,
    QVBoxLayout,
    QWidget,
)

from neurowatch.dialogs.drive_picker import (
    Drive,
    DrivePickerDialog,
    DriveScanWorker,
    StorageScan,
    describe_space,
    format_bytes,
)
from neurowatch.dialogs.message import ask, show_message
from neurowatch.ipc.sync_client import IpcError, SyncIpcClient
from neurowatch.models.archive import (
    MAX_AFTER_DAYS,
    ArchiveSettings,
    ArchiveStatus,
    MissingLocation,
)
from neurowatch.models.picture_health import (
    MAX_INTERVAL,
    MIN_INTERVAL,
    SENSITIVITIES,
    PictureCheckSettings,
    settings_from_reply,
)
from neurowatch.models.preview_fps import (
    DENSE_WALL_TILES,
    MAX_HIDDEN_FPS,
    MAX_VISIBLE_FPS,
    PreviewFps,
)
from neurowatch.models.recording_failover import (
    FailoverStatus,
    failover_path,
    supports_failover,
)
from neurowatch.models.retention_forecast import (
    RetentionForecast,
    RetentionTarget,
    parse_target_days,
)
from neurowatch.models.storage import extra_drives, same_folder, supports_drives
from neurowatch.models.video_decoder import (
    DecoderStatus,
    decoder_choices,
    decoder_from_config,
)
from neurowatch.models.wall_layout import GRID_PRESETS, square_grid
from neurowatch.models.watermark import (
    MAX_OPACITY,
    MIN_OPACITY,
    POSITIONS,
    WatermarkSettings,
)
from neurowatch.models.watermark import has_setting as has_watermark_setting
from neurowatch.service.startup import StartupPrefs
from neurowatch.theme import (
    apply_dialog_theme,
    as_switch,
    set_button_variant,
    set_label_role,
    set_status_tone,
    style_button_box,
)
from neurowatch.utils import recorder_time
from neurowatch.utils.dialogs import run_dialog
from neurowatch.utils.forms import WholeLabel
from neurowatch.utils.screens import screen_of
from neurowatch.utils.threads import Worker, retire
from neurowatch.widgets import picture_health_panel
from neurowatch.widgets.form_parts import Segmented, settings_card
from neurowatch.widgets.window_chrome import install_dialog_chrome, resize_window

logger = logging.getLogger(__name__)

#: ``ui.wall_drawings`` values (``models.analytics.on_wall``).
WALL_DRAWINGS = ("off", "chosen", "all")

#: Disk threshold shown when it is off or not set (the backend's default).
DEFAULT_DISK_THRESHOLD_PERCENT = 90

#: What the hourly update check sends, under its checkbox (General > Updates).
UPDATE_CHECK_HINT = (
    "NeuroWatch asks neurowatch.app for the latest version number when it starts and"
    " every hour. Nothing about your cameras, recordings or account is sent. The site"
    " sees your IP address and the name NeuroWatch-UpdateCheck."
)
#: Why the checkbox is locked off when the environment variable turns the check off.
UPDATE_CHECK_ENV_HINT = "Turned off by NW_UPDATE_CHECK"


class _ArchiveStatusWorker(Worker):
    """Reads ``recording.archive_status`` off the UI thread."""

    done = Signal(object)  # ArchiveStatus, or Exception

    def __init__(self, endpoint: str) -> None:
        super().__init__()
        self._endpoint = endpoint

    def run(self) -> None:
        try:
            result = SyncIpcClient(endpoint=self._endpoint).call("recording.archive_status", {})
            self.done.emit(ArchiveStatus.from_json(result))
        except Exception as exc:
            self.done.emit(exc)


class _FailoverStatusWorker(Worker):
    """Reads ``recording.failover_status`` off the UI thread."""

    done = Signal(object)  # FailoverStatus, or Exception

    def __init__(self, endpoint: str) -> None:
        super().__init__()
        self._endpoint = endpoint

    def run(self) -> None:
        try:
            result = SyncIpcClient(endpoint=self._endpoint).call("recording.failover_status", {})
            self.done.emit(FailoverStatus.from_json(result))
        except Exception as exc:
            self.done.emit(exc)


class _UseLocationWorker(Worker):
    """Asks the recorder to record to a missing location again
    (``recording.use_location``) off the UI thread."""

    done = Signal(object)  # None on success, or Exception

    def __init__(self, endpoint: str, path: str) -> None:
        super().__init__()
        self._endpoint = endpoint
        self._path = path

    def run(self) -> None:
        try:
            SyncIpcClient(endpoint=self._endpoint).call(
                "recording.use_location", {"path": self._path}
            )
            self.done.emit(None)
        except Exception as exc:
            self.done.emit(exc)


class _DecoderStatusWorker(Worker):
    """Reads ``system.status`` (the decoders found, the one in use) off the
    UI thread."""

    done = Signal(object)  # DecoderStatus, or Exception

    def __init__(self, endpoint: str) -> None:
        super().__init__()
        self._endpoint = endpoint

    def run(self) -> None:
        try:
            result = SyncIpcClient(endpoint=self._endpoint).call("system.status", {})
            self.done.emit(DecoderStatus.from_status(result))
        except Exception as exc:
            self.done.emit(exc)


class _RetentionForecastWorker(Worker):
    """Reads the recorder's cached retention forecast
    (``storage.retention_forecast``) off the UI thread."""

    done = Signal(object)  # RetentionForecast, or Exception

    def __init__(self, endpoint: str) -> None:
        super().__init__()
        self._endpoint = endpoint

    def run(self) -> None:
        try:
            result = SyncIpcClient(endpoint=self._endpoint).call("storage.retention_forecast", {})
            self.done.emit(RetentionForecast.from_json(result))
        except Exception as exc:
            self.done.emit(exc)


#: The retention forecast is read again this often while its page is shown
#: (the recorder measures it twice an hour; reading is cheap).
FORECAST_REFRESH_MS = 60_000
#: With more cameras than this, each camera's row waits for a click, and rows
#: are added this many at a time, so the video wall behind never stops.
FORECAST_ROWS = 16

#: The tabs, in order: key → title (``SettingsDialog(tab=key)`` opens one).
#: The most days exported clips can be kept (the recorder's limit).
EXPORT_KEEP_DAYS_MAX = 3650
AUDIT_RETENTION_DAYS_MAX = 3650


def boot_hint_text(platform: str) -> str:
    """What "Record from boot" does on ``platform`` (``sys.platform``)."""
    if platform == "win32":
        return (
            "Cameras record as soon as Windows starts, even before anyone signs in."
            " Windows asks for an administrator's"
            " permission to turn this on or off. Started this way, NeuroWatch runs"
            " without your Windows password: it records to this computer's own drives"
            " only."
        )
    return (
        "Cameras record as soon as the computer starts, even before you sign in."
        " It may ask for an administrator's permission once."
    )


#: What "Also connect to NeuroWatch Cloud before sign-in" does, and its price.
CLOUD_AT_BOOT_HINT = (
    "Off: after a restart your cameras record, but the portal shows this recorder as"
    " offline and sends no alerts until you sign in, because Windows keeps the cloud key"
    " locked until then.\n"
    "On: the recorder comes online by itself. The cloud key is then locked to this"
    " computer instead of to your sign-in, so an administrator of this computer, or"
    " someone who steals its disk if the disk is not encrypted, could copy it and pose"
    " as this recorder. Leave it off on a shared computer."
)


TABS = {
    "general": "General",
    "wall": "Video Wall",
    "recording": "Recording",
    "archive": "Archive",
    "disk": "Disk Space",
    "startup": "Startup",
    "cloud": "Cloud",
    "home_assistant": "Home Assistant",
    "license": "License",
    "proof": "Recording Proof",
    "debug": "Debug",
}


#: The window opens at this share of the screen (under GNOME's 75%, past which
#: it maximizes a new window), and resizes from its edges down to the minimum.
_WIDTH_SHARE = 0.72
_HEIGHT_SHARE = 0.62
_MIN_WIDTH = 900
#: The pages' least height (long pages scroll).
_MIN_PAGE_HEIGHT = 480
#: Each sidebar row's height.
_NAV_ROW_HEIGHT = 38
#: Between two cards built after the window opened: time to draw the video wall.
_BUILD_EVERY_MS = 25


class SettingsDialog(QDialog):
    """Settings pages (``TABS``), picked in a sidebar: General, Video Wall
    (with the live preview frame rates), Recording (with the storage
    calculator), Archive, Disk Space (what NeuroWatch keeps, and deleting the
    older part of it), Startup (what starts at sign-in and at boot,
    fullscreen), Cloud (link to NeuroWatch Cloud), Home Assistant, License
    (the camera limit's tier, activation), Recording Proof (the daily digest,
    and "Test my system…", which asks the window through
    ``test_system_requested``) and Debug. Each page is a column of titled
    cards (``widgets.form_parts.settings_card``).

    With ``ipc_endpoint`` the recording drive can be picked from the
    backend's drive scan (``storage.list``); the choice is applied on save
    (``selected_drive``). ``startup`` is the user's saved startup choice
    (``startup_prefs`` returns the edited one); ``startup_note`` says why it
    cannot be changed here (a source checkout, where the service follows
    the window), and disables it. ``update_check`` is whether the window runs
    the hourly update check (``update_check`` returns the edited one);
    ``update_check_forced_off`` means NW_UPDATE_CHECK turned the check off,
    which shows the box unchecked and disabled.

    ``initial_tab`` (or the older ``tab``; ``initial_tab`` wins when both
    are given) is the page shown first, a ``TABS`` key; an unknown key shows
    the first page. ``license_changed`` carries the ``LicenseStatus`` after
    the License page activated, imported or removed a license.
    """

    license_changed = Signal(object)  # LicenseStatus
    #: Recording Proof's "Test my system…": the window opens the check.
    test_system_requested = Signal()

    def __init__(
        self,
        config: dict,
        parent: QWidget | None = None,
        *,
        ipc_endpoint: str | None = None,
        tab: str | None = None,
        initial_tab: str | None = None,
        startup: StartupPrefs | None = None,
        startup_note: str | None = None,
        update_check: bool = True,
        update_check_forced_off: bool = False,
    ) -> None:
        super().__init__(parent)
        self.setWindowTitle("Settings")
        self._proof_panel: QWidget | None = None
        self._disk_panel: QWidget | None = None
        screen = screen_of(parent)
        available = screen.availableGeometry() if screen is not None else None
        minimum = _MIN_WIDTH
        self._opening_size = QSize(_MIN_WIDTH, _MIN_PAGE_HEIGHT + 140)
        if available is not None:
            minimum = min(_MIN_WIDTH, int(available.width() * 0.95))  # a small screen
            self._opening_size = QSize(
                max(minimum, int(available.width() * _WIDTH_SHARE)),
                max(_MIN_PAGE_HEIGHT + 140, int(available.height() * _HEIGHT_SHARE)),
            )
        self.setMinimumWidth(minimum)
        self._config = deepcopy(config)
        self._endpoint = ipc_endpoint or None
        self._scan: StorageScan | None = None
        self._scan_worker: DriveScanWorker | None = None
        self._archive_worker: _ArchiveStatusWorker | None = None
        self._use_worker: _UseLocationWorker | None = None
        self._decoder_worker: _DecoderStatusWorker | None = None
        self._picture_worker: picture_health_panel._PictureHealthWorker | None = None
        self._picture_loaded: PictureCheckSettings | None = None
        self._forecast_worker: _RetentionForecastWorker | None = None
        self._chosen_drive: Drive | None = None
        self._has_failover_setting = supports_failover(self._config)
        self._failover_worker: _FailoverStatusWorker | None = None
        #: Answers of the recorder for pages not built yet.
        self._answers: list[Callable[[], None]] = []
        apply_dialog_theme(self)

        layout = install_dialog_chrome(self, "Settings", resizable=True)
        body = QHBoxLayout()
        body.setSpacing(20)
        self._nav = QListWidget()
        self._nav.setObjectName("settingsNav")
        self._nav.setAccessibleName("Settings sections")
        self._nav.setFixedWidth(190)
        self._stack = QStackedWidget()
        self._stack.setMinimumHeight(_MIN_PAGE_HEIGHT)
        self._pages: dict[str, QVBoxLayout] = {}
        for key, title in TABS.items():
            self._nav.addItem(title)
            item = self._nav.item(self._nav.count() - 1)
            item.setSizeHint(QSize(0, _NAV_ROW_HEIGHT))
            page = QWidget()
            page.setObjectName("settingsPage")
            page_layout = QVBoxLayout(page)
            page_layout.setContentsMargins(0, 0, 12, 0)
            page_layout.setSpacing(14)
            heading = QLabel(title)
            heading.setObjectName("settingsPageTitle")
            page_layout.addWidget(heading)
            scroll = QScrollArea()
            scroll.setWidgetResizable(True)
            scroll.setFrameShape(QFrame.Shape.NoFrame)
            scroll.setWidget(page)
            self._stack.addWidget(scroll)
            self._pages[key] = page_layout
        body.addWidget(self._nav)
        body.addWidget(self._stack, stretch=1)
        layout.addLayout(body, stretch=1)

        prefs = startup or StartupPrefs()
        archive = self._config.get("recording", {}).get("archive")
        #: What is still to be built, a card at a time, by page.
        self._to_build: list[tuple[str, Callable[[], QFrame | None]]] = [
            ("general", self._build_site),
            ("general", lambda: self._build_updates(update_check, update_check_forced_off)),
            ("general", self._build_picture_checks),
            ("wall", self._build_wall_layout),
            ("wall", self._build_preview_rates),
            ("wall", self._build_wall_drawings),
            ("wall", self._build_decoder),
            ("recording", self._build_storage),
            (
                "recording",
                lambda: self._build_retention(self._config.get("recording", {})),
            ),
            ("recording", self._build_exports),
            ("recording", self._build_event_pictures),
            ("recording", self._build_audit),
            ("recording", self._build_watermark),
            ("recording", self._build_calculator),
            ("archive", lambda: self._build_archive(archive)),
            ("disk", self._build_disk),
            ("startup", lambda: self._build_startup(prefs, startup_note)),
            ("cloud", self._build_cloud),
            ("home_assistant", self._build_home_assistant),
            ("license", self._build_license),
            ("proof", self._build_proof),
            ("debug", self._build_debug),
        ]
        self._build_timer = QTimer(self)
        self._build_timer.setInterval(_BUILD_EVERY_MS)
        self._build_timer.timeout.connect(self._build_next)

        first = initial_tab if initial_tab in TABS else tab
        if first not in TABS:
            first = next(iter(TABS))
        self._nav.setCurrentRow(list(TABS).index(first))
        self._on_tab_changed(self._nav.currentRow())
        self._nav.currentRowChanged.connect(self._on_tab_changed)

        btns = QDialogButtonBox(
            QDialogButtonBox.StandardButton.Ok | QDialogButtonBox.StandardButton.Cancel
        )
        btns.button(QDialogButtonBox.StandardButton.Ok).setText("Save")
        btns.accepted.connect(self.accept)
        btns.rejected.connect(self.reject)
        style_button_box(btns)
        layout.addWidget(btns)
        resize_window(self, self._opening_size.expandedTo(self.minimumSizeHint()))
        self._build_timer.start()
        self._scan_drives()
        self._read_archive_status()
        self._read_failover_status()
        self._read_decoder_status()
        self._read_picture_checks()
        self._read_retention_forecast()
        self._forecast_timer = QTimer(self)
        self._forecast_timer.setInterval(FORECAST_REFRESH_MS)
        self._forecast_timer.timeout.connect(self._refresh_retention_forecast)
        if self._endpoint is not None:
            self._forecast_timer.start()

    # -- building, a card at a time ------------------------------------------
    #
    # The window opens over the video wall, and Qt draws both on this thread.
    # All pages at once stopped the video for up to 0.7 s, so only the page
    # shown is built before the window opens; the others follow one card at a
    # time, with the wall drawn in between.

    def _build_card(self, key: str, build: Callable[[], QFrame | None]) -> None:
        card = build()
        page = self._pages[key]
        if card is not None:
            page.addWidget(card)
        if not any(other == key for other, _ in self._to_build):
            page.addStretch(1)
        holder = page.parentWidget()
        # Fields keep their own width; only text and folder fields stretch.
        for form in holder.findChildren(QFormLayout):
            form.setFieldGrowthPolicy(QFormLayout.FieldGrowthPolicy.ExpandingFieldsGrow)
        for label in holder.findChildren(QLabel):
            if label.wordWrap():  # notes use the card's width, not their own
                policy = label.sizePolicy()
                policy.setHorizontalPolicy(QSizePolicy.Policy.Expanding)
                label.setSizePolicy(policy)

    def _build_page(self, key: str) -> None:
        """Build what is missing of a page about to be shown."""
        for step in [step for step in self._to_build if step[0] == key]:
            self._to_build.remove(step)
            self._build_card(*step)

    def _build_next(self) -> None:
        if self._to_build:
            self._build_card(*self._to_build.pop(0))
        if not self._to_build:
            self._all_built()

    def build_all(self) -> None:
        """Build the pages not opened yet: their values are about to be read."""
        while self._to_build:
            self._build_card(*self._to_build.pop(0))
        self._all_built()

    def _all_built(self) -> None:
        self._build_timer.stop()
        answers, self._answers = self._answers, []
        for answer in answers:
            answer()

    def _hold(self, answer: Callable[[], None]) -> bool:
        """Keep a recorder's answer until every page is there: it fills
        controls on several of them. False once they are."""
        if not self._to_build:
            return False
        self._answers.append(answer)
        return True

    def __getattr__(self, name: str) -> Any:
        """A control of a page not built yet: build the pages, then find it.
        So nothing can read or save a window that is only partly there."""
        if name.startswith("_") and not name.startswith("__"):
            if self.__dict__.get("_to_build"):
                self.build_all()
                if name in self.__dict__:
                    return self.__dict__[name]
        raise AttributeError(f"{type(self).__name__!r} object has no attribute {name!r}")

    def _build_site(self) -> QFrame:
        """The site's name and time zone, the theme and the fullscreen overlay."""
        general, general_form = self._card(
            "Site and appearance", "The name shown in the title bar, and how NeuroWatch looks."
        )
        self._site_name = QLineEdit(self._config.get("site_name", "My Site"))
        general_form.addRow("Site Name:", self._site_name)
        self._build_time_zone(general_form)

        self._theme = QComboBox()
        self._theme.addItems(["Dark", "Light"])
        theme = self._config.get("ui", {}).get("theme", "dark").capitalize()
        idx = self._theme.findText(theme)
        if idx >= 0:
            self._theme.setCurrentIndex(idx)
        self._theme.currentTextChanged.connect(
            lambda value: apply_dialog_theme(self, value.lower())
        )
        general_form.addRow("Theme:", self._theme)

        self._fullscreen_status = QCheckBox("Show status over video in fullscreen")
        self._fullscreen_status.setToolTip(
            "With Hide panels in fullscreen, keep the status readings (disk, CPU, memory,"
            " network, decoder, backend) over the top of the video, half"
            " transparent, while the title strip is hidden"
        )
        self._fullscreen_status.setChecked(
            bool(self._config.get("ui", {}).get("fullscreen_status", True))
        )
        general_form.addRow("", self._fullscreen_status)

        # Opacity of that overlay's background; the readings stay opaque.
        opacity_row = QWidget()
        opacity_layout = QHBoxLayout(opacity_row)
        opacity_layout.setContentsMargins(0, 0, 0, 0)
        self._status_opacity = QSlider(Qt.Orientation.Horizontal)
        self._status_opacity.setRange(0, 100)
        self._status_opacity.setSingleStep(5)
        self._status_opacity.setPageStep(10)
        self._status_opacity.setAccessibleName("Status overlay background opacity")
        self._status_opacity.setToolTip(
            "How opaque the status bar's background is over the video (0% shows only the readings)"
        )
        opacity = self._config.get("ui", {}).get("fullscreen_status_opacity", 50)
        try:
            self._status_opacity.setValue(max(0, min(100, int(opacity))))
        except (TypeError, ValueError):
            self._status_opacity.setValue(50)
        self._status_opacity_value = QLabel()
        self._status_opacity_value.setMinimumWidth(
            self._status_opacity_value.fontMetrics().horizontalAdvance("100%") + 4
        )
        self._status_opacity.valueChanged.connect(
            lambda value: self._status_opacity_value.setText(f"{value}%")
        )
        self._status_opacity_value.setText(f"{self._status_opacity.value()}%")
        opacity_layout.addWidget(self._status_opacity, stretch=1)
        opacity_layout.addWidget(self._status_opacity_value)
        self._fullscreen_status.toggled.connect(opacity_row.setEnabled)
        opacity_row.setEnabled(self._fullscreen_status.isChecked())
        general_form.addRow("Overlay opacity:", opacity_row)
        return general

    def _build_wall_layout(self) -> QFrame:
        """The wall's grid, paging and tile labels."""
        wall_cfg = self._config.get("wall", {})
        wall, wall_form = self._card("Layout", "How the wall arranges and pages your cameras.")
        self._interval = QSpinBox()
        self._interval.setRange(0, 300)
        self._interval.setValue(int(wall_cfg.get("page_interval_sec", 0)))
        wall_form.addRow("Auto-scroll (sec):", self._interval)
        hint = QLabel("0 = disabled")
        set_label_role(hint, "hint")
        wall_form.addRow("", hint)

        # Square grids only (wall_layout.GRID_SIZES); an older shape shows
        # as the nearest square.
        self._grid = QComboBox()
        self._grid.setAccessibleName("Default grid")
        for grid_name, grid_size, _grid_cols in GRID_PRESETS:
            self._grid.addItem(grid_name, grid_size)
        size, _ = square_grid(int(wall_cfg.get("rows", 4)), int(wall_cfg.get("cols", 4)))
        self._grid.setCurrentIndex(max(0, self._grid.findData(size)))
        rc = QHBoxLayout()
        rc.setSpacing(8)
        rc.addWidget(self._grid)
        rc.addStretch(1)
        wall_form.addRow("Default Grid:", rc)
        self._show_tile_info = QCheckBox("Show time, codec and frame rate on each camera")
        self._show_tile_info.setToolTip("The dark label at the bottom of each live camera")
        self._show_tile_info.setChecked(
            self._config.get("ui", {}).get("show_tile_info", True) is not False
        )
        wall_form.addRow(self._show_tile_info)
        self._smartv_large = Segmented([("Camera tiles", "tiles"), ("One video", "video")])
        self._smartv_large.setAccessibleName("SMARTV opened large")
        large = self._config.get("ui", {}).get("smartv_large")
        self._smartv_large.set_value("video" if large == "video" else "tiles")
        wall_form.addRow("SMARTV opened large:", self._smartv_large)
        large_hint = QLabel(
            "Camera tiles: the app shows each camera itself and moves the tiles."
            "\nOne video: the recorder makes one video of them, which takes more of its processor."
        )
        large_hint.setWordWrap(True)
        set_label_role(large_hint, "hint")
        wall_form.addRow("", large_hint)
        return wall

    def _build_preview_rates(self) -> QFrame:
        """Live preview frame rates: what the desktop wall paints, per case."""
        preview = PreviewFps.from_config(self._config.get("ui", {}))
        preview_box, preview_form = self._card(
            "Live preview frame rate",
            "The most frames per second the desktop shows, live and in Playback, by how"
            " many cameras are on screen.",
        )

        def fps_box(value: int, top: int, name: str, tip: str) -> QSpinBox:
            box = QSpinBox()
            box.setRange(1, top)
            box.setValue(value)
            box.setSuffix(" fps")
            box.setAccessibleName(name)
            box.setToolTip(tip)
            return box

        self._fps_single = fps_box(
            preview.single,
            MAX_VISIBLE_FPS,
            "Preview frame rate, one camera",
            "Single view: one camera fills the wall",
        )
        self._fps_wall = fps_box(
            preview.wall,
            MAX_VISIBLE_FPS,
            f"Preview frame rate, up to {DENSE_WALL_TILES} tiles",
            f"Each tile of a page showing up to {DENSE_WALL_TILES} cameras",
        )
        self._fps_dense = fps_box(
            preview.dense,
            MAX_VISIBLE_FPS,
            f"Preview frame rate, more than {DENSE_WALL_TILES} tiles",
            f"Each tile of a page showing more than {DENSE_WALL_TILES} cameras",
        )
        self._fps_hidden = fps_box(
            preview.hidden,
            MAX_HIDDEN_FPS,
            "Preview frame rate, hidden pages",
            "Cameras on pages not shown keep a slow preview, so their page"
            " opens on a recent picture",
        )
        preview_form.addRow("One camera:", self._fps_single)
        preview_form.addRow(f"Up to {DENSE_WALL_TILES} tiles:", self._fps_wall)
        preview_form.addRow(f"More than {DENSE_WALL_TILES}:", self._fps_dense)
        preview_form.addRow("Hidden pages:", self._fps_hidden)
        preview_hint = QLabel(
            "Upper limits for the desktop preview; a camera never shows more than it"
            " sends. Recording and web viewing always get every frame. Higher values"
            " use more CPU."
        )
        preview_hint.setWordWrap(True)
        set_label_role(preview_hint, "hint")
        preview_form.addRow(preview_hint)
        return preview_box

    def _build_storage(self) -> QFrame:
        """Where recordings are saved, and when the oldest are deleted."""
        rec_cfg = self._config.get("recording", {})
        recording, rec_form = self._card(
            "Storage", "Where recordings are saved, and when the oldest are deleted."
        )

        storage_row = QWidget()
        storage_hl = QHBoxLayout(storage_row)
        storage_hl.setContentsMargins(0, 0, 0, 0)
        storage_hl.setSpacing(6)
        self._rec_storage = QLineEdit(rec_cfg.get("storage_path", "~/Videos/neurowatch"))
        storage_hl.addWidget(self._rec_storage)
        self._browse_btn = QPushButton("Browse…")
        self._browse_btn.setAccessibleName("Browse recording storage path")
        set_button_variant(self._browse_btn, "secondary")
        self._browse_btn.clicked.connect(self._browse_storage)
        storage_hl.addWidget(self._browse_btn)
        rec_form.addRow("Storage Path:", storage_row)

        drive_row = QWidget()
        drive_hl = QHBoxLayout(drive_row)
        drive_hl.setContentsMargins(0, 0, 0, 0)
        drive_hl.setSpacing(6)
        self._drive_label = QLabel("Looking for drives…")
        self._drive_label.setWordWrap(True)
        set_label_role(self._drive_label, "hint")
        drive_hl.addWidget(self._drive_label, stretch=1)
        self._choose_drive_btn = QPushButton("Choose Drive…")
        self._choose_drive_btn.setAccessibleName("Choose the recording drive")
        self._choose_drive_btn.setEnabled(False)
        set_button_variant(self._choose_drive_btn, "secondary")
        self._choose_drive_btn.clicked.connect(self._choose_drive)
        drive_hl.addWidget(self._choose_drive_btn)
        rec_form.addRow("Drive:", drive_row)
        rec_form.setRowVisible(drive_row, self._endpoint is not None)
        self._rec_storage.textChanged.connect(self._update_drive_label)
        self._build_drives(rec_form)
        self._build_failover(rec_form)

        # Segment length and pre-buffer are not offered (2026-11-15): the defaults suit everyone,
        # and the values already in the config are kept as they are.
        self._rec_local_all = QCheckBox("Enable local recording for all cameras")
        self._rec_local_all.setChecked(bool(rec_cfg.get("local_all_cameras", False)))
        rec_form.addRow("", self._rec_local_all)

        cleanup_row = QWidget()
        cleanup_hl = QHBoxLayout(cleanup_row)
        cleanup_hl.setContentsMargins(0, 0, 0, 0)
        cleanup_hl.setSpacing(6)
        self._rec_cleanup = QCheckBox("Delete oldest recordings above")
        self._rec_cleanup.setToolTip(
            "When the recording drive gets fuller than this, the oldest NeuroWatch "
            "recordings are deleted to make room. Other files are never deleted."
        )
        cleanup_hl.addWidget(self._rec_cleanup)
        self._rec_threshold = QSpinBox()
        self._rec_threshold.setRange(10, 99)
        self._rec_threshold.setSuffix(" % full")
        self._rec_threshold.setAccessibleName("Disk threshold for deleting old recordings")
        cleanup_hl.addWidget(self._rec_threshold)
        cleanup_hl.addStretch(1)
        try:
            threshold = int(rec_cfg.get("disk_threshold_percent", DEFAULT_DISK_THRESHOLD_PERCENT))
        except (TypeError, ValueError):
            threshold = DEFAULT_DISK_THRESHOLD_PERCENT
        self._rec_cleanup.setChecked(threshold > 0)
        self._rec_threshold.setValue(threshold if threshold > 0 else DEFAULT_DISK_THRESHOLD_PERCENT)
        self._rec_threshold.setEnabled(self._rec_cleanup.isChecked())
        self._rec_cleanup.toggled.connect(self._rec_threshold.setEnabled)
        rec_form.addRow("Disk Cleanup:", cleanup_row)
        self._threshold_hint = QLabel()
        self._threshold_hint.setWordWrap(True)
        set_label_role(self._threshold_hint, "hint")
        rec_form.addRow("", self._threshold_hint)
        self._rec_cleanup.toggled.connect(self._update_threshold_hint)
        self._rec_threshold.valueChanged.connect(self._update_threshold_hint)
        self._rec_storage.textChanged.connect(self._update_threshold_hint)
        self._update_threshold_hint()

        return recording

    def _build_calculator(self) -> QFrame:
        """How much space recordings need."""
        calc, calc_form = self._card(
            "Storage calculator", "Estimate how much space your recordings need."
        )

        self._calc_cams = QSpinBox()
        self._calc_cams.setRange(1, 256)
        self._calc_cams.setValue(4)
        self._calc_cams.valueChanged.connect(self._update_calc)
        calc_form.addRow("Cameras:", self._calc_cams)

        self._calc_bitrate = QSpinBox()
        self._calc_bitrate.setRange(1, 100)
        self._calc_bitrate.setValue(2)
        self._calc_bitrate.setSuffix(" Mbps")
        self._calc_bitrate.valueChanged.connect(self._update_calc)
        calc_form.addRow("Avg Bitrate:", self._calc_bitrate)

        self._calc_days = QSpinBox()
        self._calc_days.setRange(1, 365)
        self._calc_days.setValue(7)
        self._calc_days.setSuffix(" days")
        self._calc_days.valueChanged.connect(self._update_calc)
        calc_form.addRow("Retention:", self._calc_days)

        self._calc_result = QLabel()
        self._calc_result.setAlignment(Qt.AlignmentFlag.AlignRight)
        set_label_role(self._calc_result, "emphasis")
        calc_form.addRow("Estimated:", self._calc_result)
        self._update_calc()
        return calc

    def _build_wall_drawings(self) -> QFrame:
        """Which analytics plugin drawings the video wall shows: none, each
        camera's choice (motion boxes), or everything, debug included."""
        card, form = self._card(
            "Analytics drawings",
            "What analytics plugins draw over the video wall's cameras. The Plugins tab"
            " always shows every drawing of the camera it shows.",
        )
        self._wall_drawings = Segmented(
            [("Off", "off"), ("Chosen per camera", "chosen"), ("All, with debug", "all")]
        )
        self._wall_drawings.setAccessibleName("Analytics drawings on the video wall")
        mode = self._config.get("ui", {}).get("wall_drawings", "chosen")
        self._wall_drawings.set_value(mode if mode in WALL_DRAWINGS else "chosen")
        form.addRow("On the video wall:", self._wall_drawings)
        hint = QLabel(
            "Chosen per camera: what each camera's plugin settings pick (for motion: a box"
            " around the moving area). All, with debug: also what the plugin sees, such as"
            " the changed blocks, the zones and the score. Each camera's tile also has its"
            " own buttons to turn its drawings and counts off and on."
        )
        hint.setWordWrap(True)
        set_label_role(hint, "hint")
        form.addRow(hint)
        self._drawings_on_analysed = QCheckBox("Show the pictures the plugin analysed")
        self._drawings_on_analysed.setChecked(
            self._config.get("ui", {}).get("drawings_on_analysed", True) is not False
        )
        form.addRow(self._drawings_on_analysed)
        self._show_counts = QCheckBox("Show what plugins count under the video wall")
        self._show_counts.setChecked(self._config.get("ui", {}).get("show_counts", False) is True)
        form.addRow(self._show_counts)
        analysed_hint = QLabel(
            "While a camera shows a plugin's drawings, its tile shows only the pictures the"
            " plugin analysed, each with its own boxes: the video runs at the plugin's frame"
            " rate, slightly behind live, and the boxes sit exactly on what they mark. Off:"
            " live video, each drawing shown until the next one arrives."
        )
        analysed_hint.setWordWrap(True)
        set_label_role(analysed_hint, "hint")
        form.addRow(analysed_hint)
        return card

    def _build_updates(self, on: bool, forced_off: bool) -> QFrame:
        """Whether the window asks neurowatch.app for a newer release at start
        and every hour. Locked off (unchecked, disabled, with a note) when
        ``forced_off``."""
        card, form = self._card("Updates")
        self._update_check_forced_off = forced_off
        self._check_updates = QCheckBox("Check for updates every hour")
        self._check_updates.setAccessibleDescription(UPDATE_CHECK_HINT)
        self._check_updates.setChecked(on and not forced_off)
        form.addRow(self._check_updates)
        hint = QLabel(UPDATE_CHECK_HINT)
        hint.setWordWrap(True)
        set_label_role(hint, "hint")
        form.addRow(hint)
        if forced_off:
            self._check_updates.setEnabled(False)
            self._update_check_env_note = QLabel(UPDATE_CHECK_ENV_HINT)
            self._update_check_env_note.setWordWrap(True)
            set_label_role(self._update_check_env_note, "hint")
            form.addRow(self._update_check_env_note)
        return card

    # ------------------------------------------------------------------
    # Camera picture checks
    # ------------------------------------------------------------------

    def _build_picture_checks(self) -> QFrame:
        """General → Camera picture checks: whether the recorder compares each
        camera's picture with its reference picture, how often and how
        readily it warns. Kept by the recorder apart from these settings: read
        when the dialog opens, saved with Save; a recorder that does not
        answer leaves the card off."""
        card, form = self._card(
            "Camera picture checks",
            "Warn when a camera is covered, moved, out of focus or stuck in night mode. Off until "
            "you turn it on.",
        )
        self._picture_card = card
        self._picture_enabled = as_switch(QCheckBox("Check camera pictures"))
        self._picture_enabled.setAccessibleName("Check camera pictures")
        form.addRow(self._picture_enabled)
        self._picture_interval = QSpinBox()
        self._picture_interval.setRange(MIN_INTERVAL, MAX_INTERVAL)
        self._picture_interval.setSuffix(" min")
        self._picture_interval.setAccessibleName("Minutes between picture checks")
        form.addRow("Check every:", self._picture_interval)
        self._picture_sensitivity = QComboBox()
        self._picture_sensitivity.setAccessibleName("Picture check sensitivity")
        for value in SENSITIVITIES:
            self._picture_sensitivity.addItem(value.capitalize(), value)
        form.addRow("Sensitivity:", self._picture_sensitivity)
        hint = QLabel(
            "Each check uses a picture the recorder already has, so it never adds a"
            " connection to a camera. Open a camera's Picture Health from its menu to compare"
            " its picture with the reference."
        )
        hint.setWordWrap(True)
        set_label_role(hint, "hint")
        form.addRow(hint)
        self._picture_note = QLabel("Reading the picture check settings…")
        self._picture_note.setWordWrap(True)
        set_label_role(self._picture_note, "hint")
        form.addRow(self._picture_note)
        self._picture_enabled.toggled.connect(self._picture_interval.setEnabled)
        self._picture_enabled.toggled.connect(self._picture_sensitivity.setEnabled)
        self._show_picture_checks(PictureCheckSettings())
        for control in (self._picture_enabled, self._picture_interval, self._picture_sensitivity):
            control.setEnabled(False)
        card.setVisible(self._endpoint is not None)
        return card

    def _show_picture_checks(self, settings: PictureCheckSettings) -> None:
        self._picture_enabled.setChecked(settings.enabled)
        self._picture_interval.setValue(settings.interval_minutes)
        index = self._picture_sensitivity.findData(settings.sensitivity)
        self._picture_sensitivity.setCurrentIndex(max(0, index))

    def _read_picture_checks(self) -> None:
        if self._endpoint is None:
            return
        worker = picture_health_panel._PictureHealthWorker(
            self._endpoint, "picture_health.status", {}
        )
        worker.done.connect(self._on_picture_checks)
        worker.finished.connect(worker.deleteLater)
        self._picture_worker = worker
        worker.start()

    def _on_picture_checks(self, result: object) -> None:
        if self._hold(lambda: self._on_picture_checks(result)):
            return
        self._picture_worker = None
        settings = settings_from_reply(result)
        if settings is None:
            # Silent: a recorder without picture checks, or none answering.
            self._picture_note.setText("The recorder did not report its picture checks.")
            return
        self._picture_loaded = settings
        self._show_picture_checks(settings)
        self._picture_enabled.setEnabled(True)
        self._picture_interval.setEnabled(settings.enabled)
        self._picture_sensitivity.setEnabled(settings.enabled)
        self._picture_note.setVisible(False)

    def picture_checks(self) -> PictureCheckSettings | None:
        """The picture check settings as edited; None until the recorder's were
        read."""
        loaded = self._picture_loaded
        if loaded is None:
            return None
        sensitivity = self._picture_sensitivity.currentData()
        return PictureCheckSettings(
            enabled=self._picture_enabled.isChecked(),
            interval_minutes=self._picture_interval.value(),
            sensitivity=sensitivity if isinstance(sensitivity, str) else loaded.sensitivity,
            auto_reference=loaded.auto_reference,
            disabled_cameras=loaded.disabled_cameras,
        )

    def _save_picture_checks(self) -> None:
        """Send changed picture check settings to the recorder, in the
        background; a failure is silent (the old settings stay)."""
        wanted = self.picture_checks()
        if self._endpoint is None or wanted is None or wanted == self._picture_loaded:
            return
        worker = picture_health_panel._PictureHealthWorker(
            self._endpoint,
            "picture_health.configure",
            {
                "enabled": wanted.enabled,
                "interval_minutes": wanted.interval_minutes,
                "sensitivity": wanted.sensitivity,
            },
        )
        worker.finished.connect(worker.deleteLater)
        worker.start()
        retire(worker)  # outlives the dialog: kept until it finishes

    def _stop_picture_checks(self) -> None:
        worker, self._picture_worker = self._picture_worker, None
        if worker is None:
            return
        try:
            worker.done.disconnect(self._on_picture_checks)
        except (RuntimeError, TypeError):
            pass
        retire(worker)

    def _build_time_zone(self, form: QFormLayout) -> None:
        """General → Time zone: the recorder's time zone, an IANA zone picked
        from a list that filters as you type, or the system default. Disabled
        for a recorder without the setting."""
        self._has_timezone_setting = "timezone_effective" in self._config
        self._effective_zone = recorder_time.EffectiveZone.from_json(
            self._config.get("timezone_effective")
        )
        saved = self._config.get("timezone")
        self._saved_timezone = saved.strip() if isinstance(saved, str) else ""
        combo = QComboBox()
        combo.setObjectName("timeZone")
        combo.setAccessibleName("Time zone")
        combo.setToolTip(
            "The time zone of recording folders, schedules, alerts, events, the timeline"
            " and exports. Type part of a name (Tokyo, Berlin) to find it."
        )
        combo.setEditable(True)
        combo.setInsertPolicy(QComboBox.InsertPolicy.NoInsert)
        combo.addItem(recorder_time.system_default_label(self._effective_zone), "")
        names = list(recorder_time.available_zone_names())
        if self._saved_timezone and self._saved_timezone not in names:
            names.append(self._saved_timezone)  # set elsewhere, from a newer zone list
        for name in names:
            combo.addItem(name, name)
        completer = combo.completer()
        if completer is not None:
            completer.setFilterMode(Qt.MatchFlag.MatchContains)
            completer.setCaseSensitivity(Qt.CaseSensitivity.CaseInsensitive)
            completer.setCompletionMode(QCompleter.CompletionMode.PopupCompletion)
        line = combo.lineEdit()
        if line is not None:
            line.setPlaceholderText("Type to search, e.g. Tokyo")
        index = combo.findData(self._saved_timezone) if self._saved_timezone else 0
        combo.setCurrentIndex(max(0, index))
        self._timezone = combo
        form.addRow("Time zone:", combo)
        self._timezone_note = QLabel()
        self._timezone_note.setObjectName("timeZoneNote")
        self._timezone_note.setWordWrap(True)
        form.addRow("", self._timezone_note)
        combo.currentIndexChanged.connect(self._update_timezone_note)
        combo.editTextChanged.connect(self._update_timezone_note)
        if not self._has_timezone_setting:
            combo.setEnabled(False)
        self._update_timezone_note()

    def timezone_setting(self) -> str | None:
        """The time zone chosen: an IANA name, "" for the system default, or
        None when the text typed is not a zone in the list."""
        text = self._timezone.currentText().strip()
        if text.lower() in ("system", "system default"):
            return ""
        index = self._timezone.findText(text, Qt.MatchFlag.MatchFixedString)
        if index < 0:
            return None
        value = self._timezone.itemData(index)
        return value if isinstance(value, str) else None

    def _update_timezone_note(self) -> None:
        if not self._has_timezone_setting:
            self._timezone_note.setText(
                "This recorder has no time zone setting: it uses the system time zone."
            )
            return
        effective = self._effective_zone
        now = effective.name or "a zone without a name"
        details = [effective.abbreviation] if effective.abbreviation else []
        if effective.utc_offset_minutes is not None:
            details.append(recorder_time.offset_text(effective.utc_offset_minutes))
        if details:
            now += f" ({', '.join(details)})"
        in_force = f"In use now: {now}, from {recorder_time.source_text(effective)}."
        chosen = self.timezone_setting()
        set_status_tone(self._timezone_note, "error" if chosen is None else "muted")
        if chosen is None:
            set_status_tone(self._timezone_note, "error")
            self._timezone_note.setText(
                "Choose a time zone from the list (a name such as Asia/Tokyo) or"
                " System default. UTC offsets such as +09:00 are not time zones."
            )
            return
        if chosen == self._saved_timezone:
            self._timezone_note.setText(
                f"{in_force} Recording folders, schedules, alerts, events, the timeline"
                " and exports use it."
            )
            return
        if not chosen:
            self._timezone_note.setText(
                f"{in_force} Saving goes back to the system time zone (or TZ)."
            )
            return
        minutes = recorder_time.offset_minutes_in(chosen)
        offset = f" ({recorder_time.offset_text(minutes)})" if minutes is not None else ""
        self._timezone_note.setText(f"{in_force} Saving switches to {chosen}{offset}.")

    def accept(self) -> None:
        self.build_all()  # the caller reads every page's values next
        if self._has_timezone_setting and self.timezone_setting() is None:
            self._nav.setCurrentRow(list(TABS).index("general"))
            self._update_timezone_note()
            self._timezone.setFocus()
            return
        bad = self._invalid_target()
        if bad is not None:
            self._nav.setCurrentRow(list(TABS).index("recording"))
            bad.setFocus()
            return
        self._save_picture_checks()
        super().accept()

    def update_check(self) -> bool | None:
        """The update check choice as edited (save it and apply it to the
        checker); None when NW_UPDATE_CHECK turned it off, so there is nothing
        to save."""
        if self._update_check_forced_off:
            return None
        return self._check_updates.isChecked()

    @staticmethod
    def _card(title: str, subtitle: str = "") -> tuple[QFrame, QFormLayout]:
        """A titled card with a form for its rows."""
        card, body, _ = settings_card(title, subtitle)
        form = QFormLayout()
        form.setContentsMargins(0, 4, 0, 0)
        form.setHorizontalSpacing(16)
        form.setVerticalSpacing(10)
        body.addLayout(form)
        return card, form

    # ------------------------------------------------------------------
    # Video decoding
    # ------------------------------------------------------------------

    def _build_decoder(self) -> QFrame:
        """Which decoder shows live video: automatic, a graphics card's
        decoder, or the CPU. The recorder applies it when it starts, so saving
        a change restarts it."""
        box, form = self._card(
            "Video decoding",
            "What decodes the cameras' video for live view and playback.",
        )
        self._decoder_initial = decoder_from_config(self._config)
        self._decoder = QComboBox()
        self._decoder.setAccessibleName("Video decoder")
        self._decoder.setToolTip(
            "Automatic uses the graphics card when it can. Pick a decoder to use only"
            " that one, or CPU only to never use the graphics card."
        )
        self._fill_decoders(DecoderStatus())
        form.addRow("Decoder:", self._decoder)
        self._decoder_now = QLabel("Checking which decoder is in use…")
        self._decoder_now.setWordWrap(True)
        set_label_role(self._decoder_now, "hint")
        form.addRow("", self._decoder_now)
        self._decoder_now.setVisible(self._endpoint is not None)
        self._decoder_warning = QLabel("")
        self._decoder_warning.setWordWrap(True)
        set_status_tone(self._decoder_warning, "warning")
        form.addRow("", self._decoder_warning)
        self._decoder_warning.setVisible(False)
        note = QLabel(
            "NeuroWatch restarts its background service to apply this (recording pauses"
            " for a few seconds)."
        )
        note.setWordWrap(True)
        set_label_role(note, "hint")
        form.addRow("", note)
        return box

    def _fill_decoders(self, status: DecoderStatus) -> None:
        """List Automatic, the decoders the recorder found and CPU only,
        keeping the selection."""
        current = self._decoder.currentData() if self._decoder.count() else None
        if not isinstance(current, str):
            current = self._decoder_initial
        self._decoder.blockSignals(True)
        self._decoder.clear()
        for value, text in decoder_choices(self._decoder_initial, status.available):
            self._decoder.addItem(text, value)
        index = self._decoder.findData(current)
        self._decoder.setCurrentIndex(max(0, index))
        self._decoder.blockSignals(False)

    def _read_decoder_status(self) -> None:
        if self._endpoint is None:
            return
        worker = _DecoderStatusWorker(self._endpoint)
        worker.done.connect(self._on_decoder_status)
        worker.finished.connect(worker.deleteLater)
        self._decoder_worker = worker
        worker.start()

    def _on_decoder_status(self, result: object) -> None:
        self._decoder_worker = None
        if self._hold(lambda: self._on_decoder_status(result)):
            return
        if not isinstance(result, DecoderStatus):
            self._decoder_now.setText("The decoder in use could not be read.")
            return
        self._fill_decoders(result)
        self._decoder_now.setText(f"Now decoding with: {result.active}" if result.active else "")
        self._decoder_now.setVisible(bool(result.active))
        self._decoder_warning.setText(result.warning)
        self._decoder_warning.setVisible(bool(result.warning))

    def video_decoder(self) -> str:
        """The decoder choice as edited (``video.decoder``)."""
        value = self._decoder.currentData()
        return value if isinstance(value, str) else self._decoder_initial

    def decoder_changed(self) -> bool:
        """Whether saving changes the decoder (and so restarts the recorder)."""
        return self.video_decoder() != self._decoder_initial

    # ------------------------------------------------------------------
    # Startup
    # ------------------------------------------------------------------

    def _build_startup(self, prefs: StartupPrefs, note: str | None) -> None:
        page = self._pages["startup"]
        login, login_layout, _ = settings_card("When you sign in")
        self._at_login = QCheckBox("Start NeuroWatch when I sign in")
        self._at_login.setToolTip(
            "Start the recorder in the background when you sign in to this computer"
        )
        self._at_login.setChecked(prefs.at_login)
        login_layout.addWidget(self._at_login)
        self._open_tray = QRadioButton("Stay in the background (tray icon only)")
        self._open_window = QRadioButton("Open the NeuroWatch window")
        self._open_window.setChecked(prefs.open_window)
        self._open_tray.setChecked(not prefs.open_window)
        choices = QWidget()
        choices_layout = QVBoxLayout(choices)
        choices_layout.setContentsMargins(24, 0, 0, 0)
        choices_layout.addWidget(self._open_tray)
        choices_layout.addWidget(self._open_window)
        login_layout.addWidget(choices)
        self._at_login.toggled.connect(choices.setEnabled)
        choices.setEnabled(prefs.at_login)
        page.addWidget(login)

        boot, boot_layout, _ = settings_card("Before anyone signs in")
        self._at_boot = QCheckBox("Record from boot")
        self._at_boot.setChecked(prefs.at_boot and prefs.at_login)
        self._at_boot.setEnabled(prefs.at_login)
        self._at_login.toggled.connect(self._at_boot.setEnabled)
        boot_layout.addWidget(self._at_boot)
        boot_hint = QLabel(boot_hint_text(sys.platform))
        boot_hint.setWordWrap(True)
        set_label_role(boot_hint, "hint")
        boot_layout.addWidget(boot_hint)
        # Windows only: elsewhere the cloud connects at boot anyway.
        self._cloud_at_boot = QCheckBox("Also connect to NeuroWatch Cloud before sign-in")
        self._cloud_at_boot.setChecked(prefs.cloud_at_boot and self._at_boot.isChecked())
        cloud_hint = QLabel(CLOUD_AT_BOOT_HINT)
        cloud_hint.setWordWrap(True)
        set_label_role(cloud_hint, "hint")

        def allow_cloud_at_boot() -> None:
            self._cloud_at_boot.setEnabled(self._at_boot.isEnabled() and self._at_boot.isChecked())

        self._at_boot.toggled.connect(allow_cloud_at_boot)
        self._at_login.toggled.connect(allow_cloud_at_boot)
        allow_cloud_at_boot()
        for widget in (self._cloud_at_boot, cloud_hint):
            boot_layout.addWidget(widget)
            widget.setVisible(sys.platform == "win32")
        boot.setVisible(sys.platform.startswith("linux") or sys.platform == "win32")
        page.addWidget(boot)

        window, window_layout, _ = settings_card("Window")
        self._start_fullscreen = QCheckBox("Open the window in fullscreen")
        self._start_fullscreen.setChecked(bool(self._config.get("ui", {}).get("fullscreen", True)))
        window_layout.addWidget(self._start_fullscreen)
        page.addWidget(window)

        self._startup_managed = note is None
        if note is not None:
            for box in (login, boot):
                box.setEnabled(False)
            why = QLabel(note)
            why.setWordWrap(True)
            set_label_role(why, "hint")
            page.insertWidget(1, why)  # under the page's title

    def startup_prefs(self) -> StartupPrefs | None:
        """The startup choice as edited (save it with the service manager);
        None when it cannot be changed here (``startup_note``)."""
        if not self._startup_managed:
            return None
        at_login = self._at_login.isChecked()
        at_boot = at_login and self._at_boot.isChecked()
        return StartupPrefs(
            at_login=at_login,
            open_window=self._open_window.isChecked(),
            at_boot=at_boot,
            cloud_at_boot=at_boot and self._cloud_at_boot.isChecked(),
        )

    # ------------------------------------------------------------------
    # Cloud
    # ------------------------------------------------------------------

    def _build_debug(self) -> None:
        """Extended debug logging (``debug.extended``): the recorder writes a
        detailed debug log next to its service log, at once, no restart."""
        debug_cfg = self._config.get("debug", {})
        card, form = self._card(
            "Extended debug logging",
            "A detailed log for finding problems, such as the recorder stopping or not answering.",
        )
        self._extended_debug = QCheckBox("Write an extended debug log")
        self._extended_debug.setChecked(bool(debug_cfg.get("extended", False)))
        form.addRow(self._extended_debug)
        note = QLabel(
            "Adds the recorder's detailed activity, the media engine's messages, its memory, "
            "handle and thread use every 30 seconds, and a note whenever it stops answering. "
            "Takes effect at once. Uses up to 100 MB of disk and a little processor time: "
            "turn it off when you are done."
        )
        note.setWordWrap(True)
        set_label_role(note, "hint")
        form.addRow(note)

        self._gst_log = QComboBox()
        self._gst_log.addItems(["error", "warning", "info", "debug"])
        gst_level = debug_cfg.get("gst_log", "warning")
        if gst_level == "warn":
            gst_level = "warning"
        idx = self._gst_log.findText(gst_level)
        if idx >= 0:
            self._gst_log.setCurrentIndex(idx)
        self._gst_log.setAccessibleName("GStreamer log level in the debug log")
        self._gst_log.setEnabled(self._extended_debug.isChecked())
        self._extended_debug.toggled.connect(self._gst_log.setEnabled)
        form.addRow("GStreamer Log Level:", self._gst_log)

        log_path = debug_cfg.get("log_path")
        self._debug_log_path = str(log_path) if isinstance(log_path, str) and log_path else None
        if self._debug_log_path is not None:
            row = QWidget()
            row_layout = QHBoxLayout(row)
            row_layout.setContentsMargins(0, 0, 0, 0)
            row_layout.setSpacing(6)
            path_label = QLabel(self._debug_log_path)
            path_label.setWordWrap(True)
            path_label.setTextInteractionFlags(Qt.TextInteractionFlag.TextSelectableByMouse)
            set_label_role(path_label, "hint")
            row_layout.addWidget(path_label, stretch=1)
            open_folder = QPushButton("Open Folder")
            open_folder.setAccessibleName("Open the folder with the logs")
            set_button_variant(open_folder, "secondary")
            open_folder.clicked.connect(self._open_log_folder)
            row_layout.addWidget(open_folder)
            form.addRow("Debug Log:", row)
        self._pages["debug"].addWidget(card)

    def log_folder(self) -> Path | None:
        """The folder holding the debug log (and the service log), or its
        nearest existing parent before the first log is written."""
        if self._debug_log_path is None:
            return None
        folder = Path(self._debug_log_path).parent
        while not folder.is_dir() and folder != folder.parent:
            folder = folder.parent
        return folder

    def _open_log_folder(self) -> None:
        folder = self.log_folder()
        if folder is not None:
            QDesktopServices.openUrl(QUrl.fromLocalFile(str(folder)))

    def _build_cloud(self) -> None:
        """The link panel is made when the tab is first shown (it asks the
        recorder for ``cloud.status``); without a recorder, a hint."""
        self._cloud_panel: QWidget | None = None
        if self._endpoint is None:
            hint = QLabel("Connect to the recorder to link it to NeuroWatch Cloud.")
            hint.setWordWrap(True)
            set_label_role(hint, "hint")
            self._pages["cloud"].addWidget(hint)

    def _build_home_assistant(self) -> None:
        """The MQTT panel is made when the tab is first shown (it asks the
        recorder for ``mqtt.get``); without a recorder, a hint."""
        self._mqtt_panel: QWidget | None = None
        if self._endpoint is None:
            hint = QLabel("Connect to the recorder to send its events to Home Assistant or MQTT.")
            hint.setWordWrap(True)
            set_label_role(hint, "hint")
            self._pages["home_assistant"].addWidget(hint)

    def _build_license(self) -> None:
        """The license panel is made when the tab is first shown (it asks the
        recorder for ``license.status`` off the UI thread); without a
        recorder, a hint."""
        self._license_panel: QWidget | None = None
        if self._endpoint is None:
            hint = QLabel("Connect to the recorder to see or change its license.")
            hint.setWordWrap(True)
            set_label_role(hint, "hint")
            self._pages["license"].addWidget(hint)

    def _show_license_panel(self) -> None:
        if self._license_panel is not None or self._endpoint is None:
            return
        try:
            from neurowatch.widgets.license_panel import LicensePanel

            panel = LicensePanel(endpoint=self._endpoint)
        except Exception:  # never let the license page break Settings
            logger.exception("The license page could not be shown")
            return
        self._license_panel = panel
        self._pages["license"].insertWidget(1, panel)  # under the title
        changed = getattr(panel, "status_changed", None)
        if changed is not None:
            changed.connect(self.license_changed)

    def _build_disk(self) -> None:
        """The disk space panel is made when the page is first shown (it asks
        the recorder for ``disk_use.get``); without a recorder, a hint."""
        if self._endpoint is None:
            hint = QLabel("Connect to the recorder to see what takes its disk space.")
            hint.setWordWrap(True)
            set_label_role(hint, "hint")
            self._pages["disk"].addWidget(hint)

    def _build_proof(self) -> None:
        """The daily proof panel is made when the tab is first shown (it asks
        the recorder for ``recording.proof.config.get``); without a recorder,
        a hint."""
        if self._endpoint is None:
            hint = QLabel("Connect to the recorder to set up the daily recording proof.")
            hint.setWordWrap(True)
            set_label_role(hint, "hint")
            self._pages["proof"].addWidget(hint)

    def current_page(self) -> str:
        """The key (``TABS``) of the page shown."""
        return list(TABS)[self._stack.currentIndex()]

    def _on_tab_changed(self, index: int) -> None:
        if index < 0:
            return
        self._build_page(list(TABS)[index])
        self._stack.setCurrentIndex(index)
        if list(TABS)[index] == "license":
            self._show_license_panel()
            return
        if (
            list(TABS)[index] == "home_assistant"
            and self._mqtt_panel is None
            and self._endpoint is not None
        ):
            from neurowatch.widgets.mqtt_panel import MqttPanel

            self._mqtt_panel = MqttPanel(endpoint=self._endpoint)
            self._pages["home_assistant"].insertWidget(1, self._mqtt_panel)  # under the title
            return
        if list(TABS)[index] == "disk" and self._disk_panel is None and self._endpoint is not None:
            from neurowatch.widgets.disk_use_panel import DiskUsePanel

            self._disk_panel = DiskUsePanel(endpoint=self._endpoint)
            self._pages["disk"].insertWidget(1, self._disk_panel)  # under the page's title
            return
        if (
            list(TABS)[index] == "proof"
            and self._proof_panel is None
            and self._endpoint is not None
        ):
            from neurowatch.widgets.daily_proof_panel import DailyProofPanel

            panel = DailyProofPanel(endpoint=self._endpoint)
            panel.test_system_requested.connect(self.test_system_requested.emit)
            self._proof_panel = panel
            self._pages["proof"].insertWidget(1, panel)  # under the page's title
            return
        if list(TABS)[index] != "cloud" or self._cloud_panel is not None:
            return
        if self._endpoint is None:
            return
        from neurowatch.cloud.link_panel import CloudLinkPanel

        self._cloud_panel = CloudLinkPanel(endpoint=self._endpoint)
        self._pages["cloud"].insertWidget(1, self._cloud_panel)  # under the page's title

    # ------------------------------------------------------------------
    # Retention forecast
    # ------------------------------------------------------------------

    def _build_retention(self, rec_cfg: dict) -> QFrame:
        """Recording → Retention: the days of footage kept, and kept at the
        current rate (``storage.retention_forecast``, read in a worker and
        again every minute while the page is shown), with optional targets
        for the whole recorder and each camera. A recorder that cannot answer
        leaves the rest of the page as it is."""
        self._has_retention_setting = "retention_target" in rec_cfg
        self._retention_target = RetentionTarget.from_json(rec_cfg.get("retention_target"))
        self._camera_target_edits: dict[str, QLineEdit] = {}
        self._camera_row_labels: dict[str, list[QLabel]] = {}
        self._forecast: RetentionForecast | None = None
        card, form = self._card(
            "Retention",
            "How many days of footage are kept, and how many will be at the current rate.",
        )
        self._retention_card = card
        self._forecast_summary = QLabel(
            "Measuring… the forecast is ready a minute or two after the recorder starts."
            if self._endpoint is not None
            else "The retention forecast needs a running recorder."
        )
        self._forecast_summary.setObjectName("retentionSummary")
        self._forecast_summary.setWordWrap(True)
        set_label_role(self._forecast_summary, "emphasis")
        form.addRow(self._forecast_summary)
        self._forecast_detail = QLabel()
        self._forecast_detail.setObjectName("retentionDetail")
        self._forecast_detail.setWordWrap(True)
        set_label_role(self._forecast_detail, "hint")
        self._forecast_detail.setVisible(False)
        form.addRow(self._forecast_detail)
        self._forecast_warning = QLabel()
        self._forecast_warning.setObjectName("retentionWarning")
        self._forecast_warning.setWordWrap(True)
        set_status_tone(self._forecast_warning, "warning")
        self._forecast_warning.setVisible(False)
        form.addRow(self._forecast_warning)
        self._forecast_causes = QLabel()
        self._forecast_causes.setObjectName("retentionCauses")
        self._forecast_causes.setWordWrap(True)
        self._forecast_causes.setVisible(False)
        form.addRow(self._forecast_causes)

        target_row = QWidget()
        target_layout = QHBoxLayout(target_row)
        target_layout.setContentsMargins(0, 0, 0, 0)
        target_layout.setSpacing(6)
        self._target_days = QLineEdit(
            str(self._retention_target.days) if self._retention_target.days else ""
        )
        self._target_days.setObjectName("retentionTarget")
        self._target_days.setPlaceholderText("No target")
        self._target_days.setAccessibleName("Retention target in days")
        self._target_days.setToolTip(
            "Warn when the recorder keeps, or will keep at the current rate, fewer days of"
            " footage than this. Leave empty for no target. Cleanup does not change."
        )
        self._target_days.setMaximumWidth(120)
        self._target_days.textChanged.connect(self._check_targets)
        target_layout.addWidget(self._target_days)
        target_layout.addWidget(QLabel("days"))
        target_layout.addStretch(1)
        form.addRow("Keep at least:", target_row)
        self._target_error = QLabel()
        self._target_error.setObjectName("retentionTargetError")
        self._target_error.setWordWrap(True)
        set_status_tone(self._target_error, "error")
        self._target_error.setVisible(False)
        form.addRow("", self._target_error)
        target_row.setEnabled(self._has_retention_setting)

        self._camera_forecasts = QWidget()
        self._camera_forecasts.setObjectName("retentionCameras")
        grid = QGridLayout(self._camera_forecasts)
        grid.setContentsMargins(0, 4, 0, 0)
        grid.setHorizontalSpacing(14)
        grid.setVerticalSpacing(6)
        for column, title in enumerate(
            ("Camera", "Footage kept", "Per day", "Share", "At this rate", "Target (days)")
        ):
            header = QLabel(title)
            header.setWordWrap(True)
            set_label_role(header, "sectionLabel")
            grid.addWidget(header, 0, column)
        self._camera_grid = grid
        self._camera_forecasts.setVisible(False)
        self._each_camera = QPushButton("Show Each Camera")
        self._each_camera.setObjectName("retentionEachCamera")
        set_button_variant(self._each_camera, "secondary")
        self._each_camera.setAutoDefault(False)
        self._each_camera.clicked.connect(self._show_each_camera)
        self._each_camera.setVisible(False)
        self._each_camera_shown = False
        form.addRow(self._each_camera)
        form.addRow(self._camera_forecasts)
        card.setVisible(self._endpoint is not None or self._has_retention_setting)
        return card

    def _read_retention_forecast(self) -> None:
        if self._endpoint is None or self._forecast_worker is not None:
            return
        worker = _RetentionForecastWorker(self._endpoint)
        worker.done.connect(self._on_retention_forecast)
        worker.finished.connect(worker.deleteLater)
        self._forecast_worker = worker
        worker.start()

    def _refresh_retention_forecast(self) -> None:
        """The timer: read again only while the Recording page is shown."""
        if self.isVisible() and self.current_page() == "recording":
            self._read_retention_forecast()

    def _on_retention_forecast(self, result: object) -> None:
        if self._hold(lambda: self._on_retention_forecast(result)):
            return
        self._forecast_worker = None
        if not isinstance(result, RetentionForecast):
            # A recorder without the forecast, or one not answering: keep
            # what is shown (an older recorder without targets hides it).
            if self._forecast is None:
                if not self._has_retention_setting:
                    self._retention_card.setVisible(False)
                    self._forecast_timer.stop()
                else:
                    self._forecast_summary.setText("The retention forecast is not available.")
            return
        self._forecast = result
        self._show_forecast(result)

    def _show_forecast(self, forecast: RetentionForecast) -> None:
        if not forecast.available:
            self._forecast_summary.setText(forecast.message)
            self._forecast_detail.setVisible(False)
            self._forecast_warning.setVisible(False)
            self._forecast_causes.setVisible(False)
            return
        self._forecast_summary.setText(forecast.summary)
        detail = " ".join(part for part in (forecast.detail_text(), *forecast.notes) if part)
        self._forecast_detail.setText(detail)
        self._forecast_detail.setVisible(bool(detail))
        warnings = list(forecast.warnings)
        self._forecast_warning.setText("\n".join(warnings))
        self._forecast_warning.setVisible(bool(warnings))
        causes = forecast.causes
        self._forecast_causes.setText("Why: " + " ".join(causes) if causes else "")
        self._forecast_causes.setVisible(bool(causes))
        self._fill_camera_forecasts(forecast)

    def _fill_camera_forecasts(self, forecast: RetentionForecast) -> None:
        """One row per camera; target fields keep what was typed."""
        grid = self._camera_grid
        many = len(forecast.cameras) > FORECAST_ROWS and not self._each_camera_shown
        self._each_camera.setText(f"Show Each of {len(forecast.cameras)} Cameras")
        self._each_camera.setVisible(many)
        if many:
            return
        added = 0
        for camera in forecast.cameras:
            labels = self._camera_row_labels.get(camera.id)
            if labels is None:
                if added == FORECAST_ROWS:
                    # The rest after the wall was drawn again.
                    QTimer.singleShot(0, self, self._more_camera_rows)
                    break
                added += 1
                row = len(self._camera_row_labels) + 1
                # Long texts take more lines: six columns on one line are wider
                # than the page, which then scrolled sideways.
                labels = [WholeLabel() for _ in range(5)]
                for column, label in enumerate(labels):
                    grid.addWidget(label, row, column)
                edit = QLineEdit()
                saved = self._retention_target.cameras.get(camera.id)
                edit.setText(str(saved) if saved else "")
                edit.setPlaceholderText("None")
                edit.setMaximumWidth(90)
                edit.setAccessibleName(f"Retention target for {camera.name} in days")
                edit.setEnabled(self._has_retention_setting)
                edit.textChanged.connect(self._check_targets)
                grid.addWidget(edit, row, 5)
                self._camera_row_labels[camera.id] = labels
                self._camera_target_edits[camera.id] = edit
            name, kept, rate, share, projected = labels
            name.setText(camera.name)
            kept.setText(camera.kept_text())
            rate.setText(camera.rate_text())
            share.setText(f"{camera.share_percent:.0f}%")
            projected.setText(camera.projected_text())
            if camera.warning:
                projected.setToolTip(camera.warning)
                set_status_tone(projected, "warning")
            else:
                projected.setToolTip("")
                set_status_tone(projected, "muted")
        self._camera_forecasts.setVisible(bool(self._camera_row_labels))

    def _show_each_camera(self) -> None:
        self._each_camera_shown = True
        self._more_camera_rows()

    def _more_camera_rows(self) -> None:
        if self._forecast is not None and self._forecast.available:
            self._fill_camera_forecasts(self._forecast)

    def _target_fields(self) -> list[tuple[str | None, QLineEdit]]:
        """Every target field: the recorder's (``None``) and each camera's."""
        fields: list[tuple[str | None, QLineEdit]] = [(None, self._target_days)]
        fields.extend(self._camera_target_edits.items())
        return fields

    def _invalid_target(self) -> QLineEdit | None:
        """The first target field that is not a valid target, after showing why."""
        if not self._has_retention_setting:
            return None
        for _, edit in self._target_fields():
            try:
                parse_target_days(edit.text())
            except ValueError as error:
                self._target_error.setText(str(error))
                self._target_error.setVisible(True)
                return edit
        self._target_error.setVisible(False)
        return None

    def _check_targets(self) -> None:
        self._invalid_target()

    def retention_target(self) -> RetentionTarget | None:
        """The targets as edited (unchanged fields keep their saved value);
        None for a recorder without the setting."""
        if not self._has_retention_setting:
            return None
        try:
            days = parse_target_days(self._target_days.text())
        except ValueError:
            days = self._retention_target.days
        cameras = dict(self._retention_target.cameras)
        for camera_id, edit in self._camera_target_edits.items():
            try:
                value = parse_target_days(edit.text())
            except ValueError:
                continue
            if value is None:
                cameras.pop(camera_id, None)
            else:
                cameras[camera_id] = value
        return RetentionTarget(days=days, cameras=cameras)

    # ------------------------------------------------------------------
    # Archive
    # ------------------------------------------------------------------

    def _build_archive(self, raw: object) -> QFrame:
        """Older recordings move to another folder (usually a network share),
        where playback and export still find them."""
        settings = ArchiveSettings.from_json(raw)
        box, form = self._card(
            "Archive older recordings",
            "Move recordings to another folder, usually a network share, where Playback"
            " and Export still find them.",
        )
        self._archive_on = QCheckBox("Move older recordings to an archive folder")
        self._archive_on.setToolTip(
            "Each recording is copied, checked against the original and only then "
            "removed from the recording drive. Playback and export find it in either place."
        )
        self._archive_on.setChecked(settings.enabled)
        form.addRow(self._archive_on)

        fields = QWidget()
        fields_form = QFormLayout(fields)
        fields_form.setContentsMargins(0, 0, 0, 0)
        folder_row = QWidget()
        folder_hl = QHBoxLayout(folder_row)
        folder_hl.setContentsMargins(0, 0, 0, 0)
        folder_hl.setSpacing(6)
        self._archive_path = QLineEdit(settings.path)
        self._archive_path.setPlaceholderText("/mnt/nas/neurowatch-archive")
        self._archive_path.setAccessibleName("Archive folder")
        folder_hl.addWidget(self._archive_path)
        browse = QPushButton("Browse…")
        browse.setAccessibleName("Browse for the archive folder")
        set_button_variant(browse, "secondary")
        browse.clicked.connect(self._browse_archive)
        folder_hl.addWidget(browse)
        fields_form.addRow("Folder:", folder_row)

        self._archive_after = QSpinBox()
        self._archive_after.setRange(1, MAX_AFTER_DAYS)
        self._archive_after.setSuffix(" days")
        self._archive_after.setAccessibleName("Move recordings older than")
        self._archive_after.setValue(settings.after_days)
        fields_form.addRow("Move after:", self._archive_after)

        def optional_row(
            label: str, spin: QSpinBox | None, *, value: int | None
        ) -> tuple[QWidget, QCheckBox, QHBoxLayout]:
            row = QWidget()
            hl = QHBoxLayout(row)
            hl.setContentsMargins(0, 0, 0, 0)
            hl.setSpacing(6)
            check = QCheckBox(label)
            hl.addWidget(check)
            if spin is not None:
                check.setChecked(value is not None)
                if value is not None:
                    spin.setValue(value)
                spin.setEnabled(check.isChecked())
                check.toggled.connect(spin.setEnabled)
                hl.addWidget(spin)
            hl.addStretch(1)
            return row, check, hl

        self._archive_quota = QSpinBox()
        self._archive_quota.setRange(1, 1_000_000)
        self._archive_quota.setValue(1000)
        self._archive_quota.setSuffix(" GB")
        self._archive_quota.setAccessibleName("Archive size limit")
        quota_row, self._archive_quota_on, _ = optional_row(
            "Delete oldest above", self._archive_quota, value=settings.quota_gb
        )
        self._archive_quota_on.setToolTip(
            "Archived recordings without events go first; footage a kept bookmark"
            " covers is never deleted"
        )
        fields_form.addRow("Size limit:", quota_row)

        hours_row, self._archive_hours_on, hours_hl = optional_row("Only from", None, value=None)
        start, end = settings.hours or ("22:00", "06:00")
        self._archive_start = QTimeEdit(QTime.fromString(start, "HH:mm"))
        self._archive_end = QTimeEdit(QTime.fromString(end, "HH:mm"))
        for edit, name in ((self._archive_start, "start"), (self._archive_end, "end")):
            edit.setDisplayFormat("HH:mm")
            edit.setAccessibleName(f"Archive hours {name}")
            edit.setEnabled(settings.hours is not None)
            self._archive_hours_on.toggled.connect(edit.setEnabled)
        self._archive_hours_on.setChecked(settings.hours is not None)
        hours_hl.insertWidget(hours_hl.count() - 1, self._archive_start)
        hours_hl.insertWidget(hours_hl.count() - 1, QLabel("to"))
        hours_hl.insertWidget(hours_hl.count() - 1, self._archive_end)
        fields_form.addRow("Hours:", hours_row)

        self._archive_speed = QSpinBox()
        self._archive_speed.setRange(1, 100_000)
        self._archive_speed.setValue(100)
        self._archive_speed.setSuffix(" Mbit/s")
        self._archive_speed.setAccessibleName("Archive copy speed limit")
        speed_row, self._archive_speed_on, _ = optional_row(
            "Limit to", self._archive_speed, value=settings.max_mbps
        )
        fields_form.addRow("Speed:", speed_row)
        fields.setEnabled(self._archive_on.isChecked())
        self._archive_on.toggled.connect(fields.setEnabled)
        form.addRow(fields)

        self._archive_status = QLabel("")
        self._archive_status.setWordWrap(True)
        set_label_role(self._archive_status, "hint")
        form.addRow(self._archive_status)
        self._archive_status.setVisible(False)
        self._missing_locations = QLabel("")
        self._missing_locations.setWordWrap(True)
        set_status_tone(self._missing_locations, "error")
        form.addRow(self._missing_locations)
        self._missing_locations.setVisible(False)
        # One "Record Here Anyway…" per missing location, for a plain folder
        # whose marker was deleted (it looks like an unmounted drive).
        self._missing_actions = QWidget()
        self._missing_actions_layout = QVBoxLayout(self._missing_actions)
        self._missing_actions_layout.setContentsMargins(0, 0, 0, 0)
        form.addRow(self._missing_actions)
        self._missing_actions.setVisible(False)
        return box

    # ------------------------------------------------------------------
    # More recording drives
    # ------------------------------------------------------------------

    def _build_drives(self, form: QFormLayout) -> None:
        """More drives beside the storage path: cameras are spread over all of
        them. Left out for a recorder that records to one drive only."""
        self._has_drives_setting = supports_drives(self._config)
        self._extra_drives = extra_drives(self._config)
        box = QWidget()
        layout = QVBoxLayout(box)
        layout.setContentsMargins(0, 0, 0, 0)
        layout.setSpacing(6)
        self._drives_rows = QVBoxLayout()
        self._drives_rows.setSpacing(6)
        layout.addLayout(self._drives_rows)
        buttons = QHBoxLayout()
        buttons.setSpacing(6)
        self._add_drive_btn = QPushButton("Add Drive…")
        self._add_drive_btn.setAccessibleName("Add another recording drive")
        self._add_drive_btn.setEnabled(False)
        set_button_variant(self._add_drive_btn, "secondary")
        self._add_drive_btn.clicked.connect(self._add_drive)
        buttons.addWidget(self._add_drive_btn)
        self._add_folder_btn = QPushButton("Add Folder…")
        self._add_folder_btn.setAccessibleName("Add a folder on another drive")
        set_button_variant(self._add_folder_btn, "secondary")
        self._add_folder_btn.clicked.connect(self._add_drive_folder)
        buttons.addWidget(self._add_folder_btn)
        buttons.addStretch(1)
        layout.addLayout(buttons)
        hint = QLabel(
            "Cameras are spread over the storage path and these drives so they fill evenly,"
            " a bigger drive taking more. If one cannot be used, its cameras record on the"
            " others and an event says so. Recordings on a drive you remove stay there and"
            " are no longer cleaned up."
        )
        hint.setWordWrap(True)
        set_label_role(hint, "hint")
        layout.addWidget(hint)
        form.addRow("More Drives:", box)
        form.setRowVisible(box, self._has_drives_setting)
        self._fill_drives()

    def _fill_drives(self) -> None:
        while self._drives_rows.count():
            item = self._drives_rows.takeAt(0)
            widget = item.widget() if item is not None else None
            if widget is not None:
                widget.setParent(None)
                widget.deleteLater()
        for path in self._extra_drives:
            self._drives_rows.addWidget(self._drive_row(path))

    def _drive_row(self, path: str) -> QWidget:
        row = QWidget()
        layout = QHBoxLayout(row)
        layout.setContentsMargins(0, 0, 0, 0)
        layout.setSpacing(6)
        text = QVBoxLayout()
        text.setSpacing(2)
        name = QLabel(path)
        name.setWordWrap(True)
        name.setTextInteractionFlags(Qt.TextInteractionFlag.TextSelectableByMouse)
        text.addWidget(name)
        in_use = self._scan.pool_drive(path) if self._scan is not None else None
        if in_use is not None:
            state = QLabel(in_use.describe())
            tones = {"missing": "error", "full": "warning"}
            set_status_tone(state, tones.get(in_use.state, "muted"))
        else:
            state = QLabel("Added when you save" if self._scan is not None else "")
            set_label_role(state, "hint")
        state.setWordWrap(True)
        text.addWidget(state)
        layout.addLayout(text, stretch=1)
        remove = QPushButton("Remove")
        remove.setAccessibleName(f"Stop recording to {path}")
        set_button_variant(remove, "secondary")
        remove.clicked.connect(lambda: self._remove_drive(path))
        layout.addWidget(remove)
        return row

    def _recording_folders(self) -> list[str]:
        """The storage path and the other drives, as edited so far."""
        return [self._rec_storage.text().strip(), *self._extra_drives]

    def _add_drive(self) -> None:
        self.build_all()  # the drives found may be waiting for the pages
        if self._scan is None:
            return
        picker = DrivePickerDialog(self._scan, "", self, adding_to=self._recording_folders())
        if run_dialog(picker) != QDialog.DialogCode.Accepted:
            return
        drive = picker.chosen_drive()
        if drive is not None:
            self._use_drive_too(self._scan.folder_on(drive))

    def _add_drive_folder(self) -> None:
        path = QFileDialog.getExistingDirectory(self, "Select a Folder on Another Drive")
        if path:
            self._use_drive_too(path)

    def _use_drive_too(self, path: str) -> None:
        if not same_folder(path, self._recording_folders()):
            self._extra_drives.append(path)
            self._fill_drives()

    def _remove_drive(self, path: str) -> None:
        self._extra_drives = [other for other in self._extra_drives if other != path]
        self._fill_drives()

    # ------------------------------------------------------------------
    # Failover folder
    # ------------------------------------------------------------------

    def _build_failover(self, form: QFormLayout) -> None:
        """A second folder recording continues in while the recording folder
        cannot be used. Disabled for a recorder without the setting."""
        row = QWidget()
        hl = QHBoxLayout(row)
        hl.setContentsMargins(0, 0, 0, 0)
        hl.setSpacing(6)
        self._failover_path = QLineEdit(failover_path(self._config))
        self._failover_path.setPlaceholderText("Off")
        self._failover_path.setAccessibleName("Failover recording folder")
        hl.addWidget(self._failover_path)
        self._failover_browse = QPushButton("Browse…")
        self._failover_browse.setAccessibleName("Browse for the failover recording folder")
        set_button_variant(self._failover_browse, "secondary")
        self._failover_browse.clicked.connect(self._browse_failover)
        hl.addWidget(self._failover_browse)
        form.addRow("Failover Folder:", row)
        hint = QLabel(
            "Use a folder on another drive. If the recording folder's drive is missing,"
            " cannot be written or is full, cameras record here instead and go back when"
            " it works again. Nothing is moved or deleted between the two. Leave empty"
            " to turn this off."
        )
        hint.setWordWrap(True)
        set_label_role(hint, "hint")
        form.addRow("", hint)
        self._failover_status = QLabel("")
        self._failover_status.setWordWrap(True)
        set_label_role(self._failover_status, "hint")
        form.addRow("", self._failover_status)
        self._failover_status.setVisible(False)
        if not self._has_failover_setting:
            self._failover_path.setEnabled(False)
            self._failover_browse.setEnabled(False)
            hint.setText("This recorder does not support a failover folder.")

    def _browse_failover(self) -> None:
        path = QFileDialog.getExistingDirectory(self, "Select Failover Folder")
        if path:
            self._failover_path.setText(path)

    def _read_failover_status(self) -> None:
        if self._endpoint is None or not self._has_failover_setting:
            return
        worker = _FailoverStatusWorker(self._endpoint)
        worker.done.connect(self._on_failover_status)
        worker.finished.connect(worker.deleteLater)
        self._failover_worker = worker
        worker.start()

    def _on_failover_status(self, result: object) -> None:
        self._failover_worker = None
        if self._hold(lambda: self._on_failover_status(result)):
            return
        if not isinstance(result, FailoverStatus):
            # An older recorder, or none: say nothing.
            self._failover_status.setVisible(False)
            return
        self._failover_status.setText(result.summary())
        if result.configured and not result.ready:
            tone = "error"
        elif result.active:
            tone = "warning"
        else:
            tone = "muted"
        set_status_tone(self._failover_status, tone)
        self._failover_status.setVisible(True)

    def _build_exports(self) -> QFrame:
        """How long NeuroWatch keeps the clips it exported into its own folder."""
        card, form = self._card("Exported clips")
        exports = self._config.get("exports")
        # An older recorder has no such section: show Never, and send nothing
        # unless the user picks a number of days.
        self._has_exports_setting = isinstance(exports, dict) and "keep_days" in exports
        try:
            days = int(exports.get("keep_days", 0)) if isinstance(exports, dict) else 0
        except (TypeError, ValueError):
            days = 0
        self._export_keep_days = QSpinBox()
        self._export_keep_days.setRange(0, EXPORT_KEEP_DAYS_MAX)
        self._export_keep_days.setSpecialValueText("Never")
        self._export_keep_days.setSuffix(" days")
        self._export_keep_days.setAccessibleName("Delete exported clips after")
        self._export_keep_days.setValue(max(0, min(EXPORT_KEEP_DAYS_MAX, days)))
        form.addRow("Delete exported clips after:", self._export_keep_days)
        hint = QLabel(
            "Only clips in NeuroWatch's own exports folder are deleted. "
            "Clips you saved somewhere else are never touched."
        )
        hint.setWordWrap(True)
        set_label_role(hint, "hint")
        form.addRow("", hint)
        return card

    def _build_event_pictures(self) -> QFrame | None:
        """How the recorder saves event pictures: with the object's box drawn,
        cropped to it. None for an older recorder without the choice (nothing
        is shown or sent)."""
        events = self._config.get("events")
        self._event_draw_box: QCheckBox | None = None
        self._event_crop: QCheckBox | None = None
        if not isinstance(events, dict) or "draw_box" not in events:
            return None
        card, form = self._card(
            "Event pictures",
            "The picture saved with each event, shown in Events, alerts and Home Assistant.",
        )
        self._event_draw_box = QCheckBox("Draw the object's box on the picture")
        self._event_draw_box.setChecked(events.get("draw_box") is True)
        form.addRow("", self._event_draw_box)
        self._event_crop = QCheckBox("Crop the picture to the object")
        self._event_crop.setToolTip("Shows the object larger, with some space around it")
        self._event_crop.setChecked(events.get("crop_to_object") is True)
        form.addRow("", self._event_crop)
        hint = QLabel(
            "For events from plugins that say where the object is, such as NeuroWatch"
            " Detect; other events keep the whole picture. Privacy masks stay blacked out."
            " Applies to new events."
        )
        hint.setWordWrap(True)
        set_label_role(hint, "hint")
        form.addRow("", hint)
        return card

    def _build_audit(self) -> QFrame | None:
        """How long the recorder keeps its audit log; None for an older
        recorder without one (nothing is shown or sent)."""
        audit = self._config.get("audit")
        self._has_audit_setting = isinstance(audit, dict) and "retention_days" in audit
        self._audit_retention_days: QSpinBox | None = None
        if not self._has_audit_setting or not isinstance(audit, dict):
            return None
        try:
            days = int(audit.get("retention_days", 90))
        except (TypeError, ValueError):
            days = 90
        card, form = self._card("Audit log")
        box = QSpinBox()
        box.setRange(1, AUDIT_RETENTION_DAYS_MAX)
        box.setSuffix(" days")
        box.setAccessibleName("Keep audit log for")
        box.setValue(max(1, min(AUDIT_RETENTION_DAYS_MAX, days)))
        self._audit_retention_days = box
        form.addRow("Keep audit log for:", box)
        hint = QLabel(
            "Sign-ins and changes made on this recorder. "
            "At most 100,000 entries are kept; the oldest go first."
        )
        hint.setWordWrap(True)
        set_label_role(hint, "hint")
        form.addRow("", hint)
        return card

    def _build_watermark(self) -> QFrame:
        """The visible watermark on exported clips and snapshots (recorder default)."""
        card, form = self._card(
            "Export watermark",
            "Burned into exported clips and snapshots so a leaked copy can be traced",
        )
        # An older recorder has no such setting: nothing to show or send.
        self._has_watermark_setting = has_watermark_setting(self._config)
        settings = WatermarkSettings.from_config(self._config)
        self._watermark_on = QCheckBox("Watermark exports and snapshots of every camera")
        self._watermark_on.setChecked(settings.enabled)
        form.addRow(self._watermark_on)
        self._watermark_position = QComboBox()
        self._watermark_position.setAccessibleName("Watermark position")
        for key, label in POSITIONS:
            self._watermark_position.addItem(label, key)
        self._watermark_position.setCurrentIndex(
            max(0, self._watermark_position.findData(settings.position))
        )
        form.addRow("Position:", self._watermark_position)
        self._watermark_opacity = QSpinBox()
        self._watermark_opacity.setRange(MIN_OPACITY, MAX_OPACITY)
        self._watermark_opacity.setSuffix(" %")
        self._watermark_opacity.setAccessibleName("Watermark opacity")
        self._watermark_opacity.setValue(settings.opacity)
        form.addRow("Opacity:", self._watermark_opacity)
        hint = QLabel(
            "Shows the camera name, the recording time of each picture, the site name, "
            "who exported it and when. Recordings themselves are not changed, and live "
            "view is not watermarked. A camera can choose always or never in its own "
            "settings. Watermarked exports need a hardware H.264 encoder; without one "
            "they are refused. A visible watermark can be cropped or blurred out: it "
            "deters and helps tracing, it is not proof."
        )
        hint.setWordWrap(True)
        set_label_role(hint, "hint")
        form.addRow(hint)
        if not self._has_watermark_setting:
            for widget in (self._watermark_on, self._watermark_position, self._watermark_opacity):
                widget.setEnabled(False)
            hint.setText("This recorder does not support the export watermark.")
        return card

    def watermark_settings(self) -> WatermarkSettings:
        return WatermarkSettings(
            enabled=self._watermark_on.isChecked(),
            position=str(self._watermark_position.currentData() or "top-right"),
            opacity=int(self._watermark_opacity.value()),
        )

    def _browse_archive(self) -> None:
        path = QFileDialog.getExistingDirectory(self, "Select Archive Folder")
        if path:
            self._archive_path.setText(path)

    def archive_settings(self) -> ArchiveSettings:
        hours = None
        if self._archive_hours_on.isChecked():
            hours = (
                self._archive_start.time().toString("HH:mm"),
                self._archive_end.time().toString("HH:mm"),
            )
        return ArchiveSettings(
            enabled=self._archive_on.isChecked(),
            path=self._archive_path.text().strip(),
            after_days=int(self._archive_after.value()),
            quota_gb=int(self._archive_quota.value())
            if self._archive_quota_on.isChecked()
            else None,
            hours=hours,
            max_mbps=int(self._archive_speed.value())
            if self._archive_speed_on.isChecked()
            else None,
        )

    def _read_archive_status(self) -> None:
        if self._endpoint is None:
            return
        worker = _ArchiveStatusWorker(self._endpoint)
        worker.done.connect(self._on_archive_status)
        worker.finished.connect(worker.deleteLater)
        self._archive_worker = worker
        worker.start()

    def _on_archive_status(self, result: object) -> None:
        self._archive_worker = None
        if self._hold(lambda: self._on_archive_status(result)):
            return
        if not isinstance(result, ArchiveStatus):
            # An older recorder without the archive: say nothing.
            return
        self._archive_status.setText(result.summary())
        self._archive_status.setVisible(True)
        missing = result.missing_text()
        self._missing_locations.setText(f"Not available now:\n{missing}" if missing else "")
        self._missing_locations.setVisible(bool(missing))
        self._show_missing_actions(result.missing_locations)

    def _show_missing_actions(self, locations: tuple[MissingLocation, ...]) -> None:
        layout = self._missing_actions_layout
        while layout.count():
            item = layout.takeAt(0)
            widget = item.widget() if item is not None else None
            if widget is not None:
                widget.setParent(None)
                widget.deleteLater()
        for location in locations:
            button = QPushButton(f"Record Here Anyway: {location.path}…")
            button.setToolTip(
                "Use this folder although its NeuroWatch marker file is missing,"
                " for example a folder on this computer"
            )
            set_button_variant(button, "secondary")
            button.clicked.connect(lambda _=False, path=location.path: self._use_location(path))
            layout.addWidget(button)
        self._missing_actions.setVisible(bool(locations) and self._endpoint is not None)

    def _use_location(self, path: str) -> None:
        if self._endpoint is None or self._use_worker is not None:
            return
        if not ask(
            self,
            "Record Here Anyway?",
            f"NeuroWatch stopped recording to {path} because its marker file"
            " (.neurowatch-storage) is missing. That is what an unmounted drive or"
            " network share looks like: its empty folder is left on this computer's"
            " disk.\n\nContinue only if this is the right folder, for example a folder"
            " on this computer whose marker was deleted. If it is a drive or network"
            " share, connect it instead.",
            yes_text="Record Here",
            no_text="Cancel",
        ):
            return
        worker = _UseLocationWorker(self._endpoint, path)
        worker.done.connect(self._on_location_used)
        worker.finished.connect(worker.deleteLater)
        self._use_worker = worker
        worker.start()

    def _on_location_used(self, result: object) -> None:
        self._use_worker = None
        if isinstance(result, Exception):
            show_message(self, "Cannot Record There", str(result), kind="error")
        self._read_archive_status()

    # ------------------------------------------------------------------
    # Recording drive
    # ------------------------------------------------------------------

    def _scan_drives(self) -> None:
        if self._endpoint is None:
            return
        worker = DriveScanWorker(self._endpoint)
        worker.done.connect(self._on_drives)
        worker.finished.connect(worker.deleteLater)
        self._scan_worker = worker
        worker.start()

    def _on_drives(self, result: object) -> None:
        self._scan_worker = None
        if self._hold(lambda: self._on_drives(result)):
            return
        if isinstance(result, StorageScan):
            self._scan = result
            self._choose_drive_btn.setEnabled(bool(result.drives))
            self._add_drive_btn.setEnabled(bool(result.drives))
            self._fill_drives()
            self._update_drive_label()
            return
        reason = result.message if isinstance(result, IpcError) else str(result)
        self._drive_label.setText(f"Drives could not be listed: {reason}")

    def _update_drive_label(self) -> None:
        if self._scan is None:
            return
        drive = self._scan.drive_of(self._rec_storage.text().strip())
        if drive is None:
            self._drive_label.setText("Not on a listed drive")
        else:
            self._drive_label.setText(f"{drive.mount_point} · {describe_space(drive)}")
        self._update_threshold_hint()

    def _update_threshold_hint(self) -> None:
        if not self._rec_cleanup.isChecked():
            self._threshold_hint.setText("Old recordings are kept until the drive is full.")
            return
        percent = int(self._rec_threshold.value())
        drive = None
        if self._scan is not None:
            drive = self._scan.drive_of(self._rec_storage.text().strip())
        if drive is None or drive.total_bytes <= 0:
            self._threshold_hint.setText(
                f"The oldest recordings are deleted once the drive is {percent}% full."
            )
            return
        limit = drive.total_bytes * percent // 100
        self._threshold_hint.setText(
            f"The oldest recordings are deleted once {format_bytes(limit)} of "
            f"{format_bytes(drive.total_bytes)} is used on {drive.mount_point}."
        )

    def _choose_drive(self) -> None:
        self.build_all()  # the drives found may be waiting for the pages
        if self._scan is None:
            return
        picker = DrivePickerDialog(self._scan, self._rec_storage.text().strip(), self)
        if run_dialog(picker) != QDialog.DialogCode.Accepted:
            return
        drive = picker.chosen_drive()
        if drive is not None:
            self._chosen_drive = drive
            self._rec_storage.setText(self._scan.folder_on(drive))

    def selected_drive(self) -> str | None:
        """Mount point of the drive picked for recordings, while the storage
        path is still that drive's folder; the backend prepares it on save."""
        drive = self._chosen_drive
        if drive is None or self._scan is None:
            return None
        if self._rec_storage.text().strip() != self._scan.folder_on(drive):
            return None
        return drive.mount_point

    def _stop_scan(self) -> None:
        workers: tuple[
            tuple[
                DriveScanWorker
                | _ArchiveStatusWorker
                | _UseLocationWorker
                | _DecoderStatusWorker
                | _RetentionForecastWorker
                | None,
                object,
            ],
            ...,
        ] = (
            (self._scan_worker, self._on_drives),
            (self._archive_worker, self._on_archive_status),
            (self._use_worker, self._on_location_used),
            (self._decoder_worker, self._on_decoder_status),
            (self._forecast_worker, self._on_retention_forecast),
        )
        timer = getattr(self, "_forecast_timer", None)
        if timer is not None:
            timer.stop()
        for worker, slot in workers:
            if worker is None:
                continue
            try:
                worker.done.disconnect(slot)
            except (RuntimeError, TypeError):
                pass
            try:
                if worker.isRunning():
                    worker.wait(2000)
            except RuntimeError:  # it ended before every page was built, and is gone
                continue
            retire(worker)  # still running: kept until it finishes, never destroyed running
        self._scan_worker = None
        self._archive_worker = None
        self._use_worker = None
        self._decoder_worker = None
        self._forecast_worker = None

    def done(self, result: int) -> None:
        self._build_timer.stop()
        self._stop_scan()
        self._stop_picture_checks()
        super().done(result)

    def _browse_storage(self) -> None:
        path = QFileDialog.getExistingDirectory(self, "Select Recording Storage Directory")
        if path:
            self._rec_storage.setText(path)

    def _update_calc(self) -> None:
        cams = self._calc_cams.value()
        bitrate = self._calc_bitrate.value()
        days = self._calc_days.value()
        # GiB = cameras x bitrate_mbps x 0.125 MB/s x seconds/day x days / 1024
        total_gb = cams * bitrate * 0.125 * 86400 * days / 1024
        if total_gb >= 1024:
            self._calc_result.setText(f"≈ {total_gb / 1024:.1f} TB")
        else:
            self._calc_result.setText(f"≈ {total_gb:.1f} GB")

    def get_config(self) -> dict:
        cfg = deepcopy(self._config)
        cfg["site_name"] = self._site_name.text().strip() or "My Site"
        if self._has_timezone_setting:
            chosen = self.timezone_setting()
            # "": back to the system time zone; nothing valid typed: unchanged.
            cfg["timezone"] = self._saved_timezone if chosen is None else chosen
        cfg.setdefault("ui", {})
        cfg["ui"]["theme"] = self._theme.currentText().lower()
        cfg["ui"]["fullscreen"] = self._start_fullscreen.isChecked()
        cfg["ui"]["fullscreen_status"] = self._fullscreen_status.isChecked()
        cfg["ui"]["fullscreen_status_opacity"] = int(self._status_opacity.value())
        cfg["ui"]["wall_drawings"] = str(self._wall_drawings.value() or "chosen")
        cfg["ui"]["drawings_on_analysed"] = self._drawings_on_analysed.isChecked()
        cfg["ui"]["show_counts"] = self._show_counts.isChecked()
        cfg["ui"]["show_tile_info"] = self._show_tile_info.isChecked()
        cfg["ui"]["smartv_large"] = str(self._smartv_large.value() or "tiles")
        cfg["ui"]["preview_fps"] = PreviewFps(
            single=int(self._fps_single.value()),
            wall=int(self._fps_wall.value()),
            dense=int(self._fps_dense.value()),
            hidden=int(self._fps_hidden.value()),
        ).to_json()
        cfg.setdefault("wall", {})
        cfg["wall"]["page_interval_sec"] = int(self._interval.value())
        size = int(self._grid.currentData() or 4)
        cfg["wall"]["rows"] = size
        cfg["wall"]["cols"] = size
        cfg.setdefault("recording", {})
        cfg["recording"]["storage_path"] = self._rec_storage.text().strip() or "~/Videos/neurowatch"
        cfg["recording"]["local_all_cameras"] = self._rec_local_all.isChecked()
        cfg["recording"]["disk_threshold_percent"] = (
            int(self._rec_threshold.value()) if self._rec_cleanup.isChecked() else 0
        )
        cfg["recording"]["archive"] = self.archive_settings().to_json()
        if self._has_drives_setting:
            # The storage path is a drive already (it was picked from them).
            storage = [cfg["recording"]["storage_path"]]
            cfg["recording"]["extra_storage_paths"] = [
                path for path in self._extra_drives if not same_folder(path, storage)
            ]
        if self._has_failover_setting:
            cfg["recording"]["failover_path"] = self._failover_path.text().strip()
        target = self.retention_target()
        if target is not None:
            cfg["recording"]["retention_target"] = target.to_json()
        cfg.setdefault("debug", {})
        cfg["debug"]["gst_log"] = self._gst_log.currentText()
        cfg["debug"]["extended"] = self._extended_debug.isChecked()
        cfg["debug"].pop("log_path", None)  # the recorder's to say, not a setting
        # Saved by its own box on the Cloud tab as soon as it is ticked: the
        # copy this window opened with would switch it back.
        cfg.pop("web_portal", None)
        keep_days = int(self._export_keep_days.value())
        if self._has_exports_setting or keep_days != 0:
            exports = cfg.get("exports")
            cfg["exports"] = dict(exports) if isinstance(exports, dict) else {}
            cfg["exports"]["keep_days"] = keep_days
        if self._event_draw_box is not None and self._event_crop is not None:
            events = cfg.get("events")
            cfg["events"] = dict(events) if isinstance(events, dict) else {}
            cfg["events"]["draw_box"] = self._event_draw_box.isChecked()
            cfg["events"]["crop_to_object"] = self._event_crop.isChecked()
        if self._audit_retention_days is not None:
            audit = cfg.get("audit")
            cfg["audit"] = dict(audit) if isinstance(audit, dict) else {}
            cfg["audit"]["retention_days"] = int(self._audit_retention_days.value())
        if self._has_watermark_setting:
            exports = cfg.get("exports")
            cfg["exports"] = dict(exports) if isinstance(exports, dict) else {}
            cfg["exports"]["watermark"] = self.watermark_settings().to_json()
        cfg.setdefault("video", {})
        cfg["video"]["decoder"] = self.video_decoder()
        return cfg
