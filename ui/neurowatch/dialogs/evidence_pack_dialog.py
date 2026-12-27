"""Evidence Pack: one incident from several cameras, saved as one signed folder
or ``.zip`` for handing over.

Choose the cameras, the time range, a title and notes, how the clips are
saved, and where. The backend makes the pack in the background at low
priority (``export.pack_start``, ``crates/nw-backend/src/export/pack``):
a clip per camera, a contact sheet, a summary and one signed manifest. The
window follows it (``export.pack_status``), shows each step, can cancel it
(``export.pack_cancel``) and, once done, shows the pack's path, how many
files it holds, whether it was signed and the key's fingerprint. Which
cameras have recordings in the range comes from ``export.pack_cameras``.

Every IPC call runs on a worker thread, so the window never waits on the
recorder; closing it during a pack asks first and cancels the pack.
"""

from __future__ import annotations

import logging
import os
from collections.abc import Callable
from typing import Any, ClassVar

from PySide6.QtCore import QDateTime, QSize, QStandardPaths, Qt, QTimer, QUrl
from PySide6.QtGui import QDesktopServices
from PySide6.QtWidgets import (
    QCheckBox,
    QComboBox,
    QDateTimeEdit,
    QDialog,
    QFileDialog,
    QFormLayout,
    QHBoxLayout,
    QLabel,
    QLineEdit,
    QListWidget,
    QListWidgetItem,
    QPlainTextEdit,
    QProgressBar,
    QPushButton,
    QSizePolicy,
    QWidget,
)

from neurowatch.dialogs.message import ask
from neurowatch.models import evidence_pack, watermark
from neurowatch.models.camera import CameraConfig
from neurowatch.theme import (
    apply_dialog_theme,
    set_button_variant,
    set_label_role,
    set_status_tone,
    style_calendar,
)
from neurowatch.utils import recorder_time
from neurowatch.utils.forms import ShortLabel
from neurowatch.widgets.event_clip_player import Runner, thread_runner
from neurowatch.widgets.wheel_guard import guard_wheel
from neurowatch.widgets.window_chrome import install_dialog_chrome, resize_window

logger = logging.getLogger(__name__)

_TIME_FORMAT = "yyyy-MM-dd HH:mm:ss"
#: Status polls that may fail in a row before the pack is given up on.
MAX_POLL_FAILURES = 5
#: Wait this long after the range changes before asking which cameras have
#: recordings in it (typing a time changes it on every key).
CAMERAS_DELAY_MS = 400
DEFAULT_WIDTH = 720
DEFAULT_HEIGHT = 760
_ROLE_ID = Qt.ItemDataRole.UserRole


