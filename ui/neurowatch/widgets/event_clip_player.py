"""A small player for the selected event's clip, with **Download Clip**.

Used by the event details of the Events tab and of Playback's event list.
Selecting an event plays its clip: from the camera's *before* padding ahead
of the event's start to its *after* padding past the end
(:func:`neurowatch.models.event_clips.event_clip`), cut to the footage that
was saved, and it pauses at the clip's end. **Download Clip** saves that same
range as an MP4 in NeuroWatch's exports folder (``export.start`` with no
path), and **Show in Folder** opens it.

Every IPC call runs off the GUI thread (``runner``); the picture comes from
the playback session's shared memory, as in the export window.
"""

from __future__ import annotations

import logging
import os
import time
from collections.abc import Callable, Mapping
from typing import Any, Protocol

from PySide6.QtCore import QElapsedTimer, QSize, Qt, QThread, QTimer, QUrl, Signal
from PySide6.QtGui import QDesktopServices, QHideEvent, QResizeEvent
from PySide6.QtWidgets import (
    QHBoxLayout,
    QLabel,
    QProgressBar,
    QPushButton,
    QSizePolicy,
    QVBoxLayout,
    QWidget,
)

from neurowatch.ipc.frame_reader import FrameReaderThread
from neurowatch.ipc.sync_client import SyncIpcClient
from neurowatch.models import clip_export
from neurowatch.models.camera import CameraConfig
from neurowatch.models.event_clips import (
    EventClip,
    camera_padding,
    clip_notes,
    event_clip,
    padding_text,
    requested_range,
)
from neurowatch.models.events import PLAYBACK_KINDS, Event
from neurowatch.theme import set_button_variant, set_label_role, set_status_tone
from neurowatch.utils.threads import Worker
from neurowatch.widgets.cell_widget import CellWidget

logger = logging.getLogger(__name__)

Call = tuple[str, dict[str, Any]]
Handler = Callable[[object], None]
#: Runs IPC calls in order off the GUI thread, then hands ``handler`` the list
#: of results (or the first exception) on the GUI thread.
Runner = Callable[[list[Call], Handler | None], None]

#: Wait this long after a selection before loading: arrow keys run through
#: rows without opening a session for each.
SELECT_DELAY_MS = 250
#: The player's frame rate (one small picture).
PLAYER_FPS = 12.0
#: How often the shown position is updated.
TICK_MS = 250
#: Footage can run out a little before the clip's end (its last picture, or a
#: recording still being written): with no new picture for this long, this
#: close to the end, the clip has ended.
LAST_PICTURE_MS = 3000
NEAR_END_MS = 10_000
#: Status polls that may fail in a row before a download is given up on.
MAX_POLL_FAILURES = 5


class FrameSource(Protocol):
    def start(self) -> None: ...
    def stop(self) -> None: ...


class _Calls(Worker):
    done = Signal(object)

    def __init__(self, endpoint: str | None, calls: list[Call]) -> None:
        super().__init__()
        self._endpoint = endpoint
        self._calls = calls

    def run(self) -> None:
        try:
            client = SyncIpcClient(endpoint=self._endpoint or None)
            self.done.emit([client.call(method, params) for method, params in self._calls])
        except Exception as exc:  # shown in the player, never raised in Qt
            self.done.emit(exc)


# Calls outlive a closed player (closing its session); kept until they end.
_LIVE: set[QThread] = set()


def thread_runner(endpoint: str | None) -> Runner:
    """A :data:`Runner` with a worker thread per batch of calls."""

    def run(calls: list[Call], handler: Handler | None) -> None:
        worker = _Calls(endpoint, calls)
        if handler is not None:
            worker.done.connect(handler)
        _LIVE.add(worker)

        def _finished(done: _Calls = worker) -> None:
            _LIVE.discard(done)
            done.deleteLater()

        worker.finished.connect(_finished)
        worker.start()

    return run


def _first(result: object) -> object:
    return result[0] if isinstance(result, list) and result else None


