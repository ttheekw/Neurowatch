"""Restreaming: offer every camera, and the combined streams the user adds,
as RTSP streams to other players on the network (a TV, VLC, a dashboard).

The page shows NeuroWatch's address on the network, the server and login
settings, the combined streams (each a Stitched, Motion or Smart View of its
own cameras; Add, Edit, Remove, and how each is doing), and every camera's
address with a Copy button and its players now.

Nothing is read until the page is opened (``activate``). Every call to the
recorder (``restream.get``, ``restream.update``, ``restream.status``,
``restream.remove_stream``) runs on a background worker, never on the Qt main
thread; ``dialogs/combined_stream_dialog.py`` adds and changes a stream the
same way. While the page is open it reads ``restream.status`` every few
seconds, one read at a time; ``stop`` ends that when the page is left and
``shutdown`` when the window closes.

Administrators change the settings; every other account sees them read-only
and can still copy the addresses.
"""

from __future__ import annotations

import logging
from collections.abc import Callable
from typing import Any

from PySide6.QtCore import QEvent, Qt, QThread, QTimer, Signal
from PySide6.QtGui import QGuiApplication, QResizeEvent
from PySide6.QtWidgets import (
    QBoxLayout,
    QCheckBox,
    QComboBox,
    QFormLayout,
    QFrame,
    QHBoxLayout,
    QLabel,
    QLineEdit,
    QPushButton,
    QScrollArea,
    QSpinBox,
    QVBoxLayout,
    QWidget,
)

from neurowatch.dialogs.combined_stream_dialog import CombinedStreamDialog
from neurowatch.dialogs.confirm import confirm_action
from neurowatch.ipc.auth import may
from neurowatch.ipc.sync_client import SyncIpcClient
from neurowatch.models.restream import (
    DEFAULT_PORT,
    KEPT_SECRET,
    MAX_STREAMS,
    VIEW_KEYS,
    WEB_PICTURES,
    CameraUrls,
    CombinedStream,
    RestreamSettings,
    RestreamStatus,
    RestreamUrls,
    StreamStatus,
    clients_text,
)
from neurowatch.theme import (
    active_colors,
    as_switch,
    set_button_variant,
    set_label_role,
    set_status_tone,
    settings_page_stylesheet,
)
from neurowatch.utils.dialogs import run_dialog
from neurowatch.utils.threads import Worker, retire
from neurowatch.widgets.form_parts import settings_card

logger = logging.getLogger(__name__)

RestreamRpc = Callable[[str, dict[str, Any], float], Any]

_TIMEOUT_S = 5.0
_STATUS_EVERY_MS = 3000
_COPIED_MS = 1500
#: From this page width the addresses stand beside the settings; below it all
#: cards are in one column, never wider than ``_CARDS_WIDTH``.
_TWO_COLUMNS_FROM = 1400
_CARDS_WIDTH = 960
_QWIDGETSIZE_MAX = 16_777_215
_FIELD_WIDTH = 320
_NUMBER_WIDTH = 130
_NAME_WIDTH = 230
#: Cameras whose addresses are shown at once: a recorder may have 256, and a
#: row for every stream made the page slow to open.
_CAMERAS_PER_PAGE = 15
#: Combined streams shown at once: all 32 would push the cameras' addresses
#: several screens down.
_STREAMS_PER_PAGE = 6
_GET = "restream.get"
_UPDATE = "restream.update"
_STATUS = "restream.status"
_REMOVE = "restream.remove_stream"
_NOT_READ = "The restreaming settings are read when this page opens."

# Workers outlive a page that is left; keep them referenced until done.
_LIVE_WORKERS: set[QThread] = set()


class _RpcWorker(Worker):
    result = Signal(str, object)  # method, RPC result or Exception

    def __init__(
        self, rpc: RestreamRpc, method: str, params: dict[str, Any], timeout: float
    ) -> None:
        super().__init__()
        self._rpc = rpc
        self._method = method
        self._params = params
        self._timeout = timeout

    def run(self) -> None:
        try:
            self.result.emit(self._method, self._rpc(self._method, self._params, self._timeout))
        except Exception as exc:  # shown on the page, never raised in Qt
            self.result.emit(self._method, exc)


def _client_rpc(endpoint: str | None) -> RestreamRpc:
    def call(method: str, params: dict[str, Any], timeout: float) -> Any:
        return SyncIpcClient(endpoint=endpoint).call(method, params, timeout=timeout)

    return call


def _copy_to_clipboard(text: str) -> bool:
    clipboard = QGuiApplication.clipboard()
    if clipboard is None:
        return False
    clipboard.setText(text)
    return True


def _form(card: QVBoxLayout) -> QFormLayout:
    """The labels and fields of a card; fields keep their own width."""
    form = QFormLayout()
    form.setHorizontalSpacing(16)
    form.setVerticalSpacing(10)
    form.setFieldGrowthPolicy(QFormLayout.FieldGrowthPolicy.FieldsStayAtSizeHint)
    card.addLayout(form)
    return form


