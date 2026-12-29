"""Add a combined stream, or change one: what it shows, its cameras, its
address and login, and (under Advanced) its picture.

The recorder checks and stores it (``restream.add_stream`` /
``restream.update_stream``); the call runs on a worker thread and the window
closes once it is saved. A new stream can be added without changing anything:
the name, the address and the login are filled in. A generated password is
readable only while this window is open, since the recorder keeps no
readable copy.
"""

from __future__ import annotations

import logging
from collections.abc import Callable, Sequence
from dataclasses import replace
from typing import Any

from PySide6.QtCore import QSize, Qt, QTimer, Signal
from PySide6.QtGui import QGuiApplication, QStandardItemModel
from PySide6.QtWidgets import (
    QComboBox,
    QDialog,
    QDialogButtonBox,
    QFrame,
    QHBoxLayout,
    QLabel,
    QLineEdit,
    QListWidget,
    QListWidgetItem,
    QPushButton,
    QScrollArea,
    QSpinBox,
    QVBoxLayout,
    QWidget,
)

from neurowatch.dialogs.confirm import confirm_action
from neurowatch.models.restream import (
    DEFAULT_USERNAME,
    ENLARGED,
    KEPT_SECRET,
    LOGINS,
    MAX_FPS,
    MAX_INACTIVITY_SECS,
    MAX_TILES,
    MIN_INACTIVITY_SECS,
    RESOLUTIONS,
    VIDEO_FORMAT_HINTS,
    VIDEO_FORMATS,
    VIEW_HINTS,
    VIEW_KEYS,
    VIEW_LABELS,
    CombinedStream,
    RestreamSettings,
    free_name,
    free_path,
    generate_password,
    resolution_label,
)
from neurowatch.theme import (
    apply_form_theme,
    set_button_variant,
    set_label_role,
    set_status_tone,
    style_button_box,
)
from neurowatch.utils.reveal import keep_scroll_bar_space
from neurowatch.utils.screens import screen_of
from neurowatch.utils.threads import Worker
from neurowatch.widgets.form_parts import Fold, Segmented, settings_form
from neurowatch.widgets.window_chrome import install_dialog_chrome, resize_window

logger = logging.getLogger(__name__)

#: Calls the recorder: ``rpc(method, params, timeout)``.
Rpc = Callable[[str, dict[str, Any], float], Any]
ADD = "restream.add_stream"
UPDATE = "restream.update_stream"
NO_ENCODER = "This computer has no encoder"

_TIMEOUT_S = 5.0
_COPIED_MS = 1500
_NUMBER_WIDTH = 130
_SIZE = QSize(620, 720)
#: More cameras than this get a search field.
_SEARCH_FROM = 8
_ROWS_SHOWN = 7


class _Save(Worker):
    done = Signal(object)  # the recorder's answer, or Exception

    def __init__(self, rpc: Rpc, method: str, params: dict[str, Any]) -> None:
        super().__init__()
        self._call = (rpc, method, params)

    def run(self) -> None:
        rpc, method, params = self._call
        try:
            self.done.emit(rpc(method, params, _TIMEOUT_S))
        except Exception as exc:  # shown in the window, never raised in Qt
            self.done.emit(exc)


def _hint(text: str = "") -> QLabel:
    label = QLabel(text)
    label.setWordWrap(True)
    set_label_role(label, "hint")
    return label