def coverage_of(result: object, start_ms: int, end_ms: int) -> list[tuple[int, int]]:
    """Saved footage in ``[start_ms, end_ms)`` from a ``playback.get_timeline``
    answer (a recording still being written ends at ``end_ms``)."""
    segments = _first(result)
    ranges: list[tuple[int, int]] = []
    for segment in segments if isinstance(segments, list) else []:
        if not isinstance(segment, dict):
            continue
        raw_start, raw_end = segment.get("start_ms"), segment.get("end_ms")
        if not isinstance(raw_start, int | float):
            continue
        seg_end = int(raw_end) if isinstance(raw_end, int | float) else end_ms
        seg_start, seg_end = max(start_ms, int(raw_start)), min(end_ms, seg_end)
        if seg_end > seg_start:
            ranges.append((seg_start, seg_end))
    return ranges


class _Screen(QWidget):
    """Holds the video at 16:9 across the width it has. A bare tile has no
    height of its own, and a layout squeezed it to a strip."""

    def __init__(self, video: QWidget) -> None:
        super().__init__()
        self.setSizePolicy(QSizePolicy.Policy.Expanding, QSizePolicy.Policy.Preferred)
        self.setMinimumHeight(90)
        self._video = video
        video.setParent(self)

    def hasHeightForWidth(self) -> bool:  # noqa: N802
        return True

    def heightForWidth(self, width: int) -> int:  # noqa: N802
        return max(90, round(width * 9 / 16))

    def sizeHint(self) -> QSize:
        return QSize(320, 180)

    def resizeEvent(self, event: QResizeEvent) -> None:
        super().resizeEvent(event)
        # Never wider than its height allows: no bars beside the picture.
        width = min(self.width(), round(self.height() * 16 / 9))
        height = min(self.height(), round(width * 9 / 16))
        self._video.setGeometry((self.width() - width) // 2, 0, width, height)


class EventClipPlayer(QWidget):
    """The selected event's clip: picture, play/pause, position, download."""

    #: The video replaced the event's saved picture (True), or went (False).
    video_shown = Signal(bool)

    def __init__(
        self,
        endpoint: str | None,
        *,
        runner: Runner | None = None,
        frames: Callable[[str], FrameSource] | None = None,
        clock: Callable[[], int] | None = None,
        parent: QWidget | None = None,
    ) -> None:
        super().__init__(parent)
        self.setObjectName("eventClipPlayer")
        self._run = runner or thread_runner(endpoint)
        self._frames = frames or (lambda key: FrameReaderThread(key, max_emit_fps=PLAYER_FPS))
        self._clock = clock or (lambda: int(time.time() * 1000))
        self._cameras: dict[str, CameraConfig] = {}
        self._padding: dict[str, tuple[int, int]] = {}
        self._event: Event | None = None
        self._padding_used = (0, 0)
        self._cutoff = 0
        self._clip: EventClip | None = None
        self._generation = 0
        self._session_id: str | None = None
        self._reader: FrameSource | None = None
        self._opening = False
        self._playing = False
        self._ended = False
        self._showing_video = False
        # Where the picture is: the last frame's recording time, else an
        # estimate from when play started.
        self._position: int | None = None
        self._framed = False
        # Replay seeks back to the start: until a picture from inside the clip
        # comes, one still on its way from its end does not end it again.
        self._seeking = False
        self._since = QElapsedTimer()
        self._since_position = 0
        self._pictured = QElapsedTimer()
        self._job: clip_export.ExportJob | None = None
        self._starting_job = False
        self._polling = False
        self._poll_failures = 0

        layout = QVBoxLayout(self)
        layout.setContentsMargins(0, 0, 0, 0)
        layout.setSpacing(6)
        self._video = CellWidget()
        self._video.set_mode("playback")
        self._screen = _Screen(self._video)
        self._screen.hide()
        layout.addWidget(self._screen)

        controls = QHBoxLayout()
        controls.setSpacing(8)
        self._play = QPushButton("Play")
        self._play.setAccessibleName("Play or pause the event clip")
        set_button_variant(self._play, "secondary")
        self._play.clicked.connect(self.toggle)
        controls.addWidget(self._play)
        self._length = QLabel()
        self._length.setObjectName("eventClipLength")
        self._length.setTextFormat(Qt.TextFormat.PlainText)
        set_label_role(self._length, "hint")
        controls.addWidget(self._length, 1)
        self._download = QPushButton("Download Clip")
        self._download.setToolTip("Save this clip, with its padding, as an MP4 file")
        self._download.setAccessibleName("Download the event clip as an MP4 file")
        set_button_variant(self._download, "secondary")
        self._download.clicked.connect(self.download)
        controls.addWidget(self._download)
        layout.addLayout(controls)

        self._status = QLabel()
        self._status.setObjectName("eventClipStatus")
        self._status.setWordWrap(True)
        self._status.setTextFormat(Qt.TextFormat.PlainText)
        self._status.hide()
        layout.addWidget(self._status)

        saving = QHBoxLayout()
        saving.setSpacing(8)
        self._progress = QProgressBar()
        self._progress.setRange(0, 1000)
        self._progress.setTextVisible(False)
        self._progress.setFixedHeight(6)
        self._progress.hide()
        saving.addWidget(self._progress, 1)
        layout.addLayout(saving)
        downloaded = QHBoxLayout()
        downloaded.setSpacing(8)
        self._saved = QLabel()
        self._saved.setObjectName("eventClipSaved")
        self._saved.setWordWrap(True)
        self._saved.setTextFormat(Qt.TextFormat.PlainText)
        self._saved.hide()
        downloaded.addWidget(self._saved, 1)
        self._show_folder = QPushButton("Show in Folder")
        set_button_variant(self._show_folder, "ghost")
        self._show_folder.clicked.connect(self._open_folder)
        self._show_folder.hide()
        downloaded.addWidget(self._show_folder)
        layout.addLayout(downloaded)

        self._select_timer = QTimer(self)
        self._select_timer.setSingleShot(True)
        self._select_timer.setInterval(SELECT_DELAY_MS)
        self._select_timer.timeout.connect(self._load)
        self._tick_timer = QTimer(self)
        self._tick_timer.setInterval(TICK_MS)
        self._tick_timer.timeout.connect(self._tick)
        self._poll_timer = QTimer(self)
        self._poll_timer.setInterval(clip_export.POLL_INTERVAL_MS)
        self._poll_timer.timeout.connect(self._poll)
        self._show_idle()

    def sizeHint(self) -> QSize:
        layout = self.layout()
        return QSize(320, layout.sizeHint().height() if layout is not None else 40)

    def set_video_max_height(self, height: int) -> None:
        """Keep the video at most this tall, so what is under it stays in view."""
        self._screen.setMaximumHeight(height)

    # ------------------------------------------------------------------
    # What it plays
    # ------------------------------------------------------------------

    @property
    def clip(self) -> EventClip | None:
        """The loaded clip (after footage was looked at), or None."""
        return self._clip

    @property
    def session_id(self) -> str | None:
        return self._session_id

    @property
    def playing(self) -> bool:
        return self._playing

    @property
    def ended(self) -> bool:
        return self._ended

    @property
    def position_ms(self) -> int | None:
        return self._position

    def length_text(self) -> str:
        return self._length.text()

    def status_text(self) -> str:
        return self._status.text() if self._status.isVisibleTo(self) else ""

    def saved_text(self) -> str:
        return self._saved.text() if self._saved.isVisibleTo(self) else ""

    def set_cameras(self, cameras: list[CameraConfig]) -> None:
        """The cameras whose padding clips use (the recording settings)."""
        self._cameras = {camera.id: camera for camera in cameras}
        self._padding = {camera.id: camera_padding(camera) for camera in cameras}

    def padding_for(self, camera_id: str | None) -> tuple[int, int]:
        return self._padding.get(camera_id or "", camera_padding(None))

    @staticmethod
    def plays(event: Event | None) -> bool:
        """Whether an event has a clip to play (a camera's, with footage)."""
        return event is not None and event.camera_id is not None and event.kind in PLAYBACK_KINDS

    def set_event(self, event: Event | None) -> None:
        """Play ``event``'s clip (after a short pause), or nothing.

        The same event again (a live update, a list redraw) keeps playing; a
        download carries on whatever is selected.
        """
        if event is not None and self._event is not None and event.id == self._event.id:
            self._event = event
            return
        self._reset()
        self._event = event if self.plays(event) else None
        self.setVisible(self._event is not None)
        if self._event is None:
            return
        pre, post = self.padding_for(self._event.camera_id)
        self._padding_used = (pre, post)
        self._cutoff = self._clock()
        requested = requested_range(self._event, now_ms=self._cutoff, pre_sec=pre, post_sec=post)
        if requested is None:
            self._set_status("This event has no footage to play yet.", "warning")
            return
        self._length.setText(
            f"Clip {clip_export.format_length(requested[1] - requested[0])} · "
            f"{padding_text(pre, post)}"
        )
        self._set_status("Loading the recording…", "muted")
        self._select_timer.start()

    def _load(self) -> None:
        event = self._event
        if event is None or event.camera_id is None:
            return
        pre, post = self._padding_used
        requested = requested_range(event, now_ms=self._cutoff, pre_sec=pre, post_sec=post)
        if requested is None:
            return
        generation = self._generation
        params = {"camera_id": event.camera_id, "start_ms": requested[0], "end_ms": requested[1]}

        def _loaded(result: object) -> None:
            if generation == self._generation:
                self._on_timeline(result, requested)

        self._run([("playback.get_timeline", params)], _loaded)

    def _on_timeline(self, result: object, requested: tuple[int, int]) -> None:
        event = self._event
        if event is None:
            return
        if isinstance(result, Exception) or not isinstance(_first(result), list):
            self._set_status(f"Could not read the recordings: {result}", "error")
            self._play.setEnabled(False)
            return
        pre, post = self._padding_used
        clip = event_clip(
            event,
            now_ms=self._cutoff,
            pre_sec=pre,
            post_sec=post,
            coverage=coverage_of(result, *requested),
        )
        self._clip = clip
        if clip is None:
            self._length.setText(f"No footage · {padding_text(pre, post)}")
            self._set_status(
                "No recordings cover this event or its padding, so there is no clip.", "warning"
            )
            self._play.setEnabled(False)
            self._download.setEnabled(False)
            return
        self._length.setText(
            f"Clip {clip_export.format_length(clip.length_ms)} · {padding_text(pre, post)}"
        )
        notes = clip_notes(clip)
        self._set_status(". ".join(notes) + "." if notes else "", "warning" if notes else "muted")
        self._play.setEnabled(True)
        self._download.setEnabled(not self.download_running())
        # Hidden meanwhile (another tab): nothing decodes; Play opens it later.
        if self.isVisible():
            self._open(clip.bounds[0])

    # ------------------------------------------------------------------
    # Playing
    # ------------------------------------------------------------------

    def _open(self, at_ms: int) -> None:
        event = self._event
        if event is None or event.camera_id is None or self._opening:
            return
        self._opening = True
        generation = self._generation
        camera = self._cameras.get(event.camera_id)
        if camera is not None:
            self._video.set_camera(camera)

        def _opened(result: object) -> None:
            info = _first(result)
            session_id = str(info.get("session_id", "")) if isinstance(info, dict) else ""
            shm_key = str(info.get("shm_key", "")) if isinstance(info, dict) else ""
            if generation != self._generation:
                if session_id:
                    self._run([("playback.close", {"session_id": session_id})], None)
                return
            self._opening = False
            if not session_id or not shm_key:
                logger.warning("Event clip could not be opened: %s", result)
                self._set_status(
                    "The clip could not be played; Download Clip still works.", "error"
                )
                return
            self._session_id = session_id
            reader = self._frames(shm_key)
            identified = getattr(reader, "identified_frame_ready", None)
            if identified is not None:
                identified.connect(self._on_identified_frame)
            else:
                frame_ready = getattr(reader, "frame_ready", None)
                if frame_ready is not None:
                    frame_ready.connect(self._on_frame)
            reader.start()
            self._reader = reader
            self._started_at(at_ms)

        self._run(
            [("playback.open", {"camera_id": event.camera_id, "ts_ms": at_ms, "playing": True})],
            _opened,
        )

    def _started_at(self, at_ms: int) -> None:
        self._playing, self._ended = True, False
        self._seeking = False
        self._position = at_ms
        self._framed = False
        self._since_position = at_ms
        self._since.restart()
        self._tick_timer.start()
        self._play.setText("Pause")
        self._show_position()

    def _on_identified_frame(
        self,
        shm_id: str,
        data: bytes,
        width: int,
        height: int,
        fmt: str,
        _seq: object = 0,
        capture_us: object = 0,
        _observed_us: object = 0,
    ) -> None:
        if isinstance(capture_us, int) and capture_us > 0:
            self.picture_at(capture_us // 1000)
        self._on_frame(shm_id, data, width, height, fmt)

    def _on_frame(self, _shm_id: str, data: bytes, width: int, height: int, fmt: str) -> None:
        if self._session_id is None:
            return
        self._video.update_frame(data, width, height, fmt)
        if not self._showing_video:
            self._showing_video = True
            self._screen.show()
            self.video_shown.emit(True)

    def picture_at(self, at_ms: int) -> None:
        """A picture of ``at_ms`` (recording time) was shown: past the clip's
        end, playing pauses there."""
        if self._session_id is None or not self._playing:
            return
        if self._seeking:
            clip = self._clip
            if clip is not None and at_ms >= clip.bounds[1]:
                return
            self._seeking = False
        if not self._framed or at_ms != self._position:
            self._pictured.restart()
        self._framed = True
        self._position = at_ms
        self._check_end()

    def _tick(self) -> None:
        if self._playing and not self._framed:
            self._position = self._since_position + self._since.elapsed()
            self._check_end()
        elif self._playing and self._ran_out():
            self._pause(ended=True)
        self._show_position()

    def _ran_out(self) -> bool:
        clip = self._clip
        return (
            clip is not None
            and self._position is not None
            and clip.bounds[1] - self._position <= NEAR_END_MS
            and self._pictured.elapsed() >= LAST_PICTURE_MS
        )

    def _check_end(self) -> None:
        clip = self._clip
        if clip is not None and self._position is not None and self._position >= clip.bounds[1]:
            self._position = clip.bounds[1]
            self._pause(ended=True)
        self._show_position()

    def _pause(self, *, ended: bool = False) -> None:
        self._playing = False
        self._ended = ended
        self._tick_timer.stop()
        self._play.setText("Replay" if ended else "Play")
        if self._session_id is not None:
            self._run(
                [("playback.set_playing", {"session_id": self._session_id, "playing": False})],
                None,
            )

    def toggle(self) -> None:
        """Play, pause, or play the ended clip again from its start."""
        clip = self._clip
        if clip is None:
            return
        if self._session_id is None:
            self._open(clip.bounds[0])
        elif self._playing:
            self._pause()
        else:
            at = clip.bounds[0] if self._ended or self._position is None else self._position
            calls: list[Call] = []
            if self._ended:
                calls.append(("playback.seek", {"session_id": self._session_id, "ts_ms": at}))
            calls.append(
                ("playback.set_playing", {"session_id": self._session_id, "playing": True})
            )
            self._run(calls, None)
            seeking = self._ended
            self._started_at(at)
            self._seeking = seeking

    def _show_position(self) -> None:
        clip = self._clip
        if clip is None or self._position is None:
            return
        # The recording's own time on the picture, not the time now.
        self._video.set_overlay_timestamp(self._position)
        into = min(max(0, self._position - clip.bounds[0]), clip.length_ms)
        pre, post = self._padding_used
        self._length.setText(
            f"{clip_export.format_length(into)} / {clip_export.format_length(clip.length_ms)} · "
            f"{padding_text(pre, post)}"
        )

    def _close_session(self) -> None:
        self._tick_timer.stop()
        if self._reader is not None:
            self._reader.stop()
            self._reader = None
        if self._session_id is not None:
            self._run([("playback.close", {"session_id": self._session_id})], None)
            self._session_id = None
        self._playing = False
        self._opening = False
        if self._showing_video:
            self._showing_video = False
            self._screen.hide()
            self.video_shown.emit(False)

    def _reset(self) -> None:
        self._generation += 1
        self._select_timer.stop()
        self._close_session()
        self._event = None
        self._clip = None
        self._ended = False
        self._position = None
        self._play.setText("Play")
        self._play.setEnabled(False)
        self._download.setEnabled(False)
        self._length.setText("")
        self._set_status("", "muted")

    def _show_idle(self) -> None:
        self._reset()
        self.hide()

    def stop(self) -> None:
        """Nothing selected, or the page closes: close the session. A
        download carries on."""
        self._show_idle()

    def shutdown(self) -> None:
        """The window closes: stop following the download too."""
        self.stop()
        self._poll_timer.stop()

    def hideEvent(self, event: QHideEvent) -> None:
        # Another tab: the session goes; Play opens it again where the clip starts.
        super().hideEvent(event)
        if self._session_id is not None or self._opening:
            self._generation += 1
            self._close_session()
            self._play.setText("Play")
            self._ended = False
            self._position = None

    # ------------------------------------------------------------------
    # Download
    # ------------------------------------------------------------------

    def download_running(self) -> bool:
        return self._starting_job or (self._job is not None and not self._job.finished)

    def download(self) -> None:
        """Save the clip as an MP4 in NeuroWatch's exports folder."""
        clip, event = self._clip, self._event
        if clip is None or event is None or event.camera_id is None or self.download_running():
            return
        problem = clip_export.check_clip(*clip.bounds)
        if problem:
            self._set_saved(problem, "error")
            return
        self._starting_job = True
        self._job = None
        self._poll_failures = 0
        self._download.setEnabled(False)
        self._show_folder.hide()
        self._progress.setValue(0)
        self._progress.show()
        self._set_saved("Saving the clip…", "muted")
        # No path: the recorder names the file and never replaces one.
        params = {
            "camera_id": event.camera_id,
            "start_ms": clip.bounds[0],
            "end_ms": clip.bounds[1],
            "overwrite": False,
        }
        self._run([("export.start", params)], self._on_started)

    def _on_started(self, result: object) -> None:
        self._starting_job = False
        status = _first(result)
        if not isinstance(status, dict):
            self._end_download()
            self._set_saved(f"The clip could not be saved: {result}", "error")
            return
        self._show_job(clip_export.ExportJob.from_json(status))
        if self._job is not None and not self._job.finished:
            self._poll_timer.start()

    def _poll(self) -> None:
        if self._job is None or self._job.finished or self._polling:
            return
        self._polling = True
        self._run([("export.status", {"job_id": self._job.job_id})], self._on_status)

    def _on_status(self, result: object) -> None:
        self._polling = False
        status = _first(result)
        if not isinstance(status, dict):
            self._poll_failures += 1
            if self._poll_failures >= MAX_POLL_FAILURES:
                self._poll_timer.stop()
                self._job = None
                self._end_download()
                self._set_saved(
                    "Lost track of the download (is the NeuroWatch service running?).", "error"
                )
            return
        self._poll_failures = 0
        self._show_job(clip_export.ExportJob.from_json(status))

    def _show_job(self, job: clip_export.ExportJob) -> None:
        self._job = job
        if not job.finished:
            self._progress.setValue(round(job.progress * 1000))
            self._set_saved(f"Saving the clip… {round(job.progress * 100)}%", "muted")
            return
        self._poll_timer.stop()
        self._end_download()
        tone = {clip_export.DONE: "success", clip_export.CANCELLED: "warning"}.get(
            job.state, "error"
        )
        self._set_saved(clip_export.result_text(job), tone)
        self._show_folder.setVisible(job.state == clip_export.DONE and bool(job.path))

    def _end_download(self) -> None:
        self._progress.hide()
        self._download.setEnabled(self._clip is not None)

    def _open_folder(self) -> None:
        if self._job is not None and self._job.path:
            QDesktopServices.openUrl(QUrl.fromLocalFile(os.path.dirname(self._job.path)))

    # ------------------------------------------------------------------

    def _set_status(self, text: str, tone: str) -> None:
        self._status.setText(text)
        set_status_tone(self._status, tone)
        self._status.setVisible(bool(text))

    def _set_saved(self, text: str, tone: str) -> None:
        self._saved.setText(text)
        set_status_tone(self._saved, tone)
        self._saved.setVisible(bool(text))


def padding_by_camera(cameras: list[CameraConfig]) -> Mapping[str, tuple[int, int]]:
    """Each camera's clip padding, for the event rows."""
    return {camera.id: camera_padding(camera) for camera in cameras}