class UrlRow(QWidget):
    """One stream address: its name, the address to select, Copy, and its
    players now."""

    def __init__(
        self, name: str, url: str, path: str, hint: str = "", parent: QWidget | None = None
    ) -> None:
        super().__init__(parent)
        self.path = path
        self.url = url
        self.unavailable = ""
        self.name = name
        layout = QHBoxLayout(self)
        layout.setContentsMargins(0, 0, 0, 0)
        layout.setSpacing(10)
        names = QVBoxLayout()
        names.setContentsMargins(0, 0, 0, 0)
        names.setSpacing(1)
        self.name_label = QLabel(name)
        self.name_label.setWordWrap(True)
        names.addWidget(self.name_label)
        self.hint_label = QLabel(hint)
        self.hint_label.setWordWrap(True)
        set_label_role(self.hint_label, "hint")
        self.hint_label.setVisible(bool(hint))
        names.addWidget(self.hint_label)
        holder = QWidget()
        holder.setLayout(names)
        holder.setFixedWidth(_NAME_WIDTH)
        layout.addWidget(holder)
        self.url_edit = QLineEdit(url)
        self.url_edit.setReadOnly(True)
        self.url_edit.setCursorPosition(0)
        self.url_edit.setAccessibleName(f"{name} address")
        layout.addWidget(self.url_edit, 1)
        self.copy_button = QPushButton("Copy")
        set_button_variant(self.copy_button, "secondary")
        self.copy_button.setAccessibleName(f"Copy the {name} address")
        self.copy_button.setToolTip("Copy this address, to paste into a player")
        layout.addWidget(self.copy_button)
        self.clients_label = QLabel(clients_text(0))
        self.clients_label.setMinimumWidth(72)
        set_label_role(self.clients_label, "hint")
        layout.addWidget(self.clients_label)

    def set_unavailable(self, reason: str) -> None:
        """The address cannot be played now: say why, and offer no copy."""
        self.unavailable = reason
        self.hint_label.setText(reason)
        self.hint_label.show()
        self.url_edit.setEnabled(False)
        self.copy_button.setEnabled(False)

    def set_working(self, working: bool) -> None:
        """Grey while restreaming is off; the address can still be copied."""
        self.url_edit.setEnabled(working and not self.unavailable)

    def set_clients(self, count: int) -> None:
        text = clients_text(count)
        if self.clients_label.text() != text:
            self.clients_label.setText(text)

    def show_copied(self) -> None:
        self.copy_button.setText("Copied")
        QTimer.singleShot(_COPIED_MS, self, lambda: self.copy_button.setText("Copy"))


class CombinedRow(QFrame):
    """One combined stream: what it is, how it is doing, its address with
    Copy, its players, and Edit and Remove."""

    def __init__(self, status: StreamStatus, url: str, parent: QWidget | None = None) -> None:
        super().__init__(parent)
        self.stream_id = status.id
        self.name = status.name
        self.url = url
        self.setObjectName("foldPart")
        layout = QVBoxLayout(self)
        layout.setContentsMargins(14, 10, 14, 12)
        layout.setSpacing(6)
        top = QHBoxLayout()
        top.setSpacing(10)
        name = QLabel(status.name or "Combined stream")
        name.setTextFormat(Qt.TextFormat.PlainText)
        name.setWordWrap(True)
        set_label_role(name, "emphasis")
        top.addWidget(name, 1)
        self.state_label = QLabel()
        top.addWidget(self.state_label)
        self.edit_button = QPushButton("Edit")
        self.remove_button = QPushButton("Remove")
        for button in (self.edit_button, self.remove_button):
            set_button_variant(button, "secondary")
            button.setAccessibleName(f"{button.text()} {status.name}")
            top.addWidget(button)
        layout.addLayout(top)
        self.summary_label = QLabel()
        set_label_role(self.summary_label, "hint")
        layout.addWidget(self.summary_label)
        self._address = QWidget()
        address = QHBoxLayout(self._address)
        address.setContentsMargins(0, 0, 0, 0)
        address.setSpacing(10)
        self.url_edit = QLineEdit(url)
        self.url_edit.setReadOnly(True)
        self.url_edit.setCursorPosition(0)
        self.url_edit.setAccessibleName(f"{status.name} address")
        address.addWidget(self.url_edit, 1)
        self.copy_button = QPushButton("Copy")
        set_button_variant(self.copy_button, "secondary")
        self.copy_button.setAccessibleName(f"Copy the {status.name} address")
        self.copy_button.setToolTip("Copy this address, to paste into a player")
        address.addWidget(self.copy_button)
        # One that cannot be read has no address.
        self._address.setVisible(bool(url))
        layout.addWidget(self._address)
        self.note_label = QLabel()
        self.note_label.setTextFormat(Qt.TextFormat.PlainText)
        self.note_label.setWordWrap(True)
        layout.addWidget(self.note_label)
        self.show_status(status)

    def show_status(self, status: StreamStatus) -> None:
        self.state_label.setText(status.state_text)
        set_status_tone(self.state_label, status.tone)
        summary = [status.summary] if status.summary else []
        if self.url:
            summary.append(clients_text(status.clients))
        self.summary_label.setText(" · ".join(summary))
        self.summary_label.setVisible(bool(summary))
        self.url_edit.setEnabled(status.state not in ("off", "error"))
        self.note_label.setText(status.note)
        set_status_tone(self.note_label, "error" if status.state == "error" else "warning")
        self.note_label.setVisible(bool(status.note))

    def set_editable(self, shown: bool, enabled: bool) -> None:
        for button in (self.edit_button, self.remove_button):
            button.setVisible(shown)
            button.setEnabled(enabled)

    def show_copied(self) -> None:
        self.copy_button.setText("Copied")
        QTimer.singleShot(_COPIED_MS, self, lambda: self.copy_button.setText("Copy"))


