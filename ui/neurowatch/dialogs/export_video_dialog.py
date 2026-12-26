"""Export Video: cut a clip from a camera's recordings and save it as an MP4.

Pick a camera and a time range and load it: the recordings show on a
timeline and in a preview that plays them, as the Playback tab does. Drag the
timeline's yellow handles (or type the clip's start and end, or set them at
the playhead), then **Export…** asks where to save the file. The backend
writes the MP4 (``export.start``, ``crates/nw-backend/src/export``); the
dialog follows its progress (``export.status``) and can cancel it
(``export.cancel``). A finished export says whether the recorder signed it.
**Verify Export…** checks an exported clip or evidence pack against its
signed manifest (``export.verify``). **Evidence Pack…** opens the evidence
pack window (``dialogs/evidence_pack_dialog.py``) for this camera and clip.
Every IPC call runs on a worker thread.
"""

from __future__ import annotations

import logging
import os
import time
from collections.abc import Callable
from typing import Any, ClassVar

from PySide6.QtCore import QDateTime, QSize, QStandardPaths, Qt, QThread, QTimer, QUrl, Signal
from PySide6.QtGui import QDesktopServices
from PySide6.QtWidgets import (
    QComboBox,
    QDateTimeEdit,
    QDialog,
    QFileDialog,
    QHBoxLayout,
    QLabel,
    QProgressBar,
    QPushButton,
    QSizePolicy,
    QSpinBox,
    QStackedWidget,
    QWidget,
)

from neurowatch.dialogs.message import ask
from neurowatch.ipc.frame_reader import FrameReaderThread
from neurowatch.ipc.sync_client import SyncIpcClient
from neurowatch.models import clip_export, evidence_pack, export_verify, watermark
from neurowatch.models.camera import CameraConfig
from neurowatch.models.event_clips import camera_padding, clip_notes, event_clip
from neurowatch.models.events import Event
from neurowatch.models.playback_controls import enqueue_controls
from neurowatch.theme import (
    apply_dialog_theme,
    set_button_variant,
    set_label_role,
    set_status_tone,
    style_calendar,
)
from neurowatch.utils import recorder_time
from neurowatch.utils.screens import screen_of
from neurowatch.utils.threads import Worker
from neurowatch.widgets.cell_widget import CellWidget
from neurowatch.widgets.trim_timeline import MIN_TRIM_MS, TrimTimeline
from neurowatch.widgets.wheel_guard import guard_wheel
from neurowatch.widgets.window_chrome import install_dialog_chrome, resize_window

logger = logging.getLogger(__name__)

_RANGE_FORMAT = "yyyy-MM-dd HH:mm"
_CLIP_FORMAT = "yyyy-MM-dd HH:mm:ss"
#: Preview frame rate (one camera, a small tile).
_PREVIEW_FPS = 15.0
#: Status polls that may fail in a row before the export is given up on.
_MAX_POLL_FAILURES = 5
_PLACEHOLDER = "Choose a camera and a time range, then Load."
#: The window's size when it opens, at most ``MAX_SCREEN_SHARE`` of the screen
#: each way.
DEFAULT_WIDTH = 1180
DEFAULT_HEIGHT = 860
MAX_SCREEN_SHARE = 0.75
#: The preview never gets narrower than this (16:9).
PREVIEW_MIN_WIDTH = 480

# Workers outlive a closed dialog (closing the preview session, cancelling an
# export); keep them referenced until they finish.
_LIVE_WORKERS: set[QThread] = set()


class _IpcCalls(Worker):
    """IPC calls run in order off the GUI thread; emits the results, or the
    first exception."""

    done = Signal(object)  # list[result] or Exception

    def __init__(self, endpoint: str, calls: list[tuple[str, dict[str, Any]]]) -> None:
        super().__init__()
        self._endpoint = endpoint
        self._calls = calls

    def run(self) -> None:
        try:
            client = SyncIpcClient(endpoint=self._endpoint or None)
            self.done.emit([client.call(method, params) for method, params in self._calls])
        except Exception as exc:  # reported in the dialog, never raised in Qt
            self.done.emit(exc)


# The fields show and take the recorder's time zone (recorder_time), as the
# recorder names its recordings and exports.


def _to_minute(value: QDateTime) -> QDateTime:
    return recorder_time.to_minute(value)


def _ms(value: QDateTime, near_ms: float | None = None) -> int:
    return recorder_time.ms_from_qdatetime(value, near_ms=near_ms)


def _shown(ms: int) -> str:
    return recorder_time.qdatetime_for(ms).toString(_RANGE_FORMAT)


