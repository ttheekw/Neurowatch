"""Settings → Cloud: link this recorder to NeuroWatch Cloud, or unlink it.

Sends the one-time enrollment code from the web portal to ``cloud.begin``,
which links to NeuroWatch Cloud in one step. A link
whose claim was accepted but never finished is completed with
``cloud.confirm``. All RPCs run on a background ``QThread`` because linking
waits on the network. Linking never affects local capture or recording.

While linked, the panel also shows the recorder's fingerprint and its
approved browsers and phones (``cloud.devices.*``): a one-time pairing code
with its QR code, the list with each device's role and status, and local
role changes, removal and a reset of the list. When the list was rolled back
or damaged, a banner explains that portal requests are paused until it is
reset. Below it, the AI assistant on this computer (``assistant_panel``):
the local assistant server's switch and policy.
"""

from __future__ import annotations

import logging
from collections.abc import Callable
from typing import Any

from PySide6.QtCore import QByteArray, QRectF, Qt, QThread, QTimer, Signal
from PySide6.QtGui import QFont, QGuiApplication, QPainter, QPixmap
from PySide6.QtSvg import QSvgRenderer
from PySide6.QtWidgets import (
    QAbstractItemView,
    QComboBox,
    QFormLayout,
    QFrame,
    QGridLayout,
    QHBoxLayout,
    QHeaderView,
    QLabel,
    QLineEdit,
    QPushButton,
    QTableWidget,
    QTableWidgetItem,
    QVBoxLayout,
    QWidget,
)

from neurowatch.cloud.assistant_panel import LocalAssistantPanel
from neurowatch.cloud.cloud_link import (
    DEVICE_ROLES,
    PAIRING_KINDS,
    ApprovedDevice,
    CloudLinkStatus,
    DeviceList,
    PairingCode,
    begin_params,
    default_pairing_role,
    device_error,
    kind_label,
    list_problem_text,
    operator_error,
    parse_enrollment_code,
    role_label,
)
from neurowatch.cloud.local_assistant import AssistantStore
from neurowatch.cloud.web_permissions import WebPermissionsPanel
from neurowatch.dialogs.message import ask
from neurowatch.ipc.sync_client import SyncIpcClient
from neurowatch.theme import mono_font, set_button_variant, set_label_role, set_status_tone
from neurowatch.utils.threads import Worker

logger = logging.getLogger(__name__)

CloudRpc = Callable[[str, dict[str, Any], float], Any]

_STATUS_TIMEOUT_S = 5.0
_BEGIN_TIMEOUT_S = 45.0  # backend allows 10 s connect + 20 s request
_LINK_TIMEOUT_S = 2 * _BEGIN_TIMEOUT_S  # cloud.begin also confirms the claim
_DEVICES_TIMEOUT_S = 15.0  # local, but a reset replaces keys and writes the database
_SUCCESS = "Success — linked to NeuroWatch Cloud."
_QR_SIDE = 200
_DEVICE_COLUMNS = ("Name", "Kind", "Role", "User", "Status", "Added")
_PAIR_HELP = (
    "On the browser or phone to approve, open the pairing link: scan the QR code with "
    "the phone's camera, or copy the link to that browser. Enter the pairing code when "
    "the web portal asks for it, and check that the portal shows the same recorder "
    "fingerprint as below."
)
_RESET_TEXT = (
    "Reset the approved device list? Every browser and phone is removed and must be "
    "paired again before the web portal can change settings, manage cameras or read "
    "events and plugins on this recorder. Local viewing, recording and playback are "
    "not affected."
)

#: What each device action is called in an error message.
_ACTIONS = {
    "cloud.devices.list": "Could not read the approved devices",
    "cloud.devices.pair_code": "Could not create a pairing code",
    "cloud.devices.pair_cancel": "Could not cancel the pairing code",
    "cloud.devices.revoke": "Could not remove the device",
    "cloud.devices.set_role": "Could not change the role",
    "cloud.devices.reset": "Could not reset the device list",
}