class _Pager(QWidget):
    """What of a long list is shown, with Previous and Next. Hidden until
    there is more than one page."""

    turned = Signal(int)  # -1 or 1

    def __init__(self, parent: QWidget | None = None) -> None:
        super().__init__(parent)
        layout = QHBoxLayout(self)
        layout.setContentsMargins(0, 0, 0, 0)
        layout.setSpacing(8)
        self.label = QLabel()
        set_label_role(self.label, "hint")
        layout.addWidget(self.label, 1)
        self.previous = QPushButton("Previous")
        self.next = QPushButton("Next")
        for button, step in ((self.previous, -1), (self.next, 1)):
            set_button_variant(button, "secondary")
            button.clicked.connect(lambda _c=False, by=step: self.turned.emit(by))
            layout.addWidget(button)
        self.hide()

    def show_page(self, page: int, pages: int) -> None:
        self.previous.setEnabled(page > 0)
        self.next.setEnabled(page < pages - 1)


class RestreamPage(QWidget):
    """The Restreaming page (≡ menu → Restreaming)."""

    def __init__(
        self,
        endpoint: str | None = None,
        rpc: RestreamRpc | None = None,
        can_edit: Callable[[], bool] = lambda: may("admin"),
        parent: QWidget | None = None,
    ) -> None:
        super().__init__(parent)
        self.setObjectName("restreamPage")
        self._rpc: RestreamRpc = rpc or _client_rpc(endpoint)
        self._can_edit = can_edit
        # The page is open (between activate and stop).
        self._active = False
        # The window closed: nothing runs or is shown any more.
        self._closed = False
        self._loaded = False
        # restream.get / restream.update, and restream.status: one of each at most.
        self._job: _RpcWorker | None = None
        self._poll: _RpcWorker | None = None
        # The last error came from a status read (a later good read clears it).
        self._status_error = False
        # The settings as the recorder last returned them (password masked).
        self._saved: RestreamSettings | None = None
        # What the form held when those were shown: different now = not saved.
        self._shown: RestreamSettings | None = None
        # The combined streams that can be read, by id, and what this computer
        # can encode (None: not known).
        self._streams: dict[str, CombinedStream] = {}
        self._formats: list[str] | None = None
        self._url_page = 0
        self._streams_page = 0
        self._urls = RestreamUrls()
        self._status = RestreamStatus()
        self.url_rows: list[UrlRow] = []
        self.stream_rows: list[CombinedRow] = []

        self._colors = active_colors()
        self.setStyleSheet(settings_page_stylesheet("restreamPage"))

        # The title and Save stay in place; the cards under them scroll.
        outer = QVBoxLayout(self)
        outer.setContentsMargins(24, 18, 12, 0)
        outer.setSpacing(12)
        heading = QHBoxLayout()
        heading.setContentsMargins(0, 0, 0, 0)
        heading.setSpacing(16)
        titles = QVBoxLayout()
        titles.setSpacing(4)
        title = QLabel("Restreaming")
        title.setObjectName("pageTitle")
        titles.addWidget(title)
        intro = QLabel(
            "Watch your cameras in other players on your network, such as VLC, a TV or a "
            "dashboard, without each one connecting to the cameras. Copy an address below "
            "and open it as a network stream."
        )
        intro.setWordWrap(True)
        set_label_role(intro, "hint")
        titles.addWidget(intro)
        heading.addLayout(titles, 1)
        self.save_button = QPushButton("Save")
        set_button_variant(self.save_button, "primary")
        self.save_button.clicked.connect(self._on_save)
        self.unsaved_label = QLabel("Not saved yet")
        self.unsaved_label.setToolTip("Press Save to apply your changes.")
        set_status_tone(self.unsaved_label, "warning")
        self.unsaved_label.hide()
        heading.addWidget(self.unsaved_label, 0, Qt.AlignmentFlag.AlignBottom)
        heading.addWidget(self.save_button, 0, Qt.AlignmentFlag.AlignBottom)
        head = QWidget()
        head.setMaximumWidth(_CARDS_WIDTH)
        head_layout = QVBoxLayout(head)
        head_layout.setContentsMargins(0, 0, 0, 0)
        head_layout.setSpacing(8)
        head_layout.addLayout(heading)
        self.read_only_label = QLabel(
            "Only an administrator can change these settings. You can still copy the addresses."
        )
        self.read_only_label.setWordWrap(True)
        set_label_role(self.read_only_label, "hint")
        self.read_only_label.hide()
        head_layout.addWidget(self.read_only_label)
        self.error_label = QLabel()
        self.error_label.setWordWrap(True)
        set_status_tone(self.error_label, "error")
        self.error_label.hide()
        head_layout.addWidget(self.error_label)
        # In line with the cards, whose scroll bar takes the right edge.
        outer.addWidget(head)

        scroll = QScrollArea()
        scroll.setWidgetResizable(True)
        scroll.setFrameShape(QFrame.Shape.NoFrame)
        outer.addWidget(scroll, 1)
        body = QWidget()
        body.setObjectName("restreamBody")
        scroll.setWidget(body)
        self._head = head
        self._columns = QBoxLayout(QBoxLayout.Direction.TopToBottom, body)
        self._columns.setContentsMargins(0, 0, 12, 18)
        self._columns.setSpacing(12)
        self._settings_column = QWidget()
        self._streams_column = QWidget()
        layouts: list[QVBoxLayout] = []
        for column in (self._settings_column, self._streams_column):
            column_layout = QVBoxLayout(column)
            column_layout.setContentsMargins(0, 0, 0, 0)
            column_layout.setSpacing(12)
            layouts.append(column_layout)
            self._columns.addWidget(column)
        self._columns.addStretch(1)
        layout, streams = layouts
        self._wide: bool | None = None
        self._arrange()

        # -- Server ---------------------------------------------------------
        server_card, server_layout, _ = settings_card(
            "Server", "Whether other players can connect, and where they find NeuroWatch."
        )
        # Above the switch: read before restreaming is turned on.
        self.access_warning = QLabel()
        self.access_warning.setWordWrap(True)
        self.access_warning.setStyleSheet("font-weight: 600;")
        set_status_tone(self.access_warning, "warning")
        self.access_warning.hide()
        server_layout.addWidget(self.access_warning)
        self.enable_switch = as_switch(QCheckBox("Offer cameras and combined streams over RTSP"))
        server_layout.addWidget(self.enable_switch)
        server_form = _form(server_layout)
        self.lan_label = QLabel("—")
        self.lan_label.setTextInteractionFlags(Qt.TextInteractionFlag.TextSelectableByMouse)
        self.lan_label.setToolTip("The address NeuroWatch found for this computer")
        server_form.addRow("NeuroWatch's address:", self.lan_label)
        self.host_edit = QLineEdit()
        self.host_edit.setFixedWidth(_FIELD_WIDTH)
        self.host_edit.setToolTip(
            "The host name or address put in the stream addresses. Leave it empty to use "
            "NeuroWatch's address on your network."
        )
        server_form.addRow("Advertised host:", self.host_edit)
        self.port_spin = QSpinBox()
        self.port_spin.setFixedWidth(_NUMBER_WIDTH)
        self.port_spin.setRange(1, 65535)
        self.port_spin.setValue(DEFAULT_PORT)
        self.port_spin.setAccessibleName("RTSP port")
        server_form.addRow("RTSP port:", self.port_spin)
        self.status_label = QLabel(_NOT_READ)
        self.status_label.setWordWrap(True)
        set_status_tone(self.status_label, "muted")
        server_layout.addWidget(self.status_label)
        layout.addWidget(server_card)

        # -- Access -----------------------------------------------------------
        access_card, access_layout, _ = settings_card(
            "Access", "Who may watch the streams on your network."
        )
        self.login_check = as_switch(QCheckBox("Require a login (user name and password)"))
        access_layout.addWidget(self.login_check)
        access_form = _form(access_layout)
        self.username_edit = QLineEdit()
        self.username_edit.setFixedWidth(_FIELD_WIDTH)
        self.username_edit.setAccessibleName("Restreaming user name")
        access_form.addRow("User name:", self.username_edit)
        self.password_edit = QLineEdit()
        self.password_edit.setFixedWidth(_FIELD_WIDTH)
        self.password_edit.setEchoMode(QLineEdit.EchoMode.Password)
        self.password_edit.setAccessibleName("Restreaming password")
        access_form.addRow("Password:", self.password_edit)
        layout.addWidget(access_card)

        # -- On the web ---------------------------------------------------------
        web_card, web_layout, _ = settings_card(
            "Combined streams on the web",
            "Managers of this recorder, and people an administrator chooses in the web portal, can "
            "watch combined streams there. Without a graphics card that encodes video, this "
            "computer's processor makes the picture while someone watches, which can keep several "
            "cores busy. This choice is for that case.",
        )
        web_form = _form(web_layout)
        self.web_combo = QComboBox()
        self.web_combo.setFixedWidth(_FIELD_WIDTH)
        self.web_combo.setAccessibleName("Picture on the web without a graphics card encoder")
        for value, words in WEB_PICTURES:
            self.web_combo.addItem(words, value)
        web_form.addRow("Picture:", self.web_combo)
        layout.addWidget(web_card)

        # -- Combined streams -------------------------------------------------
        combined_card, combined_layout, combined_heading = settings_card(
            "Combined streams",
            "Several cameras in one picture, at its own address. This computer makes and encodes "
            "each one only while a player watches it; several watched at once use more CPU.",
        )
        self.add_button = QPushButton("Add Combined Stream")
        set_button_variant(self.add_button, "secondary")
        self.add_button.clicked.connect(self._add_stream)
        combined_heading.addWidget(self.add_button, 0, Qt.AlignmentFlag.AlignTop)
        self.no_streams_label = QLabel("No combined streams yet.")
        set_label_role(self.no_streams_label, "hint")
        self.no_streams_label.hide()
        combined_layout.addWidget(self.no_streams_label)
        self._stream_rows_layout = QVBoxLayout()
        self._stream_rows_layout.setSpacing(10)
        combined_layout.addLayout(self._stream_rows_layout)
        self.streams_pager = _Pager()
        self.streams_pager.turned.connect(self._turn_streams)
        combined_layout.addWidget(self.streams_pager)
        streams.addWidget(combined_card)

        # -- Stream addresses -------------------------------------------------
        urls_card, urls_layout, _ = settings_card("Camera addresses")
        self.urls_hint = QLabel()
        self.urls_hint.setWordWrap(True)
        set_label_role(self.urls_hint, "hint")
        self.urls_hint.hide()
        urls_layout.addWidget(self.urls_hint)
        self.urls_off_label = QLabel(
            "These addresses do not work yet: turn on “Offer cameras and combined streams over "
            "RTSP” and press Save."
        )
        self.urls_off_label.setWordWrap(True)
        set_status_tone(self.urls_off_label, "warning")
        self.urls_off_label.hide()
        urls_layout.addWidget(self.urls_off_label)
        self.url_search = QLineEdit()
        self.url_search.setPlaceholderText("Find a camera's address")
        self.url_search.setClearButtonEnabled(True)
        self.url_search.setAccessibleName("Find a camera's address")
        # The rows are made again once typing pauses, not on every letter.
        self._search_timer = QTimer(self)
        self._search_timer.setSingleShot(True)
        self._search_timer.setInterval(200)
        self._search_timer.timeout.connect(self._search_urls)
        self.url_search.textChanged.connect(lambda _text: self._search_timer.start())
        self.url_search.hide()
        urls_layout.addWidget(self.url_search)
        self._rows_layout = QVBoxLayout()
        self._rows_layout.setSpacing(10)
        urls_layout.addLayout(self._rows_layout)
        self._pager = _Pager()
        self._pager.turned.connect(self._turn_page)
        self.page_label = self._pager.label
        self.previous_button, self.next_button = self._pager.previous, self._pager.next
        urls_layout.addWidget(self._pager)
        streams.addWidget(urls_card)

        # -- Status -----------------------------------------------------------
        status_card, status_layout, _ = settings_card("Status")
        self.clients_label = QLabel(f"Players now: {clients_text(0)}")
        status_layout.addWidget(self.clients_label)
        self.encoder_label = QLabel(self._status.encoder_text)
        self.encoder_label.setWordWrap(True)
        set_label_role(self.encoder_label, "hint")
        status_layout.addWidget(self.encoder_label)
        streams.addWidget(status_card)

        layout.addStretch(1)
        streams.addStretch(1)

        self.enable_switch.toggled.connect(self._update_warning)
        self.login_check.toggled.connect(self._update_warning)
        self.login_check.toggled.connect(self._update_controls)
        for changed in (
            self.enable_switch.toggled,
            self.host_edit.textChanged,
            self.port_spin.valueChanged,
            self.login_check.toggled,
            self.username_edit.textChanged,
            self.password_edit.textChanged,
            self.web_combo.currentIndexChanged,
        ):
            changed.connect(self._update_unsaved)

        self._timer = QTimer(self)
        self._timer.setInterval(_STATUS_EVERY_MS)
        self._timer.timeout.connect(self._poll_status)
        self._update_controls()

    # -- look ----------------------------------------------------------------

    def changeEvent(self, event: QEvent) -> None:
        # The app's style changed: follow it when that was a theme change.
        if event.type() == QEvent.Type.StyleChange and active_colors() != self._colors:
            self._colors = active_colors()
            self.setStyleSheet(settings_page_stylesheet("restreamPage"))
        super().changeEvent(event)

    def _arrange(self) -> None:
        wide = self.width() >= _TWO_COLUMNS_FROM
        if wide == self._wide:
            return
        self._wide = wide
        self._columns.setDirection(
            QBoxLayout.Direction.LeftToRight if wide else QBoxLayout.Direction.TopToBottom
        )
        for index in (0, 1):
            self._columns.setStretch(index, 1 if wide else 0)
        self._columns.setStretch(2, 0 if wide else 1)
        widest = _QWIDGETSIZE_MAX if wide else _CARDS_WIDTH
        self._settings_column.setMaximumWidth(widest)
        self._streams_column.setMaximumWidth(widest)
        self._head.setMaximumWidth(widest)

    def resizeEvent(self, event: QResizeEvent) -> None:
        super().resizeEvent(event)
        self._arrange()

    def _show_error(self, text: str) -> None:
        self.error_label.setText(text)
        self.error_label.setVisible(bool(text))

    # -- lifecycle -----------------------------------------------------------

    def activate(self) -> None:
        """The page is shown: read the settings, then keep the status fresh."""
        if self._closed:
            return
        self._active = True
        self._timer.start()
        self._run(_GET, {})

    def stop(self) -> None:
        """The page is left: no more status reads. A read still running ends
        by itself; its answer is still shown."""
        self._active = False
        self._timer.stop()

    def shutdown(self) -> None:
        """The window closes: stop, and let go of running reads without
        waiting on them (they are kept alive until they end)."""
        self.stop()
        self._closed = True
        self._let_go_of_workers()

    def _let_go_of_workers(self) -> None:
        """Running calls end by themselves, unseen (kept alive until then)."""
        for worker in (self._job, self._poll):
            if worker is None:
                continue
            try:
                worker.result.disconnect(self._on_result)
            except (RuntimeError, TypeError):
                pass
            retire(worker)
        self._job = None
        self._poll = None

    def apply_role(self) -> None:
        """Another account signed in: forget what the last one was shown (its
        cameras' addresses, the login's user name), and read again if open."""
        if self._closed:
            return
        self._let_go_of_workers()
        self._loaded = False
        self._saved = None
        self._shown = None
        self._update_unsaved()
        self._urls = RestreamUrls()
        self._status = RestreamStatus()
        for row in self.url_rows:
            self._rows_layout.removeWidget(row)
            row.deleteLater()
        self.url_rows = []
        self._streams = {}
        self._show_streams()
        self.urls_hint.hide()
        self.url_search.clear()
        self.url_search.hide()
        self._pager.hide()
        self.access_warning.hide()
        self.username_edit.clear()
        self.password_edit.clear()
        self._show_error("")
        self._status_error = False
        self._show_status(self._status)
        self.status_label.setText(_NOT_READ)
        set_status_tone(self.status_label, "muted")
        self._update_controls()
        if self._active:
            self._run(_GET, {})

    def polling(self) -> bool:
        """Whether the status is read every few seconds (for tests)."""
        return self._timer.isActive()

    def busy(self) -> bool:
        """Whether a call to the recorder is running."""
        return self._job is not None or self._poll is not None

    # -- the form ------------------------------------------------------------

    def settings(self) -> RestreamSettings:
        saved = self._saved or RestreamSettings()
        return RestreamSettings(
            enabled=self.enable_switch.isChecked(),
            bind_address=saved.bind_address,
            port=self.port_spin.value(),
            advertise_host=self.host_edit.text().strip(),
            require_login=self.login_check.isChecked(),
            username=self.username_edit.text(),
            password=self.password_edit.text(),
            web_picture=self.web_combo.currentData(),
        )

    def _show_settings(self, settings: RestreamSettings, lan_address: str) -> None:
        self._shown = None  # filling the form in is no edit
        self.enable_switch.setChecked(settings.enabled)
        self.lan_label.setText(lan_address or "—")
        self.host_edit.setPlaceholderText(lan_address or "NeuroWatch's address on your network")
        self.host_edit.setText(settings.advertise_host)
        self.port_spin.setValue(settings.port)
        self.login_check.setChecked(settings.require_login)
        self.username_edit.setText(settings.username)
        self.password_edit.setText(settings.password)
        self.web_combo.setCurrentIndex(max(0, self.web_combo.findData(settings.web_picture)))
        self.password_edit.setPlaceholderText(
            "Saved (type to change)" if settings.password == KEPT_SECRET else ""
        )
        self._update_warning()
        self._shown = self.settings()
        self._update_unsaved()

    def unsaved(self) -> bool:
        """Whether the form differs from what the recorder has."""
        return self._can_edit() and self._shown is not None and self.settings() != self._shown

    def _update_unsaved(self) -> None:
        self.unsaved_label.setVisible(self.unsaved())

    def _show_streams(self) -> None:
        """A row for every combined stream, made again only when one was
        added, removed, renamed or moved to another address."""
        every = self._status.views
        pages = max(1, -(-len(every) // _STREAMS_PER_PAGE))
        self._streams_page = min(self._streams_page, pages - 1)
        first = self._streams_page * _STREAMS_PER_PAGE
        views = every[first : first + _STREAMS_PER_PAGE]
        elsewhere = sum(v.state == "error" for v in (*every[:first], *every[first + len(views) :]))
        shown = f"Combined streams {first + 1} to {first + len(views)} of {len(every)}"
        if elsewhere:
            shown += f" · errors on other pages: {elsewhere}"
        self.streams_pager.label.setText(shown)
        self.streams_pager.show_page(self._streams_page, pages)
        self.streams_pager.setVisible(pages > 1)
        urls = {view.key: view.url for view in self._urls.views}
        wanted = [(view.id, view.name, urls.get(view.id, "")) for view in views]
        if wanted != [(row.stream_id, row.name, row.url) for row in self.stream_rows]:
            for row in self.stream_rows:
                self._stream_rows_layout.removeWidget(row)
                row.deleteLater()
            self.stream_rows = []
            for view in views:
                row = CombinedRow(view, urls.get(view.id, ""))
                row.copy_button.clicked.connect(lambda _c=False, r=row: self._copy(r))
                row.edit_button.clicked.connect(lambda _c=False, r=row: self._edit_stream(r))
                row.remove_button.clicked.connect(lambda _c=False, r=row: self._remove_stream(r))
                self._stream_rows_layout.addWidget(row)
                self.stream_rows.append(row)
            self._update_controls()
        for row, view in zip(self.stream_rows, views, strict=True):
            row.show_status(view)
        self.no_streams_label.setVisible(self._loaded and not views)

    def _turn_streams(self, by: int) -> None:
        self._streams_page = max(0, self._streams_page + by)
        self._show_streams()

    def _show_urls(self, urls: RestreamUrls) -> None:
        self._urls = urls
        # name, address, path, why it cannot be played ("" when it can)
        wanted: list[tuple[str, str, str, str]] = []
        cameras = self._found_cameras()
        pages = max(1, -(-len(cameras) // _CAMERAS_PER_PAGE))
        self._url_page = min(self._url_page, pages - 1)
        first = self._url_page * _CAMERAS_PER_PAGE
        shown = cameras[first : first + _CAMERAS_PER_PAGE]
        self.url_search.setVisible(len(urls.cameras) > _CAMERAS_PER_PAGE)
        self._pager.setVisible(len(urls.cameras) > _CAMERAS_PER_PAGE)
        self.page_label.setText(
            f"Cameras {first + 1} to {first + len(shown)} of {len(cameras)}"
            if shown
            else "No camera has that name."
        )
        self._pager.show_page(self._url_page, pages)
        for camera in shown:
            why = camera.main_unavailable or ""
            wanted.append((camera.name, camera.main, camera.main_path, why))
            if camera.sub is not None and camera.sub_path is not None:
                name = f"{camera.name} (sub stream)"
                why = camera.sub_unavailable or ""
                wanted.append((name, camera.sub, camera.sub_path, why))
        current = [(row.name, row.url, row.path, row.unavailable) for row in self.url_rows]
        if current != wanted:
            for row in self.url_rows:
                self._rows_layout.removeWidget(row)
                row.deleteLater()
            self.url_rows = []
            for name, url, path, why in wanted:
                row = UrlRow(name, url, path)
                if why:
                    row.set_unavailable(why)
                row.copy_button.clicked.connect(lambda _c=False, r=row: self._copy(r))
                self._rows_layout.addWidget(row)
                self.url_rows.append(row)
        if not urls.cameras:
            self.urls_hint.setText("Add a camera to get its own stream address.")
        else:
            self.urls_hint.setText(
                "Players ask for the login under Access when it is on. The addresses never hold "
                "a password."
            )
        self.urls_hint.show()
        self._show_status(self._status)

    def _found_cameras(self) -> list[CameraUrls]:
        words = self.url_search.text().strip().casefold()
        return [camera for camera in self._urls.cameras if words in camera.name.casefold()]

    def _search_urls(self) -> None:
        self._url_page = 0
        self._show_urls(self._urls)

    def _turn_page(self, by: int) -> None:
        self._url_page = max(0, self._url_page + by)
        self._show_urls(self._urls)

    def _show_status(self, status: RestreamStatus) -> None:
        self._status = status
        self.urls_off_label.setVisible(self._loaded and status.state != "running")
        self.status_label.setText(status.text)
        set_status_tone(self.status_label, status.tone)
        for row in self.url_rows:
            row.set_clients(status.clients_for(row.path))
            row.set_working(status.state == "running")
        self.clients_label.setText(f"Players now: {clients_text(status.total_clients)}")
        self.encoder_label.setText(status.encoder_text)
        self._show_streams()

    def _update_warning(self) -> None:
        warning = self.settings().warning()
        self.access_warning.setText(warning or "")
        self.access_warning.setVisible(warning is not None)

    def _update_controls(self) -> None:
        editable = self._can_edit()
        ready = editable and self._loaded and self._job is None
        for widget in (
            self.enable_switch,
            self.host_edit,
            self.port_spin,
            self.login_check,
            self.web_combo,
        ):
            widget.setEnabled(ready)
        login = ready and self.login_check.isChecked()
        self.username_edit.setEnabled(login)
        self.password_edit.setEnabled(login)
        self.save_button.setEnabled(ready)
        self.save_button.setVisible(editable)
        full = len(self._status.views) >= MAX_STREAMS
        self.add_button.setVisible(editable)
        self.add_button.setEnabled(ready and not full)
        self.add_button.setToolTip(
            f"There can be at most {MAX_STREAMS} combined streams." if full else ""
        )
        for row in self.stream_rows:
            row.set_editable(editable, ready)
        self.read_only_label.setVisible(self._loaded and not editable)

    # -- actions -------------------------------------------------------------

    def _copy(self, row: UrlRow | CombinedRow) -> None:
        if _copy_to_clipboard(row.url):
            row.show_copied()

    def _on_save(self) -> None:
        if not self._can_edit():
            return
        settings = self.settings()
        problem = settings.problem()
        if problem is None and self._saved is not None:
            problem = settings.password_reentry(self._saved)
            if problem:
                self.password_edit.setFocus()
                self.password_edit.selectAll()
        if problem:
            self._show_error(problem)
            return
        self._run(_UPDATE, {"config": settings.to_json()})

    def _add_stream(self) -> None:
        self._open_stream(None)

    def _edit_stream(self, row: CombinedRow) -> None:
        # One that cannot be read is set up again, in its place.
        damaged = CombinedStream(id=row.stream_id, name=row.name)
        self._open_stream(self._streams.get(row.stream_id, damaged))

    @staticmethod
    def _kinds_for(stream: CombinedStream | None) -> tuple[str, ...]:
        """New smart streams are added in the Smart tab; one that cannot be
        read may have been of any kind."""
        if stream is None:
            return tuple(key for key in VIEW_KEYS if key != "smart")
        if not stream.path:
            return VIEW_KEYS
        smart = stream.kind == "smart"
        return tuple(key for key in VIEW_KEYS if (key == "smart") == smart)

    def _open_stream(self, stream: CombinedStream | None) -> None:
        if not self._can_edit() or self._saved is None:
            return
        dialog = CombinedStreamDialog(
            self._rpc,
            others=list(self._streams.values()),
            cameras=[(camera.camera_id, camera.name) for camera in self._urls.cameras],
            page=self._saved,
            base=self._urls.base or f"rtsp://{self.lan_label.text()}:{self._saved.port}",
            formats=self._formats,
            stream=stream,
            kinds=self._kinds_for(stream),
            parent=self,
        )
        dialog.saved.connect(self._take_saved)
        run_dialog(dialog)

    def _remove_stream(self, row: CombinedRow) -> None:
        if self._can_edit() and confirm_action(
            self,
            "Remove combined stream",
            f"Remove “{row.name}”?",
            confirm_text="Remove",
            destructive=True,
            informative_text="Its address stops working. Cameras and recordings are not affected.",
        ):
            self._run(_REMOVE, {"id": row.stream_id})

    def _poll_status(self) -> None:
        if self._closed or not self._active or not self.isVisible():
            return
        if self._poll is not None or self._job is not None:
            return  # one read at a time; a slow recorder never piles them up
        if not self._loaded:
            # The first read failed (the recorder was away): try it again.
            self._run(_GET, {}, quiet=True)
            return
        self._poll = self._start(_STATUS, {})

    # -- background RPC ------------------------------------------------------

    def _run(self, method: str, params: dict[str, Any], *, quiet: bool = False) -> None:
        if self._closed or self._job is not None:
            return
        if not quiet:
            self._show_error("")
            self._status_error = False
            if method == _GET and not self._loaded:
                self.status_label.setText("Reading the restreaming settings…")
                set_status_tone(self.status_label, "muted")
        self._job = self._start(method, params)
        self._update_controls()

    def _start(self, method: str, params: dict[str, Any]) -> _RpcWorker:
        worker = _RpcWorker(self._rpc, method, params, _TIMEOUT_S)
        worker.result.connect(self._on_result)
        worker.finished.connect(lambda: _LIVE_WORKERS.discard(worker))
        worker.finished.connect(worker.deleteLater)
        _LIVE_WORKERS.add(worker)
        worker.start()
        return worker

    def _on_result(self, method: str, result: object) -> None:
        if self._closed:
            return
        if method == _STATUS:
            self._poll = None
            self._on_status(result)
            return
        self._job = None
        if isinstance(result, Exception):
            logger.warning("%s failed: %s", method, result)
            if method == _GET:
                self._show_error(f"Could not read the restreaming settings: {result}")
                if not self._loaded:
                    self.status_label.setText("Could not reach the recorder.")
                    set_status_tone(self.status_label, "error")
            else:
                what = "removed" if method == _REMOVE else "saved"
                self._show_error(f"Not {what}: {result}")
            self._status_error = False
        elif isinstance(result, dict):
            self._take(result, form=method == _UPDATE)
        else:
            self._show_error("The recorder sent an answer NeuroWatch cannot read.")
        self._update_controls()

    def _take_saved(self, result: dict[str, Any]) -> None:
        """A stream was added or changed: turn to the page a new one is on."""
        before = {view.id for view in self._status.views}
        views = RestreamStatus.from_json(result.get("status")).views
        added = [index for index, view in enumerate(views) if view.id not in before]
        if added:
            self._streams_page = added[-1] // _STREAMS_PER_PAGE
        self._take(result)

    def _take(self, result: dict[str, Any], form: bool = False) -> None:
        """Show what the recorder answered. Edits of the server and login not
        saved yet stay, unless they are what it saved (``form``)."""
        if self._closed:
            return
        keep_form = self._loaded and not form and self.unsaved()
        self._loaded = True
        self._status = RestreamStatus.from_json(result.get("status"))
        raw = result.get("streams")
        streams = [CombinedStream.from_json(item) for item in raw] if isinstance(raw, list) else []
        self._streams = {stream.id: stream for stream in streams if stream.id}
        formats = result.get("video_formats")
        self._formats = [str(f) for f in formats] if isinstance(formats, list) else None
        self._show_urls(RestreamUrls.from_json(result.get("urls")))
        if not keep_form:
            self._saved = RestreamSettings.from_json(result.get("config"))
            lan = result.get("lan_address")
            self._show_settings(self._saved, lan if isinstance(lan, str) else "")
        self._show_error("")
        self._status_error = False
        self._update_controls()

    def _on_status(self, result: object) -> None:
        if self._job is not None:
            return  # a get or save is running; its answer brings a newer status
        if isinstance(result, Exception):
            logger.info("%s failed: %s", _STATUS, result)
            if not self.error_label.text() or self._status_error:
                self._show_error(f"Could not read the restreaming status: {result}")
                self._status_error = True
            return
        if self._status_error:
            self._show_error("")
            self._status_error = False
        status = RestreamStatus.from_json(result)
        known = [(view.id, view.path) for view in self._status.views]
        self._show_status(status)
        if known != [(view.id, view.path) for view in status.views]:
            # Changed elsewhere (another window, a tool): read them again.
            self._run(_GET, {}, quiet=True)