class EvidencePackDialog(QDialog):
    """Make an evidence pack from several cameras' recordings."""

    #: The folder the last pack was saved to ("" : NeuroWatch's exports folder).
    last_folder: ClassVar[str] = ""

    def __init__(
        self,
        cameras: list[CameraConfig],
        endpoint: str,
        parent: QWidget | None = None,
        *,
        prefill: evidence_pack.Prefill | None = None,
        watermark_default: bool = False,
        runner: Runner | None = None,
    ) -> None:
        super().__init__(parent)
        self.setWindowTitle("Evidence Pack")
        apply_dialog_theme(self)
        self._cameras = list(cameras)
        self._endpoint = endpoint
        self._watermark_default = watermark_default
        self._runner = runner or thread_runner(endpoint)
        self._prefill = prefill
        self._closed = False
        self._job: evidence_pack.PackJob | None = None
        self._starting = False
        self._polling = False
        self._poll_failures = 0
        self._choices: dict[str, evidence_pack.PackChoice] = {}
        self._cameras_generation = 0
        self._folder = EvidencePackDialog.last_folder
        self._poll_timer = QTimer(self)
        self._poll_timer.setInterval(evidence_pack.POLL_INTERVAL_MS)
        self._poll_timer.timeout.connect(self._poll)
        self._cameras_timer = QTimer(self)
        self._cameras_timer.setSingleShot(True)
        self._cameras_timer.setInterval(CAMERAS_DELAY_MS)
        self._cameras_timer.timeout.connect(self._ask_cameras)

        layout = install_dialog_chrome(self, "Evidence pack", resizable=True)
        intro = QLabel(
            "Save one incident from several cameras as one folder or .zip: a clip per "
            "camera, a contact sheet, a summary and one signed manifest for all of it. "
            "Live view and recording carry on while it is made."
        )
        intro.setObjectName("dialogSubtitle")
        intro.setWordWrap(True)
        layout.addWidget(intro)

        form = QFormLayout()
        form.setFieldGrowthPolicy(QFormLayout.FieldGrowthPolicy.ExpandingFieldsGrow)
        self.camera_list = QListWidget()
        self.camera_list.setAccessibleName("Cameras in the pack")
        self.camera_list.setMinimumHeight(140)
        chosen = set(prefill.camera_ids) if prefill else set()
        for camera in self._cameras:
            item = QListWidgetItem(camera.name or camera.id[:8])
            item.setData(_ROLE_ID, camera.id)
            item.setFlags(item.flags() | Qt.ItemFlag.ItemIsUserCheckable)
            item.setCheckState(
                Qt.CheckState.Checked if camera.id in chosen else Qt.CheckState.Unchecked
            )
            self.camera_list.addItem(item)
        self.camera_list.itemChanged.connect(self._on_camera_toggled)
        form.addRow("Cameras", self.camera_list)
        self.camera_hint = QLabel("")
        self.camera_hint.setWordWrap(True)
        set_label_role(self.camera_hint, "hint")
        # As wide as the list above: at its own width it wrapped halfway and
        # lost its second line.
        self.camera_hint.setSizePolicy(QSizePolicy.Policy.Expanding, QSizePolicy.Policy.Preferred)
        form.addRow("", self.camera_hint)

        now = recorder_time.now_ms()
        start_ms = prefill.start_ms if prefill else now - now % 60_000 - 600_000
        end_ms = prefill.end_ms if prefill else now - now % 60_000
        self.from_edit = self._datetime_edit(start_ms, "Pack start")
        self.to_edit = self._datetime_edit(end_ms, "Pack end")
        span = QHBoxLayout()
        span.addWidget(self.from_edit)
        span.addWidget(QLabel("to"))
        span.addWidget(self.to_edit)
        span.addStretch()
        form.addRow("Time", span)
        for edit in (self.from_edit, self.to_edit):
            edit.dateTimeChanged.connect(self._on_range_changed)

        self.title_edit = QLineEdit(prefill.title if prefill else "")
        self.title_edit.setMaxLength(evidence_pack.MAX_TITLE_CHARS)
        self.title_edit.setPlaceholderText("What happened (also part of the pack's name)")
        self.title_edit.setAccessibleName("Incident title")
        form.addRow("Title", self.title_edit)
        self.notes_edit = QPlainTextEdit()
        self.notes_edit.setPlaceholderText("Notes for whoever receives the pack (optional)")
        self.notes_edit.setAccessibleName("Incident notes")
        self.notes_edit.setFixedHeight(80)
        self.notes_edit.textChanged.connect(self._update_start_button)
        form.addRow("Notes", self.notes_edit)

        self.format_combo = QComboBox()
        self.format_combo.setAccessibleName("Save as")
        self.format_combo.addItem("Folder", evidence_pack.FOLDER)
        self.format_combo.addItem("ZIP archive (.zip)", evidence_pack.ZIP)
        form.addRow("Save as", self.format_combo)
        self.compatibility_combo = QComboBox()
        self.compatibility_combo.setAccessibleName("Video")
        self.compatibility_combo.addItem("Original video", evidence_pack.ORIGINAL)
        self.compatibility_combo.addItem("Play anywhere (H.264)", evidence_pack.H264)
        self.compatibility_combo.setToolTip(
            "Original video copies each camera's video as recorded; Play anywhere converts "
            "H.265 cameras to H.264 so any player opens the clips (slower, larger files)"
        )
        form.addRow("Video", self.compatibility_combo)
        self.burn_check = QCheckBox("Burn in timestamp")
        self.burn_check.setToolTip(
            "Draw each picture's recording time into the clips (converts them to H.264)"
        )
        form.addRow("", self.burn_check)

        place = QHBoxLayout()
        self.folder_label = ShortLabel(Qt.TextElideMode.ElideMiddle)
        self.folder_button = QPushButton("Choose…")
        self.folder_button.setAccessibleName("Choose the folder to save the pack in")
        set_button_variant(self.folder_button, "secondary")
        self.folder_button.clicked.connect(self._choose_folder)
        self.default_folder_button = QPushButton("Use Exports Folder")
        set_button_variant(self.default_folder_button, "ghost")
        self.default_folder_button.clicked.connect(lambda: self._set_folder(""))
        place.addWidget(self.folder_label, 1)
        place.addWidget(self.folder_button)
        place.addWidget(self.default_folder_button)
        form.addRow("Save in", place)
        layout.addLayout(form)

        self.watermark_note = QLabel(
            "Watermarked cameras are always watermarked in the pack; without an H.264 "
            "encoder they are left out, and the summary says so."
        )
        self.watermark_note.setWordWrap(True)
        set_label_role(self.watermark_note, "hint")
        layout.addWidget(self.watermark_note)

        self.status_label = QLabel("")
        self.status_label.setWordWrap(True)
        self.status_label.setTextInteractionFlags(Qt.TextInteractionFlag.TextSelectableByMouse)
        self.status_label.hide()
        layout.addWidget(self.status_label)
        self.progress = QProgressBar()
        self.progress.setRange(0, 1000)
        self.progress.setTextVisible(False)
        self.progress.setAccessibleName("Evidence pack progress")
        self.progress.hide()
        layout.addWidget(self.progress)
        layout.addStretch(1)
        layout.addLayout(self._build_button_row())

        self._wheel_guard = guard_wheel(
            self, self.from_edit, self.to_edit, self.format_combo, self.compatibility_combo
        )
        resize_window(self, QSize(DEFAULT_WIDTH, DEFAULT_HEIGHT).expandedTo(self.minimumSizeHint()))
        self._set_folder(self._folder)
        self._show_watermark_note()
        if not self._cameras:
            self._set_status("Add a camera first: there is nothing to export.", "muted")
        self._update_start_button()
        self._cameras_timer.start()

    # ------------------------------------------------------------------
    # Layout
    # ------------------------------------------------------------------

    def _build_button_row(self) -> QHBoxLayout:
        row = QHBoxLayout()
        self.show_button = QPushButton("Show in Folder")
        set_button_variant(self.show_button, "secondary")
        self.show_button.clicked.connect(self._show_in_folder)
        self.show_button.hide()
        self.cancel_button = QPushButton("Cancel Pack")
        self.cancel_button.setAccessibleName("Cancel the evidence pack")
        set_button_variant(self.cancel_button, "danger")
        self.cancel_button.clicked.connect(self._cancel_pack)
        self.cancel_button.hide()
        self.close_button = QPushButton("Close")
        set_button_variant(self.close_button, "secondary")
        self.close_button.clicked.connect(self.reject)
        self.start_button = QPushButton("Make Pack")
        self.start_button.setAccessibleName("Make the evidence pack")
        set_button_variant(self.start_button, "primary")
        self.start_button.clicked.connect(self._on_start)
        row.addWidget(self.show_button)
        row.addWidget(self.cancel_button)
        row.addStretch()
        row.addWidget(self.close_button)
        row.addWidget(self.start_button)
        return row

    def _datetime_edit(self, at_ms: int, name: str) -> QDateTimeEdit:
        edit = recorder_time.datetime_edit(at_ms)
        edit.setToolTip(recorder_time.shown_in_text())
        edit.setDisplayFormat(_TIME_FORMAT)
        edit.setCalendarPopup(True)
        edit.setAccessibleName(name)
        style_calendar(edit.calendarWidget())
        return edit

    # ------------------------------------------------------------------
    # The request
    # ------------------------------------------------------------------

    def chosen_cameras(self) -> list[str]:
        """The ids of the checked cameras, in list order."""
        ids = []
        for row in range(self.camera_list.count()):
            item = self.camera_list.item(row)
            if item.checkState() == Qt.CheckState.Checked:
                ids.append(str(item.data(_ROLE_ID)))
        return ids

    def span(self) -> tuple[int, int]:
        """The chosen range (epoch ms)."""
        return (_ms(self.from_edit.dateTime()), _ms(self.to_edit.dateTime()))

    def _problem(self) -> str | None:
        start, end = self.span()
        return evidence_pack.check_request(
            self.chosen_cameras(),
            start,
            end,
            self.title_edit.text(),
            self.notes_edit.toPlainText(),
        )

    def running(self) -> bool:
        return self._starting or (self._job is not None and not self._job.finished)

    def _update_start_button(self) -> None:
        self.start_button.setEnabled(self._problem() is None and not self.running())

    def _on_camera_toggled(self, _item: QListWidgetItem) -> None:
        self._show_watermark_note()
        self._show_camera_hint()
        self._update_start_button()

    def _on_range_changed(self) -> None:
        self._update_start_button()
        self._cameras_timer.start()

    def _watermarked(self, camera_id: str) -> bool:
        choice = self._choices.get(camera_id)
        if choice is not None:
            return choice.watermarked
        camera = next((c for c in self._cameras if c.id == camera_id), None)
        return camera is not None and watermark.watermarked(
            camera.watermark, self._watermark_default
        )

    def _show_watermark_note(self) -> None:
        self.watermark_note.setVisible(any(self._watermarked(i) for i in self.chosen_cameras()))

    def _ask_cameras(self) -> None:
        """Which cameras have recordings in the range (shown in the list)."""
        if self._closed or not self._cameras:
            return
        start, end = self.span()
        if evidence_pack.check_request(["x"], start, end, "", "") is not None:
            return
        self._cameras_generation += 1
        generation = self._cameras_generation

        def _answered(result: object) -> None:
            if generation == self._cameras_generation:
                self._on_cameras(result)

        self._run(
            [
                (
                    "export.pack_cameras",
                    {"start_ms": start, "end_ms": end, "camera_ids": [c.id for c in self._cameras]},
                )
            ],
            _answered,
        )

    def _on_cameras(self, result: object) -> None:
        answer = result[0] if isinstance(result, list) and result else result
        if isinstance(answer, Exception) or not isinstance(answer, dict):
            # Only a hint: the pack itself says which cameras had nothing.
            logger.info("Evidence pack cameras unavailable: %s", answer)
            return
        self._choices = {choice.id: choice for choice in evidence_pack.choices_from(answer)}
        self.camera_list.blockSignals(True)
        try:
            for row in range(self.camera_list.count()):
                item = self.camera_list.item(row)
                camera_id = str(item.data(_ROLE_ID))
                camera = next((c for c in self._cameras if c.id == camera_id), None)
                name = (camera.name if camera else "") or camera_id[:8]
                choice = self._choices.get(camera_id)
                facts = []
                if choice is not None and not choice.has_recordings:
                    facts.append("no recordings in this time")
                if choice is not None and choice.watermarked:
                    facts.append("watermarked")
                item.setText(f"{name} — {', '.join(facts)}" if facts else name)
        finally:
            self.camera_list.blockSignals(False)
        self._show_watermark_note()
        self._show_camera_hint()

    def _show_camera_hint(self) -> None:
        chosen = self.chosen_cameras()
        empty = [i for i in chosen if i in self._choices and not self._choices[i].has_recordings]
        if chosen and len(empty) == len(chosen):
            text = "None of the chosen cameras has recordings in this time."
        elif empty:
            text = "Cameras without recordings in this time are listed in the summary, no clip."
        else:
            text = f"{len(chosen)} of at most {evidence_pack.MAX_CAMERAS} cameras chosen."
        self.camera_hint.setText(text)

    def _default_folder(self) -> str:
        movies = QStandardPaths.writableLocation(QStandardPaths.StandardLocation.MoviesLocation)
        return movies if movies and os.path.isdir(movies) else os.path.expanduser("~")

    def _choose_folder(self) -> None:
        folder = QFileDialog.getExistingDirectory(
            self, "Save the evidence pack in", self._folder or self._default_folder()
        )
        if folder:
            self._set_folder(folder)

    def _set_folder(self, folder: str) -> None:
        self._folder = folder if folder and os.path.isdir(folder) else ""
        self.folder_label.setText(self._folder or "NeuroWatch's exports folder")
        self.default_folder_button.setVisible(bool(self._folder))

    # ------------------------------------------------------------------
    # Workers
    # ------------------------------------------------------------------

    def _run(
        self,
        calls: list[tuple[str, dict[str, Any]]],
        handler: Callable[[object], None] | None = None,
    ) -> None:
        def _deliver(result: object) -> None:
            if not self._closed and handler is not None:
                handler(result)

        self._runner(calls, _deliver)

    # ------------------------------------------------------------------
    # Making the pack
    # ------------------------------------------------------------------

    def _on_start(self) -> None:
        if self.running():
            return
        problem = self._problem()
        if problem:
            self._set_status(problem, "error")
            return
        start, end = self.span()
        title = self.title_edit.text()
        pack_format = str(self.format_combo.currentData())
        path = ""
        if self._folder:
            path = evidence_pack.unused_path(
                self._folder, evidence_pack.pack_name(title, start, pack_format)
            )
        EvidencePackDialog.last_folder = self._folder
        prefill = self._prefill
        params = evidence_pack.start_params(
            self.chosen_cameras(),
            start,
            end,
            title=title,
            notes=self.notes_edit.toPlainText(),
            format=pack_format,
            compatibility=str(self.compatibility_combo.currentData()),
            burn_timestamp=self.burn_check.isChecked(),
            source_kind=prefill.source_kind if prefill else "custom",
            event_ids=prefill.event_ids if prefill else (),
            path=path,
        )
        self._starting = True
        self._job = None
        self._poll_failures = 0
        self._set_inputs_enabled(False)
        self.show_button.hide()
        self.cancel_button.show()
        self.cancel_button.setEnabled(True)
        self.progress.setValue(0)
        self.progress.show()
        self._set_status("Starting the evidence pack…", "muted")
        self._update_start_button()
        self._run([("export.pack_start", params)], self._on_started)

    def _on_started(self, result: object) -> None:
        self._starting = False
        status = result[0] if isinstance(result, list) and result else None
        if not isinstance(status, dict):
            self._end_running_ui()
            reason = str(result) if not isinstance(result, list) else "no answer"
            self._set_status(f"The evidence pack could not be started: {reason}", "error")
            return
        self._show_job(evidence_pack.PackJob.from_json(status))
        if self._job is not None and not self._job.finished:
            self._poll_timer.start()

    def _poll(self) -> None:
        if self._job is None or self._job.finished or self._polling:
            return
        self._polling = True
        self._run([("export.pack_status", {"job_id": self._job.job_id})], self._on_status)

    def _on_status(self, result: object) -> None:
        self._polling = False
        status = result[0] if isinstance(result, list) and result else None
        if not isinstance(status, dict):
            self._poll_failures += 1
            logger.warning("Evidence pack status unavailable: %s", result)
            if self._poll_failures >= MAX_POLL_FAILURES:
                self._poll_timer.stop()
                self._job = None
                self._end_running_ui()
                self._set_status(
                    "Lost track of the evidence pack (is the NeuroWatch service running?).",
                    "error",
                )
            return
        self._poll_failures = 0
        self._show_job(evidence_pack.PackJob.from_json(status))

    def _show_job(self, job: evidence_pack.PackJob) -> None:
        self._job = job
        if not job.finished:
            self.progress.setValue(round(job.progress * 1000))
            self._set_status(evidence_pack.progress_text(job), "muted")
            return
        self._poll_timer.stop()
        self._end_running_ui()
        tone = {
            evidence_pack.DONE: "success" if job.signature_state == "signed" else "warning",
            evidence_pack.CANCELLED: "warning",
        }.get(job.state, "error")
        lines = [evidence_pack.result_text(job)]
        if job.state == evidence_pack.DONE:
            lines.extend(evidence_pack.camera_lines(job))
        self._set_status("\n".join(lines), tone)
        self.show_button.setVisible(job.state == evidence_pack.DONE and bool(job.path))

    def _set_inputs_enabled(self, enabled: bool) -> None:
        for widget in (
            self.camera_list,
            self.from_edit,
            self.to_edit,
            self.title_edit,
            self.notes_edit,
            self.format_combo,
            self.compatibility_combo,
            self.burn_check,
            self.folder_button,
            self.default_folder_button,
        ):
            widget.setEnabled(enabled)

    def _end_running_ui(self) -> None:
        self._set_inputs_enabled(True)
        self.progress.hide()
        self.cancel_button.hide()
        self._update_start_button()

    def _cancel_pack(self) -> None:
        if self._job is None or self._job.finished:
            return
        if not ask(
            self,
            "Evidence Pack",
            "Stop making this evidence pack? Nothing of it is kept.",
            yes_text="Stop pack",
            no_text="Keep going",
            destructive=True,
        ):
            return
        self.cancel_button.setEnabled(False)
        self._set_status("Cancelling the evidence pack…", "muted")
        self._run([("export.pack_cancel", {"job_id": self._job.job_id})])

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
        if self.running():
            if not ask(
                self,
                "Evidence Pack",
                "The evidence pack is still being made. Stop it and close?",
                yes_text="Stop pack",
                no_text="Keep going",
                destructive=True,
            ):
                return
            if self._job is not None:
                self._run([("export.pack_cancel", {"job_id": self._job.job_id})])
        self.shutdown()
        super().reject()

    def shutdown(self) -> None:
        """Stop polling (idempotent). A cancel already sent still reaches the recorder."""
        if self._closed:
            return
        self._poll_timer.stop()
        self._cameras_timer.stop()
        self._closed = True


def _ms(value: QDateTime) -> int:
    return recorder_time.ms_from_qdatetime(value)