class CombinedStreamDialog(QDialog):
    """A new combined stream, or with ``stream`` a change to it.

    ``others``: the combined streams there are; ``cameras``: (id, name) of
    each; ``page``: the page's saved settings, whose login a stream can use;
    A ``stream`` without a path could not be read and is set up again.
    ``base``: how every address begins (``rtsp://192.168.1.20:8554``);
    ``formats``: what this computer can encode, None when not known;
    ``kinds``: the types to choose from (the Smart page's has one).
    """

    saved = Signal(object)  # the recorder's answer: all restreaming settings

    def __init__(
        self,
        rpc: Rpc,
        *,
        others: Sequence[CombinedStream],
        cameras: Sequence[tuple[str, str]],
        page: RestreamSettings,
        base: str,
        formats: Sequence[str] | None = None,
        stream: CombinedStream | None = None,
        kinds: Sequence[str] = VIEW_KEYS,
        parent: QWidget | None = None,
    ) -> None:
        super().__init__(parent)
        self._rpc = rpc
        self._kinds = tuple(kinds)
        self._before = stream
        self._others = [other for other in others if stream is None or other.id != stream.id]
        self._page = page
        self._worker: _Save | None = None
        #: A password made here that nobody has copied yet.
        self._uncopied = ""
        #: The name and address follow the type and the name until typed in.
        self._own_name = stream is not None and bool(stream.name)
        self._own_path = stream is not None and bool(stream.path)
        shown = stream if stream is not None and stream.path else self._new(stream)
        # Cameras not listed (held by the licence, or gone) keep their place.
        known = {camera_id for camera_id, _ in cameras}
        self._unlisted = [c for c in shown.cameras or [] if c not in known]

        what = "SMARTV" if self._kinds == ("smart",) else "combined stream"
        title = f"Edit {what}" if stream else f"Add {what}"
        self.setWindowTitle(title)
        self.setMinimumWidth(520)
        apply_form_theme(self)
        layout = install_dialog_chrome(self, title, resizable=True)
        layout.setSpacing(12)
        area = QScrollArea()
        keep_scroll_bar_space(area)
        area.setWidgetResizable(True)
        area.setFrameShape(QFrame.Shape.NoFrame)
        body = QWidget()
        area.setWidget(body)
        column = QVBoxLayout(body)
        column.setContentsMargins(0, 0, 0, 0)
        column.setSpacing(8)
        layout.addWidget(area, 1)

        self.kind = Segmented((VIEW_LABELS[key], key) for key in self._kinds)
        if len(self._kinds) > 1:
            self._section(column, "Type")
            column.addWidget(self.kind)
        else:
            self.kind.setParent(self)
            self.kind.hide()
        self.kind_hint = _hint()
        column.addWidget(self.kind_hint)

        self._section(column, "Name")
        self.name_edit = QLineEdit(shown.name)
        self.name_edit.setMaxLength(64)
        self.name_edit.setAccessibleName("Combined stream name")
        column.addWidget(self.name_edit)

        self._build_cameras(column, cameras, shown)
        self._section(column, "Camera names in the video")
        self.show_names = Segmented((("Show", True), ("Hide", False)))
        self.show_names.set_value(shown.show_names)
        column.addWidget(self.show_names)
        self._build_enlarged(column, shown)

        self._section(column, "Address")
        address = QHBoxLayout()
        address.setSpacing(6)
        self.base_label = QLabel(f"{base}/views/")
        address.addWidget(self.base_label)
        self.path_edit = QLineEdit(shown.path)
        self.path_edit.setMaxLength(48)
        self.path_edit.setAccessibleName("End of the address")
        address.addWidget(self.path_edit, 1)
        column.addLayout(address)

        self._build_login(column, shown)
        self._build_advanced(column, shown, formats)
        column.addStretch(1)

        self.error_label = QLabel()
        self.error_label.setWordWrap(True)
        set_status_tone(self.error_label, "error")
        self.error_label.hide()
        layout.addWidget(self.error_label)
        buttons = QDialogButtonBox(
            QDialogButtonBox.StandardButton.Save | QDialogButtonBox.StandardButton.Cancel
        )
        self.save_button = buttons.button(QDialogButtonBox.StandardButton.Save)
        self.save_button.setText("Save" if stream else "Add Stream")
        buttons.accepted.connect(self._submit)
        buttons.rejected.connect(self.reject)
        style_button_box(buttons)
        layout.addWidget(buttons)

        self.kind.set_value(shown.kind)
        self._show_kind()
        self._show_cameras()
        self._show_login()
        self._show_format()
        self.kind.changed.connect(self._kind_changed)
        self.name_edit.textEdited.connect(self._name_typed)
        self.path_edit.textEdited.connect(self._path_typed)
        self._open_size()

    # -- building ------------------------------------------------------------

    def _new(self, damaged: CombinedStream | None) -> CombinedStream:
        """What a new stream starts as: ready to add. ``damaged``: one that
        could not be read, set up again."""
        kind = self._kinds[0]
        name = (damaged and damaged.name) or free_name(kind, {o.name for o in self._others})
        stream = CombinedStream(
            id=damaged.id if damaged else "",
            name=name,
            kind=kind,
            path=self._path_for(name, kind),
        )
        if not self._page.require_login:
            # Never open to everybody unasked.
            stream.login = "own"
            stream.username = DEFAULT_USERNAME
            stream.password = self._uncopied = generate_password()
        return stream

    def _path_for(self, name: str, kind: str) -> str:
        return free_path(name, kind, {other.path for other in self._others})

    @staticmethod
    def _section(column: QVBoxLayout, title: str) -> None:
        if column.count():
            column.addSpacing(8)
        label = QLabel(title)
        set_label_role(label, "sectionLabel")
        column.addWidget(label)

    def _build_cameras(
        self,
        column: QVBoxLayout,
        cameras: Sequence[tuple[str, str]],
        shown: CombinedStream,
    ) -> None:
        self._section(column, "Cameras")
        self.which = Segmented((("All cameras", True), ("Choose cameras", False)))
        self.which.set_value(shown.cameras is None)
        column.addWidget(self.which)
        self.cameras_hint = _hint()
        column.addWidget(self.cameras_hint)
        self.picker = QWidget()
        picker = QVBoxLayout(self.picker)
        picker.setContentsMargins(0, 0, 0, 0)
        picker.setSpacing(8)
        tools = QHBoxLayout()
        tools.setSpacing(8)
        self.search = QLineEdit()
        self.search.setPlaceholderText("Find a camera")
        self.search.setClearButtonEnabled(True)
        self.search.setAccessibleName("Find a camera")
        self.search.setVisible(len(cameras) > _SEARCH_FROM)
        self.search.textChanged.connect(self._filter)
        tools.addWidget(self.search, 1)
        self.tick_button = QPushButton("Tick All")
        self.untick_button = QPushButton("Untick All")
        for button, state in (
            (self.tick_button, Qt.CheckState.Checked),
            (self.untick_button, Qt.CheckState.Unchecked),
        ):
            set_button_variant(button, "secondary")
            button.setToolTip("The cameras listed below, as found")
            button.setAutoDefault(False)
            button.clicked.connect(lambda _c=False, s=state: self._tick(s))
            tools.addWidget(button)
        self.ticked_only = QPushButton("Ticked Only")
        set_button_variant(self.ticked_only, "secondary")
        self.ticked_only.setCheckable(True)
        self.ticked_only.setAutoDefault(False)
        self.ticked_only.setToolTip("List only the cameras in this stream")
        self.ticked_only.setVisible(len(cameras) > _SEARCH_FROM)
        self.ticked_only.toggled.connect(self._filter)
        tools.addWidget(self.ticked_only)
        if len(cameras) <= _SEARCH_FROM:
            tools.addStretch(1)
        picker.addLayout(tools)
        self.camera_list = QListWidget()
        self.camera_list.setAccessibleName("Cameras in this stream")
        self.camera_list.setHorizontalScrollBarPolicy(Qt.ScrollBarPolicy.ScrollBarAlwaysOff)
        # From all cameras to some: more than fit in the picture start unticked,
        # or picking 4 of 256 would begin with unticking them.
        every = {c for c, _ in cameras} if len(cameras) <= MAX_TILES else set()
        ticked = every if shown.cameras is None else set(shown.cameras)
        for camera_id, name in cameras:
            item = QListWidgetItem(name)
            item.setData(Qt.ItemDataRole.UserRole, camera_id)
            item.setFlags(item.flags() | Qt.ItemFlag.ItemIsUserCheckable)
            on = camera_id in ticked
            item.setCheckState(Qt.CheckState.Checked if on else Qt.CheckState.Unchecked)
            item.setToolTip(name)  # a long name ends in "…"
            self.camera_list.addItem(item)
        rows = max(1, min(_ROWS_SHOWN, self.camera_list.count()))
        row = max(self.camera_list.sizeHintForRow(0), 26)
        self.camera_list.setFixedHeight(rows * row + 2 * self.camera_list.frameWidth() + 12)
        picker.addWidget(self.camera_list)
        column.addWidget(self.picker)
        self.which.changed.connect(self._show_cameras)
        self.camera_list.itemChanged.connect(self._show_cameras)

    def _build_enlarged(self, column: QVBoxLayout, shown: CombinedStream) -> None:
        self.enlarged_part = QWidget()
        part = QVBoxLayout(self.enlarged_part)
        part.setContentsMargins(0, 8, 0, 0)
        part.setSpacing(8)
        self._section(part, "When a camera is enlarged, show its")
        self.enlarged = Segmented((label, key) for key, label, _ in ENLARGED)
        self.enlarged.set_value(shown.enlarged)
        part.addWidget(self.enlarged)
        self.enlarged_hint = _hint()
        part.addWidget(self.enlarged_hint)
        self._section(part, "Video wall")
        self.on_wall = Segmented((("Show as a tile", True), ("Do not show", False)))
        self.on_wall.set_value(shown.on_wall)
        part.addWidget(self.on_wall)
        wall_hint = _hint()
        wall_hint.setText(
            "A tile marked SMARTV on the video wall, to move and size like the others. "
            "Right-click it and choose Play to watch it there; until then it uses no CPU."
        )
        part.addWidget(wall_hint)
        column.addWidget(self.enlarged_part)
        self.enlarged.changed.connect(self._show_enlarged)
        self._show_enlarged()

    def _show_enlarged(self) -> None:
        hints = {key: hint for key, _, hint in ENLARGED}
        self.enlarged_hint.setText(hints[str(self.enlarged.value())])

    def _build_login(self, column: QVBoxLayout, shown: CombinedStream) -> None:
        self._section(column, "Login")
        self.login = Segmented((label, key) for key, label in LOGINS)
        self.login.set_value(shown.login)
        column.addWidget(self.login)
        self.login_hint = QLabel()
        self.login_hint.setWordWrap(True)
        column.addWidget(self.login_hint)
        self.own_login = QWidget()
        form = settings_form(own := QVBoxLayout(self.own_login))
        own.setContentsMargins(0, 0, 0, 0)
        self.username_edit = QLineEdit(shown.username)
        self.username_edit.setAccessibleName("User name for this stream")
        form.addRow("User name:", self.username_edit)
        line = QHBoxLayout()
        line.setSpacing(8)
        self.password_edit = QLineEdit(shown.password)
        self.password_edit.setAccessibleName("Password for this stream")
        line.addWidget(self.password_edit, 1)
        self.copy_button = QPushButton("Copy")
        self.copy_button.setAccessibleName("Copy the password")
        self.copy_button.clicked.connect(self._copy_password)
        self.new_password_button = QPushButton("New Password")
        self.new_password_button.setToolTip("Make another password nobody can guess")
        self.new_password_button.clicked.connect(self._make_password)
        for button in (self.copy_button, self.new_password_button):
            set_button_variant(button, "secondary")
            button.setAutoDefault(False)
            line.addWidget(button)
        form.addRow("Password:", line)
        column.addWidget(self.own_login)
        self.login.changed.connect(self._login_changed)
        self.password_edit.textChanged.connect(self._show_login)

    def _build_advanced(
        self, column: QVBoxLayout, shown: CombinedStream, formats: Sequence[str] | None
    ) -> None:
        column.addSpacing(8)
        self.advanced = Fold("Advanced", card=False, about="Size · Video format · Frame rate")
        form = settings_form(self.advanced.body)
        self.size_combo = QComboBox()
        for width, height in RESOLUTIONS:
            self.size_combo.addItem(resolution_label(width, height))
        size = (shown.width, shown.height)
        self.size_combo.setCurrentIndex(RESOLUTIONS.index(size))
        self.size_combo.setAccessibleName("Picture size")
        self.format_combo = QComboBox()
        self.format_combo.setAccessibleName("Video format")
        model = self.format_combo.model()
        assert isinstance(model, QStandardItemModel)
        self._missing: list[str] = []
        for index, (key, label) in enumerate(VIDEO_FORMATS):
            self.format_combo.addItem(label, key)
            if key != "auto" and formats is not None and key not in formats:
                model.item(index).setEnabled(False)
                self._missing.append(label)
        self.format_combo.setCurrentIndex(self.format_combo.findData(shown.codec))
        self.fps_spin = QSpinBox()
        self.fps_spin.setRange(1, MAX_FPS)
        self.fps_spin.setSuffix(" fps")
        self.fps_spin.setValue(shown.fps)
        self.fps_spin.setAccessibleName("Frame rate")
        self.inactivity_spin = QSpinBox()
        self.inactivity_spin.setRange(MIN_INACTIVITY_SECS, MAX_INACTIVITY_SECS)
        self.inactivity_spin.setSuffix(" s")
        self.inactivity_spin.setValue(shown.inactivity_secs)
        self.inactivity_spin.setAccessibleName("Keep after activity")
        self.inactivity_spin.setToolTip(
            "How long a camera stays in Motion View, or zoomed in on SMARTV, after its last "
            "activity"
        )
        for text, field in (
            ("Size:", self.size_combo),
            ("Video format:", self.format_combo),
            ("Frame rate:", self.fps_spin),
            ("Keep after activity:", self.inactivity_spin),
        ):
            field.setFixedWidth(_NUMBER_WIDTH)
            form.addRow(text, field)
        self._advanced_form = form
        self.format_hint = _hint()
        self.advanced.body.addWidget(self.format_hint)
        column.addWidget(self.advanced)
        self.format_combo.currentIndexChanged.connect(self._show_format)

    def _open_size(self) -> None:
        screen = screen_of(self)
        if screen is None:
            return
        free = screen.availableGeometry()
        size = QSize(
            min(_SIZE.width(), int(free.width() * 0.75)),
            min(_SIZE.height(), int(free.height() * 0.75)),
        )
        resize_window(self, size.expandedTo(self.minimumSizeHint()))

    # -- what follows what ---------------------------------------------------

    def _kind_changed(self) -> None:
        kind = str(self.kind.value())
        if not self._own_name:
            self.name_edit.setText(free_name(kind, {other.name for other in self._others}))
        self._follow_name()
        self._show_kind()

    def _show_kind(self) -> None:
        kind = str(self.kind.value())
        self.kind_hint.setText(VIEW_HINTS[kind])
        self._advanced_form.setRowVisible(self.inactivity_spin, kind != "stitched")
        self.enlarged_part.setVisible(kind == "smart")

    def _name_typed(self) -> None:
        self._own_name = True
        self._follow_name()

    def _path_typed(self) -> None:
        self._own_path = True

    def _follow_name(self) -> None:
        if not self._own_path:
            self.path_edit.setText(self._path_for(self.name_edit.text(), str(self.kind.value())))

    def _items(self) -> list[QListWidgetItem]:
        return [self.camera_list.item(i) for i in range(self.camera_list.count())]

    def _picked(self) -> list[str]:
        return [
            str(item.data(Qt.ItemDataRole.UserRole))
            for item in self._items()
            if item.checkState() == Qt.CheckState.Checked
        ]

    def _show_cameras(self) -> None:
        every = self.which.value() is True
        self.picker.setVisible(not every)
        total = self.camera_list.count()
        count = total if every else len(self._picked())
        text = "Cameras added later too." if every else f"{count} of {total} ticked."
        if count > MAX_TILES:
            text += (
                f" There is room for {MAX_TILES}: the last {count - MAX_TILES} in your camera "
                "list are not shown."
            )
        self.cameras_hint.setText(text)

    def _filter(self) -> None:
        words = self.search.text().strip().casefold()
        only = self.ticked_only.isChecked()
        for item in self._items():
            ticked = item.checkState() == Qt.CheckState.Checked
            item.setHidden(words not in item.text().casefold() or (only and not ticked))

    def _tick(self, state: Qt.CheckState) -> None:
        """Tick or untick the cameras the search shows (all without one)."""
        self.camera_list.blockSignals(True)
        for item in self._items():
            if not item.isHidden():
                item.setCheckState(state)
        self.camera_list.blockSignals(False)
        self.camera_list.viewport().update()
        self._show_cameras()

    def _login_changed(self) -> None:
        if self.login.value() == "own":
            if not self.username_edit.text():
                self.username_edit.setText(DEFAULT_USERNAME)
            if not self.password_edit.text():
                self._make_password()
        self._show_login()

    def _show_login(self) -> None:
        login = self.login.value()
        kept = self.password_edit.text() == KEPT_SECRET
        self.own_login.setVisible(login == "own")
        # A stored password is not known; a new one is read before it is saved.
        self.password_edit.setEchoMode(
            QLineEdit.EchoMode.Password if kept else QLineEdit.EchoMode.Normal
        )
        self.copy_button.setEnabled(bool(self.password_edit.text()) and not kept)
        open_to_all = "Warning: anyone on your network can watch this stream."
        tone = "hint"
        if login == "own":
            text = (
                "The saved password cannot be shown. Type or make a new one to change it."
                if kept
                else "Copy the password now: it cannot be shown again after you save."
            )
        elif login == "none":
            text, tone = open_to_all, "warning"
        elif self._page.require_login:
            text = "Players use the user name and password set under Access."
        else:
            text, tone = f"{open_to_all} No login is set under Access.", "warning"
        self.login_hint.setText(text)
        set_status_tone(self.login_hint, "warning" if tone == "warning" else "muted")

    def _make_password(self) -> None:
        self._uncopied = generate_password()
        self.password_edit.setText(self._uncopied)

    def _copy_password(self) -> None:
        clipboard = QGuiApplication.clipboard()
        if clipboard is None:
            return
        clipboard.setText(self.password_edit.text())
        self._uncopied = ""
        self.copy_button.setText("Copied")
        QTimer.singleShot(_COPIED_MS, self, lambda: self.copy_button.setText("Copy"))

    def _show_format(self) -> None:
        text = VIDEO_FORMAT_HINTS.get(str(self.format_combo.currentData()), "")
        if self._missing:
            text += f" {NO_ENCODER} for {' or '.join(self._missing)}."
        self.format_hint.setText(text)

    # -- saving --------------------------------------------------------------

    def stream(self) -> CombinedStream:
        """What the window shows."""
        width, height = RESOLUTIONS[max(0, self.size_combo.currentIndex())]
        every = self.which.value() is True
        picked = self._picked()
        own = self.login.value() == "own"
        return replace(
            self._before or CombinedStream(),
            name=self.name_edit.text().strip(),
            kind=str(self.kind.value()),
            path=self.path_edit.text().strip().lower(),
            login=str(self.login.value()),
            username=self.username_edit.text().strip() if own else "",
            password=self.password_edit.text() if own else "",
            # Only cameras that are not here any more: none is ticked.
            cameras=None if every else picked + (self._unlisted if picked else []),
            width=width,
            height=height,
            fps=self.fps_spin.value(),
            codec=str(self.format_combo.currentData()),
            inactivity_secs=self.inactivity_spin.value(),
            enlarged=str(self.enlarged.value()),
            show_names=self.show_names.value() is True,
            on_wall=self.on_wall.value() is True,
        )

    def _show_error(self, text: str) -> None:
        self.error_label.setText(text)
        self.error_label.setVisible(bool(text))

    def _submit(self) -> None:
        if self._worker is not None:
            return
        stream = self.stream()
        problem = stream.problem(self._others)
        if problem is None and self._before is not None:
            problem = stream.password_reentry(self._before)
        self._show_error(problem or "")
        if problem:
            return
        if stream.password and stream.password == self._uncopied:
            if not confirm_action(
                self,
                "Copy the password",
                "You have not copied this stream's password.",
                confirm_text="Copy and Save",
                cancel_text="Go Back",
                informative_text="Players need it, and it cannot be shown again after you save.",
            ):
                return
            self._copy_password()
        params: dict[str, Any] = {"stream": stream.to_json()}
        if stream.id:
            params["id"] = stream.id
        self._worker = _Save(self._rpc, UPDATE if stream.id else ADD, params)
        self._worker.done.connect(self._finished)
        self.save_button.setEnabled(False)
        self._worker.start()

    def _finished(self, result: object) -> None:
        self._worker = None
        self.save_button.setEnabled(True)
        if not isinstance(result, dict):
            logger.warning("The combined stream was not saved: %s", result)
            self._show_error(f"Not saved: {result}")
            return
        self.saved.emit(result)
        self.accept()

    def done(self, result: int) -> None:
        if self._worker is not None and self._worker.isRunning():
            self._worker.wait(3000)
        super().done(result)