# Workers outlive a closed Settings dialog (a link may still be waiting on
# the network); keep them referenced until they finish.
_LIVE_WORKERS: set[QThread] = set()


class _CloudRpcWorker(Worker):
    result = Signal(str, object)  # method, RPC result or Exception

    def __init__(self, rpc: CloudRpc, method: str, params: dict[str, Any], timeout: float) -> None:
        super().__init__()
        self._rpc = rpc
        self._method = method
        self._params = params
        self._timeout = timeout

    def run(self) -> None:
        try:
            self.result.emit(self._method, self._rpc(self._method, self._params, self._timeout))
        except Exception as exc:  # reported in the panel, never raised in Qt
            self.result.emit(self._method, exc)


def qr_pixmap(svg: str, side: int = _QR_SIDE) -> QPixmap:
    """The recorder's pairing QR code, black on white whatever the theme, so
    phones read it."""
    pixmap = QPixmap(side, side)
    pixmap.fill(Qt.GlobalColor.white)
    renderer = QSvgRenderer(QByteArray(svg.encode()))
    if renderer.isValid():
        painter = QPainter(pixmap)
        renderer.render(painter, QRectF(0, 0, side, side))
        painter.end()
    return pixmap


def _copy(text: str) -> None:
    clipboard = QGuiApplication.clipboard()
    if clipboard is not None:
        clipboard.setText(text)


def _selectable(label: QLabel) -> QLabel:
    label.setTextFormat(Qt.TextFormat.PlainText)
    label.setTextInteractionFlags(Qt.TextInteractionFlag.TextSelectableByMouse)
    return label


def _client_rpc(endpoint: str | None) -> CloudRpc:
    def call(method: str, params: dict[str, Any], timeout: float) -> Any:
        return SyncIpcClient(endpoint=endpoint).call(method, params, timeout=timeout)

    return call