class ExportVideoDialog(QDialog):
    """Choose a clip from one camera's recordings and export it as an MP4."""

    #: The folder the last clip was saved to (for the next save dialog).
    last_folder: ClassVar[str] = ""

    def __init__(
        self,
        cameras: list[CameraConfig],
        endpoint: str,
        parent: QWidget | None = None,
        *,
        camera_id: str | None = None,
        watermark_default: bool = False,
    ) -> None:
        super().__init__(parent)
        self.setWindowTitle("Export Video")
        #: The recorder's export watermark setting (a camera may override it).
        self._watermark_default = watermark_default
        apply_dialog_theme(self)
        self._cameras = list(cameras)
        self._endpoint = endpoint
        self._closed = False
        # The loaded camera and range, once recordings were found.
        self._loaded: tuple[str, int, int] | None = None
        self._event_preset: tuple[Event, int, int, int] | None = None
        self._load_generation = 0
        self._session_id: str | None = None
        self._reader: FrameReaderThread | None = None
        self._syncing = False
        # Seek / play / speed reach the backend in order, one batch at a time.
        self._controls: list[tuple[str, dict[str, Any]]] = []
        self._control_worker: _IpcCalls | None = None
        self._job: clip_export.ExportJob | None = None
        self._starting = False
        self._poll_worker: _IpcCalls | None = None
        self._poll_failures = 0
        self._poll_timer = QTimer(self)
        self._poll_timer.setInterval(clip_export.POLL_INTERVAL_MS)
        self._poll_timer.timeout.connect(self._poll)

        layout = install_dialog_chrome(self, "Export video", resizable=True)
        intro = QLabel(
            "Load a camera's recordings, then drag the yellow handles on the timeline "
            "to choose the clip. Export saves it as an MP4 file."
        )
        intro.setObjectName("dialogSubtitle")
        intro.setWordWrap(True)
        layout.addWidget(intro)

        layout.addLayout(self._build_source_row())

        # Preview: a placeholder until a session shows the recording.
        # The preview takes the space the window has to spare (the picture is
        # letterboxed inside it); everything else keeps its height.
        self._preview = QStackedWidget()
        self._preview.setMinimumSize(PREVIEW_MIN_WIDTH, PREVIEW_MIN_WIDTH * 9 // 16)
        self._preview.setSizePolicy(QSizePolicy.Policy.Expanding, QSizePolicy.Policy.Expanding)
        self._placeholder = QLabel(_PLACEHOLDER)
        self._placeholder.setAlignment(Qt.AlignmentFlag.AlignCenter)
        self._placeholder.setWordWrap(True)
        set_label_role(self._placeholder, "hint")
        self._cell = CellWidget()
        self._cell.set_mode("playback")
        self._preview.addWidget(self._placeholder)
        self._preview.addWidget(self._cell)
        layout.addWidget(self._preview, stretch=1)

        self.timeline = TrimTimeline()
        self.timeline.setMinimumHeight(140)
        self.timeline.setSizePolicy(QSizePolicy.Policy.Expanding, QSizePolicy.Policy.Fixed)
        self.timeline.seek_requested.connect(self._on_seek)
        self.timeline.playhead_changed.connect(self._cell.set_overlay_timestamp)
        self.timeline.play_pause_toggled.connect(self._on_play_pause)
        self.timeline.speed_changed.connect(self._on_speed)
        self.timeline.trim_changed.connect(self._show_trim)
        layout.addWidget(self.timeline)

        layout.addLayout(self._build_clip_row())
        layout.addLayout(self._build_export_options())
        self.watermark_note = QLabel(watermark.EXPORT_NOTE)
        self.watermark_note.setWordWrap(True)
        set_label_role(self.watermark_note, "hint")
        layout.addWidget(self.watermark_note)
        self.camera_combo.currentIndexChanged.connect(self._show_watermark_note)

        self.status_label = QLabel("")
        self.status_label.setWordWrap(True)
        self.status_label.setTextInteractionFlags(Qt.TextInteractionFlag.TextSelectableByMouse)
        layout.addWidget(self.status_label)
        self.progress = QProgressBar()
        self.progress.setRange(0, 1000)
        self.progress.setTextVisible(False)
        self.progress.setAccessibleName("Export progress")
        self.progress.hide()
        layout.addWidget(self.progress)

        layout.addLayout(self._build_button_row())

        # A scroll passing over a field must not change it (one notch moved
        # the range's year back unnoticed): only a field clicked into scrolls.
        self._wheel_guard = guard_wheel(
            self,
            self.camera_combo,
            self.from_edit,
            self.to_edit,
            self.start_edit,
            self.end_edit,
        )
        resize_window(self, self._initial_size())

        if camera_id is not None:
            index = self.camera_combo.findData(camera_id)
            if index >= 0:
                self.camera_combo.setCurrentIndex(index)
        self._show_watermark_note()
        if not self._cameras:
            self.load_button.setEnabled(False)
            self._set_status("Add a camera first: there is nothing to export.", "muted")
        self._set_clip_enabled(False)

    # ------------------------------------------------------------------
    # Layout
    # ------------------------------------------------------------------

    def _build_source_row(self) -> QHBoxLayout:
        row = QHBoxLayout()
        row.setSpacing(8)
        self.camera_combo = QComboBox()
        self.camera_combo.setAccessibleName("Camera")
        self.camera_combo.setMinimumWidth(180)
        for cam in self._cameras:
            self.camera_combo.addItem(cam.name or cam.id[:8], cam.id)
        now = recorder_time.now_ms()
        end = now - now % 60_000
        self.from_edit = self._datetime_edit(end - 3_600_000, _RANGE_FORMAT, "Range start")
        self.to_edit = self._datetime_edit(end, _RANGE_FORMAT, "Range end")
        self.load_button = QPushButton("Load")
        self.load_button.setAccessibleName("Load recordings")
        set_button_variant(self.load_button, "secondary")
        self.load_button.clicked.connect(self._on_load)
        for label, widget in (
            ("Camera", self.camera_combo),
            ("From", self.from_edit),
            ("To", self.to_edit),
        ):
            row.addWidget(QLabel(label))
            row.addWidget(widget)
        row.addStretch()
        row.addWidget(self.load_button)
        return row

    def _build_clip_row(self) -> QHBoxLayout:
        row = QHBoxLayout()
        row.setSpacing(8)
        now = recorder_time.now_ms()
        self.start_edit = self._datetime_edit(now, _CLIP_FORMAT, "Clip start")
        self.end_edit = self._datetime_edit(now, _CLIP_FORMAT, "Clip end")
        self.start_here = QPushButton("Start at playhead")
        self.end_here = QPushButton("End at playhead")
        for button in (self.start_here, self.end_here):
            set_button_variant(button, "secondary")
        self.start_here.clicked.connect(lambda: self._set_edge_at_playhead(start=True))
        self.end_here.clicked.connect(lambda: self._set_edge_at_playhead(start=False))
        for edit in (self.start_edit, self.end_edit):
            edit.dateTimeChanged.connect(self._on_clip_edited)
        self.length_label = QLabel("")
        set_label_role(self.length_label, "emphasis")
        row.addWidget(QLabel("Clip"))
        row.addWidget(self.start_edit)
        row.addWidget(self.start_here)
        row.addWidget(QLabel("to"))
        row.addWidget(self.end_edit)
        row.addWidget(self.end_here)
        row.addStretch()
        row.addWidget(self.length_label)
        return row

    def _build_export_options(self) -> QHBoxLayout:
        row = QHBoxLayout()
        self.export_mode = QComboBox()
        self.export_mode.setAccessibleName("Export format")
        self.export_mode.addItem("Video clip", "clip")
        self.export_mode.addItem("Timelapse · keyframes", "timelapse")
        row.addWidget(self.export_mode)
        self.sample_interval = QSpinBox()
        self.sample_interval.setRange(1, 3600)
        self.sample_interval.setValue(10)
        self.sample_interval.setSuffix(" s / picture")
        self.sample_interval.setAccessibleName("Timelapse sampling interval")
        self.output_fps = QSpinBox()
        self.output_fps.setRange(1, 60)
        self.output_fps.setValue(25)
        self.output_fps.setSuffix(" fps")
        self.output_fps.setAccessibleName("Timelapse output frame rate")
        row.addWidget(self.sample_interval)
        row.addWidget(self.output_fps)
        self.timelapse_hint = QLabel()
        self.timelapse_hint.setWordWrap(True)
        set_label_role(self.timelapse_hint, "hint")
        row.addWidget(self.timelapse_hint, stretch=1)
        for control in (self.export_mode, self.sample_interval, self.output_fps):
            if isinstance(control, QComboBox):
                control.currentIndexChanged.connect(self._export_options_changed)
            else:
                control.valueChanged.connect(self._export_options_changed)
        self.sample_interval.hide()
        self.output_fps.hide()
        self.timelapse_hint.hide()
        return row

    def will_be_watermarked(self) -> bool:
        """Whether the chosen camera's clips carry the recorder's watermark."""
        camera_id = self.camera_combo.currentData()
        camera = next((c for c in self._cameras if c.id == camera_id), None)
        if camera is None:
            return False
        return watermark.watermarked(camera.watermark, self._watermark_default)

    def _show_watermark_note(self) -> None:
        self.watermark_note.setVisible(self.will_be_watermarked())

    def _export_options_changed(self) -> None:
        timelapse = self.export_mode.currentData() == "timelapse"
        self.sample_interval.setVisible(timelapse)
        self.output_fps.setVisible(timelapse)
        self.timelapse_hint.setVisible(timelapse)
        factor = self.sample_interval.value() * self.output_fps.value()
        self.timelapse_hint.setText(
            f"About {factor}× · silent MP4. Actual spacing depends on camera keyframes."
        )
        clip = self.clip()
        if clip:
            self._show_trim(*clip)
        self._update_export_button()

    def _clip_problem(self, start: int, end: int) -> str | None:
        if self.export_mode.currentData() == "timelapse":
            return clip_export.check_timelapse(
                start, end, self.sample_interval.value(), self.output_fps.value()
            )
        return clip_export.check_clip(start, end)

    def _build_button_row(self) -> QHBoxLayout:
        row = QHBoxLayout()
        self.show_button = QPushButton("Show in Folder")
        set_button_variant(self.show_button, "secondary")
        self.show_button.clicked.connect(self._show_in_folder)
        self.show_button.hide()
        self.cancel_export_button = QPushButton("Cancel Export")
        set_button_variant(self.cancel_export_button, "danger")
        self.cancel_export_button.clicked.connect(self._cancel_export)
        self.cancel_export_button.hide()
        self.verify_button = QPushButton("Verify Export…")
        self.verify_button.setAccessibleName("Verify an exported clip")
        self.verify_button.setToolTip(
            "Check that an exported clip's files are as this recorder signed them"
        )
        set_button_variant(self.verify_button, "secondary")
        self.verify_button.clicked.connect(self._on_verify)
        self.pack_button = QPushButton("Evidence Pack…")
        self.pack_button.setAccessibleName("Make an evidence pack")
        self.pack_button.setToolTip(
            "Save this time from several cameras as one signed folder or .zip, "
            "with a contact sheet and a summary"
        )
        set_button_variant(self.pack_button, "secondary")
        self.pack_button.clicked.connect(self._on_evidence_pack)
        self.close_button = QPushButton("Close")
        set_button_variant(self.close_button, "secondary")
        self.close_button.clicked.connect(self.reject)
        self.export_button = QPushButton("Export…")
        self.export_button.setAccessibleName("Export clip")
        set_button_variant(self.export_button, "primary")
        self.export_button.clicked.connect(self._on_export)
        row.addWidget(self.show_button)
        row.addWidget(self.cancel_export_button)
        row.addWidget(self.verify_button)
        row.addWidget(self.pack_button)
        row.addStretch()
        row.addWidget(self.close_button)
        row.addWidget(self.export_button)
        return row

    def _initial_size(self) -> QSize:
        """Large enough for a useful preview, well within the screen: GNOME
        maximizes a window that opens nearly as large as the screen."""
        wanted = QSize(DEFAULT_WIDTH, DEFAULT_HEIGHT)
        screen = screen_of(self)
        if screen is not None:
            room = screen.availableGeometry().size() * MAX_SCREEN_SHARE
            wanted = wanted.boundedTo(room)
        return wanted.expandedTo(self.minimumSizeHint())

    def _datetime_edit(self, at_ms: int, fmt: str, name: str) -> QDateTimeEdit:
        edit = recorder_time.datetime_edit(at_ms)
        edit.setToolTip(recorder_time.shown_in_text())
        edit.setDisplayFormat(fmt)
        edit.setCalendarPopup(True)
        edit.setAccessibleName(name)
        style_calendar(edit.calendarWidget())
        return edit

    # ------------------------------------------------------------------
    # Workers
    # ------------------------------------------------------------------

    def _run(
        self,
        calls: list[tuple[str, dict[str, Any]]],
        handler: Callable[[object], None] | None = None,
    ) -> _IpcCalls:
        worker = _IpcCalls(self._endpoint, calls)
        if handler is not None:

            def _deliver(result: object) -> None:
                if not self._closed:
                    handler(result)

            worker.done.connect(_deliver)
        _LIVE_WORKERS.add(worker)

        def _finished(w: _IpcCalls = worker) -> None:
            _LIVE_WORKERS.discard(w)
            w.deleteLater()

        worker.finished.connect(_finished)
        worker.start()
        return worker

    def _control(self, method: str, **params: Any) -> None:
        """A preview control, sent after every earlier one."""
        if self._session_id is None:
            return
        enqueue_controls(self._controls, [(method, {"session_id": self._session_id, **params})])
        self._drain_controls()

    def _drain_controls(self) -> None:
        if self._control_worker is not None or not self._controls or self._closed:
            return
        calls, self._controls = self._controls, []
        worker = self._run(calls, self._on_control_done)
        self._control_worker = worker
        worker.finished.connect(self._on_control_finished)

    def _on_control_done(self, result: object) -> None:
        if isinstance(result, Exception):
            logger.warning("Export preview control failed: %s", result)

    def _on_control_finished(self) -> None:
        self._control_worker = None
        self._drain_controls()

    # ------------------------------------------------------------------
    # Loading recordings and the preview
    # ------------------------------------------------------------------

    def _camera(self, camera_id: str) -> CameraConfig | None:
        return next((c for c in self._cameras if c.id == camera_id), None)

    def load_event(self, event: Event, *, now_ms: int | None = None) -> None:
        """Prepare a padded event clip, leaving the normal save/export step explicit."""
        camera = self._camera(event.camera_id or "")
        if camera is None:
            self._set_status("This event's camera is no longer configured.", "warning")
            return
        pre, post = camera_padding(camera)
        cutoff = now_ms if now_ms is not None else int(time.time() * 1000)
        clip = event_clip(event, now_ms=cutoff, pre_sec=pre, post_sec=post)
        if clip is None:
            self._set_status("There is no elapsed event footage to export yet.", "warning")
            return
        self._event_preset = (event, cutoff, pre, post)
        self.camera_combo.setCurrentIndex(self.camera_combo.findData(camera.id))
        start, end = clip.bounds
        self.from_edit.setDateTime(recorder_time.qdatetime_for(start - start % 60_000))
        self.to_edit.setDateTime(recorder_time.qdatetime_for((end // 60_000 + 1) * 60_000))
        self._on_load()

    def _on_load(self) -> None:
        camera_id = self.camera_combo.currentData()
        if not camera_id:
            return
        start = _ms(_to_minute(self.from_edit.dateTime()))
        end = _ms(_to_minute(self.to_edit.dateTime()))
        if end <= start:
            self._set_status(
                f"The range's end ({_shown(end)}) must be later than its start ({_shown(start)}).",
                "error",
            )
            return
        self._close_preview()
        self._load_generation += 1
        generation = self._load_generation
        self._loaded = None
        self._set_clip_enabled(False)
        self.timeline.set_range(start, end)
        self.timeline.set_camera_rows([])
        self.timeline.clear_trim()
        self.load_button.setEnabled(False)
        self._set_status("Loading recordings…", "muted")
        params = {"camera_id": camera_id, "start_ms": start, "end_ms": end}
        # Apply a preset only to the load it initiated. A subsequent manual
        # Load must remain the ordinary choose-any-footage workflow.
        preset, self._event_preset = self._event_preset, None

        def _loaded(result: object) -> None:
            self._on_timeline(result, generation, str(camera_id), start, end, preset=preset)

        self._run([("playback.get_timeline", params)], _loaded)

    def _on_timeline(
        self,
        result: object,
        generation: int,
        camera_id: str,
        start: int,
        end: int,
        *,
        preset: tuple[Event, int, int, int] | None = None,
    ) -> None:
        if generation != self._load_generation:
            return
        self.load_button.setEnabled(True)
        if isinstance(result, Exception) or not isinstance(result, list) or not result:
            self._set_status(f"Could not load the recordings: {result}", "error")
            return
        segments = []
        for seg in result[0] or []:
            seg_start = max(start, int(seg.get("start_ms", start)))
            raw_end = seg.get("end_ms")
            seg_end = min(end, int(raw_end) if raw_end is not None else end)
            if seg_end > seg_start:
                segments.append({"start_ms": seg_start, "end_ms": seg_end})
        camera = self._camera(camera_id)
        name = camera.name if camera and camera.name else camera_id[:8]
        self.timeline.set_camera_rows(
            [{"camera_id": camera_id, "label": name, "segments": segments}]
        )
        if not segments:
            self._set_status(f"No recordings of {name} in this range.", "warning")
            self._placeholder.setText("No recordings in this range.")
            return
        first = min(s["start_ms"] for s in segments)
        last = max(s["end_ms"] for s in segments)
        last = min(
            last,
            first
            + (
                clip_export.MAX_TIMELAPSE_MS
                if self.export_mode.currentData() == "timelapse"
                else clip_export.MAX_CLIP_MS
            ),
        )
        preset_note = ""
        if preset is not None and preset[0].camera_id == camera_id:
            event, cutoff, pre, post = preset
            event_preset = event_clip(
                event,
                now_ms=cutoff,
                pre_sec=pre,
                post_sec=post,
                coverage=[(s["start_ms"], s["end_ms"]) for s in segments],
            )
            if event_preset is None:
                self._set_status(
                    "No saved recordings overlap this event and its padding.", "warning"
                )
                self._placeholder.setText("No event footage in this range.")
                return
            first, last = event_preset.bounds
            preset_note = (
                f"Event preset: {pre} s before / {post} s after. Review the trim, then Export."
            )
            # Where the recordings start late or end early, and why.
            notes = clip_notes(event_preset)
            if notes:
                preset_note += " " + ". ".join(notes) + "."
        self._loaded = (camera_id, start, end)
        for edit in (self.start_edit, self.end_edit):
            edit.setDateTimeRange(
                recorder_time.qdatetime_for(start), recorder_time.qdatetime_for(end)
            )
        self.timeline.set_trim(first, last)
        trim = self.timeline.trim() or (first, last)
        self._show_trim(*trim)
        self.timeline.set_playhead(first)
        self._set_clip_enabled(True)
        self._set_status(preset_note, "muted")
        self._placeholder.setText("Opening the preview…")
        if camera is not None:
            self._cell.set_camera(camera)

        def _opened(result: object) -> None:
            self._on_preview_opened(result, generation)

        self._run(
            [("playback.open", {"camera_id": camera_id, "ts_ms": first, "playing": False})],
            _opened,
        )

    def _on_preview_opened(self, result: object, generation: int) -> None:
        info = result[0] if isinstance(result, list) and result else None
        session_id = str(info.get("session_id", "")) if isinstance(info, dict) else ""
        shm_key = str(info.get("shm_key", "")) if isinstance(info, dict) else ""
        if generation != self._load_generation:
            if session_id:
                self._run([("playback.close", {"session_id": session_id})])
            return
        if not session_id or not shm_key:
            logger.warning("Export preview could not be opened: %s", result)
            self._placeholder.setText("The preview could not be opened; export still works.")
            return
        self._session_id = session_id
        reader = FrameReaderThread(shm_key, max_emit_fps=_PREVIEW_FPS)
        reader.frame_ready.connect(self._on_frame)
        reader.start()
        self._reader = reader
        self._preview.setCurrentWidget(self._cell)

    def _on_frame(self, _shm_id: str, data: bytes, width: int, height: int, fmt: str) -> None:
        self._cell.update_frame(data, width, height, fmt)

    def _close_preview(self) -> None:
        self.timeline.stop_playback()
        if self._reader is not None:
            self._reader.stop()
            self._reader = None
        self._controls.clear()
        if self._session_id is not None:
            self._run([("playback.close", {"session_id": self._session_id})])
            self._session_id = None
        self._placeholder.setText(_PLACEHOLDER)
        self._preview.setCurrentWidget(self._placeholder)

    def _on_seek(self, ts_ms: int) -> None:
        self._control("playback.seek", ts_ms=int(ts_ms))

    def _on_play_pause(self, playing: bool) -> None:
        if self._session_id is None:
            if playing:
                self.timeline.stop_playback()
            return
        self._control("playback.set_playing", playing=playing)

    def _on_speed(self, rate: float) -> None:
        self._control("playback.set_speed", rate=rate)

    # ------------------------------------------------------------------
    # The clip
    # ------------------------------------------------------------------

    def clip(self) -> tuple[int, int] | None:
        """The chosen clip (epoch ms), once recordings are loaded."""
        return self.timeline.trim() if self._loaded else None

    def _show_trim(self, start: int, end: int) -> None:
        """Show the clip in the fields and its length."""
        self._syncing = True
        try:
            self.start_edit.setDateTime(recorder_time.qdatetime_for(int(start)))
            self.end_edit.setDateTime(recorder_time.qdatetime_for(int(end)))
        finally:
            self._syncing = False
        problem = self._clip_problem(int(start), int(end))
        self.length_label.setText(problem or f"Length {clip_export.format_length(end - start)}")
        self._update_export_button()

    def _on_clip_edited(self) -> None:
        if self._syncing or not self._loaded:
            return
        # A wall time the clock shows twice (going back) keeps the clip's side.
        before = self.timeline.trim() or (None, None)
        start = _ms(self.start_edit.dateTime(), before[0])
        end = _ms(self.end_edit.dateTime(), before[1])
        if self.sender() is self.start_edit:
            end = max(end, start + MIN_TRIM_MS)
        else:
            start = min(start, end - MIN_TRIM_MS)
        self.timeline.set_trim(start, end)
        trim = self.timeline.trim()
        if trim is not None:
            self._show_trim(*trim)

    def _set_edge_at_playhead(self, *, start: bool) -> None:
        trim = self.timeline.trim()
        if trim is None:
            return
        at = self.timeline.playhead()
        if start:
            self.timeline.set_trim(at, max(trim[1], at + MIN_TRIM_MS))
        else:
            self.timeline.set_trim(min(trim[0], at - MIN_TRIM_MS), at)
        trim = self.timeline.trim()
        if trim is not None:
            self._show_trim(*trim)

    def _set_clip_enabled(self, enabled: bool) -> None:
        for widget in (self.start_edit, self.end_edit, self.start_here, self.end_here):
            widget.setEnabled(enabled)
        if not enabled:
            self.length_label.setText("")
        self._update_export_button()

    def _update_export_button(self) -> None:
        clip = self.clip()
        valid = clip is not None and self._clip_problem(*clip) is None
        self.export_button.setEnabled(valid and not self.export_running())

    # ------------------------------------------------------------------
    # Export
    # ------------------------------------------------------------------

    def export_running(self) -> bool:
        return self._starting or (self._job is not None and not self._job.finished)

    def _save_folder(self) -> str:
        if ExportVideoDialog.last_folder and os.path.isdir(ExportVideoDialog.last_folder):
            return ExportVideoDialog.last_folder
        movies = QStandardPaths.writableLocation(QStandardPaths.StandardLocation.MoviesLocation)
        return movies if movies and os.path.isdir(movies) else os.path.expanduser("~")

    def _on_export(self) -> None:
        clip = self.clip()
        if clip is None or self._loaded is None or self.export_running():
            return
        problem = self._clip_problem(*clip)
        if problem:
            self._set_status(problem, "error")
            return
        camera_id = self._loaded[0]
        camera = self._camera(camera_id)
        name = clip_export.default_clip_name(camera.name if camera else camera_id, clip[0])
        if self.export_mode.currentData() == "timelapse":
            name = f"{name[:-4]}_timelapse.mp4"
        suggested = os.path.join(self._save_folder(), name)
        path, _ = QFileDialog.getSaveFileName(self, "Export Video", suggested, "MP4 video (*.mp4)")
        if not path:
            return
        final = clip_export.with_mp4_suffix(path)
        # The save dialog asked about replacing `path`, not the name with
        # `.mp4` added.
        if final != path and os.path.exists(final):
            if not ask(
                self,
                "Export Video",
                f"{os.path.basename(final)} already exists. Replace it?",
                yes_text="Replace",
                no_text="Cancel",
                destructive=True,
            ):
                return
        ExportVideoDialog.last_folder = os.path.dirname(final)
        # The preview pauses: the export reads the same disk.
        if self._session_id is not None:
            self.timeline.stop_playback()
            self._control("playback.set_playing", playing=False)
        self._starting = True
        self._job = None
        self.export_mode.setEnabled(False)
        self.sample_interval.setEnabled(False)
        self.output_fps.setEnabled(False)
        self._poll_failures = 0
        self.show_button.hide()
        self.cancel_export_button.show()
        self.cancel_export_button.setEnabled(True)
        self.progress.setValue(0)
        self.progress.show()
        self._set_status("Starting the export…", "muted")
        self._update_export_button()
        params = clip_export.start_params(camera_id, clip[0], clip[1], final, overwrite=True)
        if self.export_mode.currentData() == "timelapse":
            params["timelapse"] = {
                "interval_sec": self.sample_interval.value(),
                "fps": self.output_fps.value(),
            }
        self._run([("export.start", params)], self._on_export_started)

    def _on_export_started(self, result: object) -> None:
        self._starting = False
        status = result[0] if isinstance(result, list) and result else None
        if not isinstance(status, dict):
            self._end_export_ui()
            self._set_status(f"Export failed: {result}", "error")
            return
        self._show_job(clip_export.ExportJob.from_json(status))
        if self._job is not None and not self._job.finished:
            self._poll_timer.start()

    def _poll(self) -> None:
        if self._job is None or self._job.finished or self._poll_worker is not None:
            return
        worker = self._run([("export.status", {"job_id": self._job.job_id})], self._on_job_status)
        self._poll_worker = worker
        worker.finished.connect(self._clear_poll_worker)

    def _clear_poll_worker(self) -> None:
        self._poll_worker = None

    def _on_job_status(self, result: object) -> None:
        status = result[0] if isinstance(result, list) and result else None
        if not isinstance(status, dict):
            self._poll_failures += 1
            logger.warning("Export status unavailable: %s", result)
            if self._poll_failures >= _MAX_POLL_FAILURES:
                self._poll_timer.stop()
                self._job = None
                self._end_export_ui()
                self._set_status(
                    "Lost track of the export (is the NeuroWatch service running?).", "error"
                )
            return
        self._poll_failures = 0
        self._show_job(clip_export.ExportJob.from_json(status))

    def _show_job(self, job: clip_export.ExportJob) -> None:
        self._job = job
        if not job.finished:
            self.progress.setValue(round(job.progress * 1000))
            self._set_status(clip_export.progress_text(job), "muted")
            return
        self._poll_timer.stop()
        self._end_export_ui()
        tone = {clip_export.DONE: "success", clip_export.CANCELLED: "warning"}.get(
            job.state, "error"
        )
        self._set_status(clip_export.result_text(job), tone)
        self.show_button.setVisible(job.state == clip_export.DONE)

    def _end_export_ui(self) -> None:
        self.export_mode.setEnabled(True)
        self.sample_interval.setEnabled(True)
        self.output_fps.setEnabled(True)
        self.progress.hide()
        self.cancel_export_button.hide()
        self._update_export_button()

    def _cancel_export(self) -> None:
        if self._job is None or self._job.finished:
            return
        self.cancel_export_button.setEnabled(False)
        self._set_status("Cancelling the export…", "muted")
        self._run([("export.cancel", {"job_id": self._job.job_id})])

    def _on_verify(self) -> None:
        folder = self._save_folder()
        if self._job is not None and self._job.path:
            folder = os.path.dirname(self._job.path)
        path, _ = QFileDialog.getOpenFileName(
            self, "Verify Export", folder, export_verify.FILE_FILTER
        )
        if not path:
            return
        self.verify_button.setEnabled(False)
        self._set_status(f"Checking {os.path.basename(path)}…", "muted")
        self._run([("export.verify", {"path": path})], self._on_verified)

    def _on_verified(self, result: object) -> None:
        self.verify_button.setEnabled(True)
        answer = result[0] if isinstance(result, list) and result else result
        text, tone = export_verify.verification_text(answer)
        self._set_status(text, tone)

    def evidence_pack_prefill(self) -> evidence_pack.Prefill:
        """What the evidence pack window starts with: this camera, and the clip
        once recordings are loaded (else the range)."""
        camera_id = self._loaded[0] if self._loaded else self.camera_combo.currentData()
        clip = self.clip()
        start, end = (
            clip if clip else (_ms(self.from_edit.dateTime()), _ms(self.to_edit.dateTime()))
        )
        preset = self._event_preset[0] if self._event_preset else None
        source = "custom"
        ids: tuple[int, ...] = ()
        if preset is not None and preset.camera_id == camera_id:
            member_ids = getattr(preset, "member_ids", None)
            if isinstance(member_ids, tuple) and member_ids:
                source, ids = "review_item", tuple(member_ids)
            else:
                source = "bookmark" if preset.kind == "bookmark" else "event"
                ids = (preset.id,)
        return evidence_pack.Prefill(
            camera_ids=(str(camera_id),) if camera_id else (),
            start_ms=int(start),
            end_ms=int(end),
            source_kind=source,
            event_ids=ids,
        )

    def _on_evidence_pack(self) -> None:
        from neurowatch.dialogs.evidence_pack_dialog import EvidencePackDialog
        from neurowatch.utils.dialogs import run_dialog

        if self._session_id is not None:
            self.timeline.stop_playback()
            self._control("playback.set_playing", playing=False)
        dialog = EvidencePackDialog(
            self._cameras,
            self._endpoint,
            self,
            prefill=self.evidence_pack_prefill(),
            watermark_default=self._watermark_default,
        )
        try:
            run_dialog(dialog)
        finally:
            dialog.shutdown()

    def _show_in_folder(self) -> None:
        if self._job is not None and self._job.path:
            folder = os.path.dirname(self._job.path)
            QDesktopServices.openUrl(QUrl.fromLocalFile(folder))

    def _set_status(self, text: str, tone: str) -> None:
        self.status_label.setText(text)
        set_status_tone(self.status_label, tone)
        self.status_label.setVisible(bool(text))

    # ------------------------------------------------------------------
    # Closing
    # ------------------------------------------------------------------

    def reject(self) -> None:
        if self.export_running():
            if not ask(
                self,
                "Export Video",
                "An export is still running. Stop it and close?",
                yes_text="Stop export",
                no_text="Keep exporting",
                destructive=True,
            ):
                return
            if self._job is not None:
                self._run([("export.cancel", {"job_id": self._job.job_id})])
        self.shutdown()
        super().reject()

    def shutdown(self) -> None:
        """Stop polling and close the preview session (idempotent)."""
        if self._closed:
            return
        self._poll_timer.stop()
        self._close_preview()
        self._closed = True