class CloudLinkPanel(QWidget):
    """The link status, the enrollment code and recorder name, and Link /
    Unlink. Reads ``cloud.status`` when created."""

    def __init__(
        self,
        parent: QWidget | None = None,
        *,
        endpoint: str | None = None,
        rpc: CloudRpc | None = None,
        assistant_store: AssistantStore | None = None,
    ) -> None:
        super().__init__(parent)
        self._rpc: CloudRpc = rpc or _client_rpc(endpoint)
        self._status = CloudLinkStatus(phase="unknown")
        self._busy = False

        layout = QVBoxLayout(self)
        layout.setContentsMargins(0, 0, 0, 0)
        layout.setSpacing(10)

        intro = QLabel(
            "Watch your cameras and review recordings from anywhere. Linking is "
            "optional: local viewing, recording and playback keep working without it, "
            "and unlinking only turns cloud services off."
        )
        intro.setObjectName("dialogSubtitle")
        intro.setWordWrap(True)
        layout.addWidget(intro)

        # Where the link stands now.
        status_card = QFrame()
        status_card.setObjectName("settingsCard")
        status_layout = QVBoxLayout(status_card)
        status_layout.setContentsMargins(14, 12, 14, 12)
        status_layout.setSpacing(4)
        self.status_label = QLabel("Checking link status…")
        self.status_label.setWordWrap(True)
        set_label_role(self.status_label, "emphasis")
        status_layout.addWidget(self.status_label)
        self.cloud_label = QLabel("")
        self.cloud_label.setWordWrap(True)
        set_label_role(self.cloud_label, "hint")
        status_layout.addWidget(self.cloud_label)
        # This computer's clock is off NeuroWatch Cloud's (shown only then).
        self.clock_label = QLabel("")
        self.clock_label.setWordWrap(True)
        set_status_tone(self.clock_label, "warning")
        self.clock_label.setVisible(False)
        status_layout.addWidget(self.clock_label)
        # The recorder's fingerprint, which the web portal shows when pairing.
        self.fingerprint_row = QWidget()
        fingerprint_layout = QHBoxLayout(self.fingerprint_row)
        fingerprint_layout.setContentsMargins(0, 4, 0, 0)
        fingerprint_layout.setSpacing(8)
        fingerprint_title = QLabel("Recorder fingerprint")
        set_label_role(fingerprint_title, "hint")
        fingerprint_layout.addWidget(fingerprint_title)
        self.fingerprint_label = _selectable(QLabel(""))
        self.fingerprint_label.setFont(mono_font(10.5))
        self.fingerprint_label.setAccessibleName("Recorder fingerprint")
        self.fingerprint_label.setToolTip(
            "Compare this with the fingerprint the web portal shows when you pair a "
            "browser or phone."
        )
        fingerprint_layout.addWidget(self.fingerprint_label)
        self.copy_fingerprint_button = QPushButton("Copy")
        self.copy_fingerprint_button.setToolTip("Copy the recorder fingerprint")
        set_button_variant(self.copy_fingerprint_button, "ghost")
        fingerprint_layout.addWidget(self.copy_fingerprint_button)
        fingerprint_layout.addStretch(1)
        self.fingerprint_row.setVisible(False)
        status_layout.addWidget(self.fingerprint_row)
        layout.addWidget(status_card)

        # The code and the recorder's name.
        form = QFormLayout()
        form.setContentsMargins(0, 6, 0, 0)
        form.setHorizontalSpacing(14)
        form.setVerticalSpacing(8)
        form.setRowWrapPolicy(QFormLayout.RowWrapPolicy.WrapAllRows)
        self.code_edit = QLineEdit()
        self.code_edit.setPlaceholderText("Paste the one-time code")
        self.code_edit.setAccessibleName("Enrollment code")
        form.addRow("Enrollment code", self.code_edit)
        code_hint = QLabel(
            "In the web portal: Recorders → Create enrollment code. "
            "It is shown once and expires after a few minutes."
        )
        code_hint.setWordWrap(True)
        set_label_role(code_hint, "hint")
        form.addRow(code_hint)
        self.name_edit = QLineEdit()
        self.name_edit.setPlaceholderText("e.g. Front office")
        self.name_edit.setMaxLength(64)
        self.name_edit.setAccessibleName("Recorder name")
        form.addRow("Recorder name", self.name_edit)
        layout.addLayout(form)

        self.error_label = QLabel("")
        self.error_label.setWordWrap(True)
        set_status_tone(self.error_label, "error")
        layout.addWidget(self.error_label)

        buttons = QHBoxLayout()
        buttons.setSpacing(8)
        self.unlink_button = QPushButton("Unlink")
        self.unlink_button.setToolTip("Stop cloud services for this computer")
        set_button_variant(self.unlink_button, "danger")
        buttons.addWidget(self.unlink_button)
        buttons.addStretch(1)
        self.link_button = QPushButton("Link")
        set_button_variant(self.link_button, "primary")
        buttons.addWidget(self.link_button)
        layout.addLayout(buttons)

        self._devices = DeviceList()
        self._pairing: PairingCode | None = None
        self._role_chosen = False
        self._pairing_timer = QTimer(self)
        self._pairing_timer.setSingleShot(True)
        self._pairing_timer.timeout.connect(self._on_pairing_expired)
        self.devices_card = self._build_devices()
        self.devices_card.setVisible(False)
        layout.addWidget(self.devices_card)
        # The AI assistant on this computer: approved on the same list.
        self.assistant_panel = LocalAssistantPanel(self._rpc, store=assistant_store)
        self.assistant_panel.setVisible(False)
        self.assistant_panel.changed.connect(self.refresh_devices)
        layout.addWidget(self.assistant_panel)
        # What the web portal may do here beyond its usual requests.
        self.permissions_panel = WebPermissionsPanel(self._rpc)
        layout.addWidget(self.permissions_panel)
        layout.addStretch(1)

        self.link_button.clicked.connect(self._on_link)
        self.unlink_button.clicked.connect(self._on_unlink)
        self.copy_fingerprint_button.clicked.connect(lambda: _copy(self.fingerprint_label.text()))

        self._update_controls()
        self._run("cloud.status", {}, _STATUS_TIMEOUT_S)

    # -- approved devices ---------------------------------------------------

    def _build_devices(self) -> QFrame:
        card = QFrame()
        card.setObjectName("settingsCard")
        box = QVBoxLayout(card)
        box.setContentsMargins(14, 12, 14, 12)
        box.setSpacing(8)
        title = QLabel("Approved browsers and phones")
        set_label_role(title, "sectionLabel")
        box.addWidget(title)
        intro = QLabel(
            "The web portal can change settings, manage cameras and read events and "
            "plugins on this recorder only from browsers and phones approved here. "
            "Approve one with a one-time pairing code."
        )
        intro.setWordWrap(True)
        set_label_role(intro, "hint")
        box.addWidget(intro)

        # The list cannot be used until it is reset.
        self.recovery_frame = QFrame()
        self.recovery_frame.setObjectName("settingsCard")
        recovery = QVBoxLayout(self.recovery_frame)
        recovery.setContentsMargins(12, 10, 12, 10)
        recovery.setSpacing(6)
        recovery_title = QLabel("Web portal requests are paused: reset the device list")
        set_label_role(recovery_title, "emphasis")
        set_status_tone(recovery_title, "error")
        recovery.addWidget(recovery_title)
        self.recovery_label = QLabel("")
        self.recovery_label.setWordWrap(True)
        set_status_tone(self.recovery_label, "warning")
        recovery.addWidget(self.recovery_label)
        recovery_buttons = QHBoxLayout()
        self.recovery_reset_button = QPushButton("Reset device list")
        set_button_variant(self.recovery_reset_button, "danger")
        recovery_buttons.addWidget(self.recovery_reset_button)
        recovery_buttons.addStretch(1)
        recovery.addLayout(recovery_buttons)
        self.recovery_frame.setVisible(False)
        box.addWidget(self.recovery_frame)

        # Make a pairing code.
        pair_row = QHBoxLayout()
        pair_row.setSpacing(8)
        pair_row.addWidget(QLabel("Role"))
        self.pair_role = QComboBox()
        self.pair_role.setAccessibleName("Role of the new device")
        for role in DEVICE_ROLES:
            self.pair_role.addItem(role_label(role), role)
        self.pair_role.setToolTip(
            "Owner: everything, including approving devices. Admin: settings and cameras. "
            "Viewer: watch and review only."
        )
        pair_row.addWidget(self.pair_role)
        pair_row.addWidget(QLabel("Device"))
        self.pair_kind = QComboBox()
        self.pair_kind.setAccessibleName("Kind of the new device")
        for kind in PAIRING_KINDS:
            self.pair_kind.addItem(kind_label(kind), kind)
        pair_row.addWidget(self.pair_kind)
        pair_row.addStretch(1)
        self.pair_button = QPushButton("Create pairing code")
        set_button_variant(self.pair_button, "primary")
        pair_row.addWidget(self.pair_button)
        box.addLayout(pair_row)

        # The code, while one is active.
        self.pairing_frame = QFrame()
        self.pairing_frame.setObjectName("settingsCard")
        pairing = QGridLayout(self.pairing_frame)
        pairing.setContentsMargins(12, 10, 12, 10)
        pairing.setHorizontalSpacing(14)
        pairing.setVerticalSpacing(6)
        self.qr_label = QLabel()
        self.qr_label.setFixedSize(_QR_SIDE, _QR_SIDE)
        self.qr_label.setAccessibleName("Pairing QR code")
        pairing.addWidget(self.qr_label, 0, 0, 4, 1, Qt.AlignmentFlag.AlignTop)
        code_row = QHBoxLayout()
        code_row.setSpacing(8)
        self.pair_code_label = _selectable(QLabel(""))
        self.pair_code_label.setFont(mono_font(18, QFont.Weight.DemiBold))
        self.pair_code_label.setAccessibleName("Pairing code")
        code_row.addWidget(self.pair_code_label)
        self.copy_code_button = QPushButton("Copy code")
        set_button_variant(self.copy_code_button, "secondary")
        code_row.addWidget(self.copy_code_button)
        self.copy_link_button = QPushButton("Copy link")
        self.copy_link_button.setToolTip("Copy the pairing link to open it in another browser")
        set_button_variant(self.copy_link_button, "ghost")
        code_row.addWidget(self.copy_link_button)
        code_row.addStretch(1)
        pairing.addLayout(code_row, 0, 1)
        self.pair_details_label = _selectable(QLabel(""))
        self.pair_details_label.setWordWrap(True)
        pairing.addWidget(self.pair_details_label, 1, 1)
        help_label = QLabel(_PAIR_HELP)
        help_label.setWordWrap(True)
        set_label_role(help_label, "hint")
        pairing.addWidget(help_label, 2, 1)
        cancel_row = QHBoxLayout()
        self.pair_cancel_button = QPushButton("Cancel code")
        self.pair_cancel_button.setToolTip("End this pairing code now")
        set_button_variant(self.pair_cancel_button, "secondary")
        cancel_row.addWidget(self.pair_cancel_button)
        cancel_row.addStretch(1)
        pairing.addLayout(cancel_row, 3, 1)
        pairing.setColumnStretch(1, 1)
        self.pairing_frame.setVisible(False)
        box.addWidget(self.pairing_frame)

        # The list.
        self.devices_table = QTableWidget(0, len(_DEVICE_COLUMNS))
        self.devices_table.setHorizontalHeaderLabels(list(_DEVICE_COLUMNS))
        self.devices_table.setAccessibleName("Approved devices")
        self.devices_table.verticalHeader().setVisible(False)
        self.devices_table.setSelectionBehavior(QAbstractItemView.SelectionBehavior.SelectRows)
        self.devices_table.setSelectionMode(QAbstractItemView.SelectionMode.SingleSelection)
        self.devices_table.setEditTriggers(QAbstractItemView.EditTrigger.NoEditTriggers)
        self.devices_table.setWordWrap(False)
        header = self.devices_table.horizontalHeader()
        header.setSectionResizeMode(QHeaderView.ResizeMode.ResizeToContents)
        header.setSectionResizeMode(0, QHeaderView.ResizeMode.Stretch)
        self.devices_table.setMinimumHeight(150)
        box.addWidget(self.devices_table)
        self.devices_empty_label = QLabel("No browser or phone is approved yet.")
        set_label_role(self.devices_empty_label, "hint")
        box.addWidget(self.devices_empty_label)

        actions = QHBoxLayout()
        actions.setSpacing(8)
        self.device_role = QComboBox()
        self.device_role.setAccessibleName("New role for the selected device")
        for role in DEVICE_ROLES:
            self.device_role.addItem(role_label(role), role)
        actions.addWidget(self.device_role)
        self.set_role_button = QPushButton("Change role")
        set_button_variant(self.set_role_button, "secondary")
        actions.addWidget(self.set_role_button)
        self.revoke_button = QPushButton("Remove…")
        self.revoke_button.setToolTip("Remove the selected device from the approved list")
        set_button_variant(self.revoke_button, "danger")
        actions.addWidget(self.revoke_button)
        actions.addStretch(1)
        self.refresh_button = QPushButton("Refresh")
        set_button_variant(self.refresh_button, "ghost")
        actions.addWidget(self.refresh_button)
        self.reset_button = QPushButton("Reset device list…")
        self.reset_button.setToolTip("Remove every browser and phone; all must be paired again")
        set_button_variant(self.reset_button, "danger")
        actions.addWidget(self.reset_button)
        box.addLayout(actions)

        self.devices_error_label = QLabel("")
        self.devices_error_label.setWordWrap(True)
        set_status_tone(self.devices_error_label, "error")
        box.addWidget(self.devices_error_label)

        self.pair_role.activated.connect(self._on_role_chosen)
        self.pair_button.clicked.connect(self._on_pair)
        self.pair_cancel_button.clicked.connect(self._on_pair_cancel)
        self.copy_code_button.clicked.connect(
            lambda: _copy(self._pairing.code if self._pairing else "")
        )
        self.copy_link_button.clicked.connect(
            lambda: _copy(self._pairing.url if self._pairing else "")
        )
        self.devices_table.itemSelectionChanged.connect(self._on_device_selected)
        self.set_role_button.clicked.connect(self._on_set_role)
        self.revoke_button.clicked.connect(self._on_revoke)
        self.refresh_button.clicked.connect(self.refresh_devices)
        self.reset_button.clicked.connect(self._on_reset)
        self.recovery_reset_button.clicked.connect(self._on_reset)
        return card

    def refresh_devices(self) -> None:
        self._run("cloud.devices.list", {}, _DEVICES_TIMEOUT_S)

    def selected_device(self) -> ApprovedDevice | None:
        rows = {index.row() for index in self.devices_table.selectionModel().selectedRows()}
        if len(rows) != 1:
            return None
        item = self.devices_table.item(rows.pop(), 0)
        device_id = item.data(Qt.ItemDataRole.UserRole) if item is not None else None
        return next((d for d in self._devices.devices if d.device_id == device_id), None)

    def _on_role_chosen(self, _index: int) -> None:
        self._role_chosen = True

    def _on_pair(self) -> None:
        params = {
            "role": self.pair_role.currentData(),
            "kind": self.pair_kind.currentData(),
        }
        self._run("cloud.devices.pair_code", params, _DEVICES_TIMEOUT_S)

    def _on_pair_cancel(self) -> None:
        self._run("cloud.devices.pair_cancel", {}, _DEVICES_TIMEOUT_S)

    def _on_pairing_expired(self) -> None:
        self._show_pairing(None)
        if not self.devices_card.isHidden():
            self.refresh_devices()

    def _on_device_selected(self) -> None:
        device = self.selected_device()
        if device is not None and device.role in DEVICE_ROLES:
            self.device_role.setCurrentIndex(DEVICE_ROLES.index(device.role))
        self._update_controls()

    def _on_set_role(self) -> None:
        device = self.selected_device()
        role = self.device_role.currentData()
        if device is None or role == device.role:
            return
        self._run(
            "cloud.devices.set_role",
            {"device_id": device.device_id, "role": role},
            _DEVICES_TIMEOUT_S,
        )

    def _on_revoke(self) -> None:
        device = self.selected_device()
        if device is None:
            return
        who = f" of {device.user_id}" if device.user_id else ""
        if ask(
            self,
            "Remove device",
            f"Remove {device.name} ({kind_label(device.kind).lower()}{who}) from the approved "
            "list? It can no longer use the web portal's settings, camera management, events "
            "or plugins on this recorder, and the same device key cannot be approved again.",
            yes_text="Remove",
            no_text="Cancel",
            destructive=True,
        ):
            self._run("cloud.devices.revoke", {"device_id": device.device_id}, _DEVICES_TIMEOUT_S)

    def _on_reset(self) -> None:
        if ask(
            self,
            "Reset device list",
            _RESET_TEXT,
            yes_text="Reset device list",
            no_text="Cancel",
            destructive=True,
        ):
            self._run("cloud.devices.reset", {}, _DEVICES_TIMEOUT_S)

    def _show_pairing(self, code: PairingCode | None) -> None:
        self._pairing = code
        self._pairing_timer.stop()
        self.pairing_frame.setVisible(code is not None)
        if code is None:
            self.pair_code_label.setText("")
            self.pair_details_label.setText("")
            self.qr_label.clear()
            return
        self.qr_label.setPixmap(qr_pixmap(code.svg))
        self.pair_code_label.setText(code.code)
        fingerprint = code.fingerprint or self._devices.fingerprint or ""
        lines = [
            f"Role: {role_label(code.role)} · Device: {kind_label(code.kind)}",
            f"Recorder fingerprint: {fingerprint}" if fingerprint else "",
            f"{code.expiry_text}.",
        ]
        self.pair_details_label.setText("\n".join(line for line in lines if line))
        self._pairing_timer.start(code.expires_in_s * 1000)

    def _show_devices(self, devices: DeviceList) -> None:
        self._devices = devices
        if self._status.phase == "linked":
            self.assistant_panel.show_devices(devices)
        if devices.fingerprint:
            self.fingerprint_label.setText(devices.fingerprint)
            self.fingerprint_row.setVisible(True)
        problem = devices.problem_text
        self.recovery_label.setText(problem or "")
        self.recovery_frame.setVisible(bool(problem))
        if devices.pairing is None:
            self._show_pairing(None)  # used, ended or cancelled elsewhere
        if not self._role_chosen:
            role = default_pairing_role(devices.active_owners)
            self.pair_role.setCurrentIndex(DEVICE_ROLES.index(role))
        selected = self.selected_device()
        table = self.devices_table
        table.setRowCount(0)
        for device in devices.devices:
            row = table.rowCount()
            table.insertRow(row)
            added = device.added_text()
            status = device.status_text()
            status = status[:1].upper() + status[1:]
            cells = (
                device.name,
                kind_label(device.kind),
                role_label(device.role),
                device.user_id or "—",
                status,
                added,
            )
            tooltip = f"Device ID: {device.device_id}"
            if device.kind == "mcp":
                tooltip += f"\nMay ask for: {device.policy_text() or 'nothing'}"
            for column, text in enumerate(cells):
                item = QTableWidgetItem(text)
                item.setToolTip(tooltip)
                if column == 0:
                    item.setData(Qt.ItemDataRole.UserRole, device.device_id)
                table.setItem(row, column, item)
            if selected is not None and device.device_id == selected.device_id:
                table.selectRow(row)
        self.devices_empty_label.setVisible(not devices.devices and not devices.problem)

    # -- actions ----------------------------------------------------------

    def _on_link(self) -> None:
        if self._status.can_confirm:
            # The claim was accepted earlier; finishing needs no new code.
            self._run("cloud.confirm", {}, _BEGIN_TIMEOUT_S)
            return
        try:
            params = begin_params(
                parse_enrollment_code(self.code_edit.text()), self.name_edit.text()
            )
        except ValueError as exc:
            self.error_label.setText(str(exc))
            return
        self.status_label.setText("Linking…")
        self._run("cloud.begin", params, _LINK_TIMEOUT_S)

    def _on_unlink(self) -> None:
        if ask(
            self,
            "Unlink from NeuroWatch Cloud",
            "Stop cloud services for this computer? Local cameras, recordings and "
            "playback are not affected.",
            yes_text="Unlink",
            no_text="Cancel",
            destructive=True,
        ):
            self._run("cloud.unlink", {}, _STATUS_TIMEOUT_S)

    # -- background RPC ---------------------------------------------------

    def _run(self, method: str, params: dict[str, Any], timeout: float) -> None:
        if self._busy:
            return
        self._busy = True
        if method.startswith("cloud.devices."):
            if method != "cloud.devices.list":
                self.devices_error_label.setText("")  # a refresh keeps the failure shown
        elif method != "cloud.status":
            self.error_label.setText("")  # a refresh keeps the last failure shown
        self._update_controls()
        worker = _CloudRpcWorker(self._rpc, method, params, timeout)
        worker.result.connect(self._on_result)
        worker.finished.connect(lambda: _LIVE_WORKERS.discard(worker))
        worker.finished.connect(worker.deleteLater)
        _LIVE_WORKERS.add(worker)
        worker.start()

    def _on_result(self, method: str, result: object) -> None:
        self._busy = False
        if method.startswith("cloud.devices."):
            self._on_devices_result(method, result)
            return
        if isinstance(result, Exception):
            logger.warning("Cloud link %s failed: %s", method, result)
            self.error_label.setText(operator_error(f"{method} failed: {result}"))
            self.status_label.setText(self._status.summary)
            self._update_controls()
            if method in ("cloud.begin", "cloud.confirm"):
                # The attempt may have taught the backend that this computer's
                # clock is off; show that next to the failure.
                self._run("cloud.status", {}, _STATUS_TIMEOUT_S)
            return
        if method == "cloud.unlink":
            self._run("cloud.status", {}, _STATUS_TIMEOUT_S)
            return
        if isinstance(result, dict):
            self._status = CloudLinkStatus.from_result(result)
            if method == "cloud.begin":
                self.code_edit.clear()  # the transfer proof is single-use
        linked_now = method in ("cloud.begin", "cloud.confirm") and self._status.phase == "linked"
        self.status_label.setText(_SUCCESS if linked_now else self._status.summary)
        self.cloud_label.setText(self._status.cloud_description)
        warning = self._status.clock_warning or ""
        self.clock_label.setText(warning)
        self.clock_label.setVisible(bool(warning))
        fingerprint = self._status.fingerprint or ""
        self.fingerprint_label.setText(fingerprint)
        self.fingerprint_row.setVisible(bool(fingerprint))
        linked = self._status.phase == "linked" and self._status.cloud_configured
        self.devices_card.setVisible(linked)
        self.assistant_panel.setVisible(linked)
        if linked:
            self.permissions_panel.refresh()
        else:
            self.permissions_panel.setVisible(False)
        if not linked:
            self._show_pairing(None)
            self._show_devices(DeviceList(fingerprint=fingerprint))
        elif self._status.devices is not None:
            problem = list_problem_text(self._status.devices.problem)
            self.recovery_label.setText(problem or "")
            self.recovery_frame.setVisible(bool(problem))
        self._update_controls()
        if linked:
            self.refresh_devices()

    def _on_devices_result(self, method: str, result: object) -> None:
        if isinstance(result, Exception):
            logger.warning("Cloud %s failed: %s", method, result)
            self.devices_error_label.setText(f"{_ACTIONS[method]}: {device_error(result)}")
            self._update_controls()
            if method != "cloud.devices.list":
                self.refresh_devices()  # show the list as it now is
            return
        if method == "cloud.devices.list":
            self._show_devices(DeviceList.from_result(result))
            self._update_controls()
            return
        if method == "cloud.devices.pair_code":
            code = PairingCode.from_result(result)
            self._show_pairing(code)
            self._update_controls()
            return
        if method in ("cloud.devices.pair_cancel", "cloud.devices.reset"):
            self._show_pairing(None)
        if method == "cloud.devices.reset":
            self._role_chosen = False
        self._update_controls()
        self.refresh_devices()

    def _update_controls(self) -> None:
        idle = not self._busy
        self.link_button.setEnabled(idle and (self._status.can_begin or self._status.can_confirm))
        self.code_edit.setEnabled(idle and self._status.can_begin)
        self.name_edit.setEnabled(idle and self._status.can_begin)
        self.unlink_button.setEnabled(idle and self._status.can_unlink)
        usable = idle and not self._devices.problem
        device = self.selected_device()
        self.pair_button.setEnabled(usable)
        self.pair_role.setEnabled(usable)
        self.pair_kind.setEnabled(usable)
        self.pair_cancel_button.setEnabled(idle)
        self.refresh_button.setEnabled(idle)
        self.reset_button.setEnabled(idle)
        self.recovery_reset_button.setEnabled(idle)
        self.revoke_button.setEnabled(usable and device is not None and device.status != "revoked")
        can_role = usable and device is not None and device.can_change_role
        self.device_role.setEnabled(can_role)
        self.set_role_button.setEnabled(can_role)
