"""Directory (LDAP / Active Directory) sign-in settings, a page of Users &
Permissions (``accounts.set_directory``, ``accounts.test_directory``).

The recorder keeps the service account's password sealed and never sends it
back: the panel only learns whether one is stored, and sends a password only
when the admin types a new one. Saving checks everything on the recorder
(for example that a local admin exists, so someone can always sign in when
the directory cannot be reached).
"""

from __future__ import annotations

from collections.abc import Callable
from typing import Any

from PySide6.QtCore import Qt
from PySide6.QtGui import QAction
from PySide6.QtWidgets import (
    QCheckBox,
    QComboBox,
    QFileDialog,
    QHBoxLayout,
    QHeaderView,
    QLabel,
    QLineEdit,
    QMenu,
    QPushButton,
    QScrollArea,
    QSpinBox,
    QTableWidget,
    QTableWidgetItem,
    QToolButton,
    QVBoxLayout,
    QWidget,
)

from neurowatch.theme import as_switch, set_button_variant, set_label_role, set_status_tone
from neurowatch.widgets.form_parts import settings_card, settings_form

#: Runs an IPC call on a worker and hands its answer (or error) to ``done``.
Run = Callable[[str, dict[str, Any], Callable[[object], None]], None]

ROLES: tuple[tuple[str, str], ...] = (
    ("viewer", "Viewer"),
    ("operator", "Operator"),
    ("admin", "Admin"),
)
ROLE_NAMES = dict(ROLES)
DEFAULT_RECHECK_MINUTES = 15
MAX_RECHECK_MINUTES = 24 * 60
INSECURE_WARNING = (
    "Unencrypted LDAP sends every password across the network readable by anyone who can "
    "watch it. Use it only for testing on a network you trust; prefer ldaps:// or StartTLS."
)
STORED_PASSWORD = "stored; leave empty to keep it"


def _text(value: object) -> str:
    return value if isinstance(value, str) else ""


class _CameraPicker(QToolButton):
    """A mapping's cameras: every camera, or the ones ticked in its menu."""

    def __init__(self, cameras: list[tuple[str, str]], chosen: list[str]) -> None:
        super().__init__()
        self._names = dict(cameras)
        self.setPopupMode(QToolButton.ToolButtonPopupMode.InstantPopup)
        self.setAccessibleName("Cameras of this group")
        menu = QMenu(self)
        self._actions: dict[str, QAction] = {}
        for camera_id, name in cameras:
            action = QAction(name, menu)
            action.setCheckable(True)
            action.setChecked(camera_id in chosen)
            action.toggled.connect(lambda _on: self._label())
            menu.addAction(action)
            self._actions[camera_id] = action
        # Cameras the recorder no longer has stay chosen until unticked.
        for camera_id in chosen:
            if camera_id not in self._actions:
                action = QAction(camera_id, menu)
                action.setCheckable(True)
                action.setChecked(True)
                action.toggled.connect(lambda _on: self._label())
                menu.addAction(action)
                self._actions[camera_id] = action
        self.setMenu(menu)
        self._label()

    def chosen(self) -> list[str]:
        return [camera_id for camera_id, action in self._actions.items() if action.isChecked()]

    def _label(self) -> None:
        chosen = self.chosen()
        self.setText(", ".join(self._names.get(c, c) for c in chosen) if chosen else "Every camera")


class MappingRows:
    """The group mappings table of a sign-in source's settings page: a
    group, its role and its cameras per row, in order."""

    _cameras: list[tuple[str, str]]
    mappings: QTableWidget
    add_mapping: QPushButton
    remove_mapping: QPushButton
    move_up: QPushButton
    move_down: QPushButton

    def _build_mappings(self, layout: QVBoxLayout, hint_text: str) -> None:
        card, box, _ = settings_card("Groups and roles", hint_text)
        layout.addWidget(card)
        self.mappings = QTableWidget(0, 3)
        self.mappings.setAccessibleName("Group mappings")
        self.mappings.setHorizontalHeaderLabels(["Group", "Role", "Cameras"])
        header = self.mappings.horizontalHeader()
        header.setSectionResizeMode(0, QHeaderView.ResizeMode.Stretch)
        header.setSectionResizeMode(1, QHeaderView.ResizeMode.ResizeToContents)
        header.setSectionResizeMode(2, QHeaderView.ResizeMode.ResizeToContents)
        self.mappings.verticalHeader().hide()
        self.mappings.setMinimumHeight(140)
        box.addWidget(self.mappings)
        rows = QHBoxLayout()
        rows.setSpacing(8)
        self.add_mapping = QPushButton("Add Group")
        self.add_mapping.clicked.connect(lambda: self._add_row("", "viewer", []))
        self.remove_mapping = QPushButton("Remove")
        self.remove_mapping.clicked.connect(self._remove_row)
        self.move_up = QPushButton("Move Up")
        self.move_up.clicked.connect(lambda: self._move(-1))
        self.move_down = QPushButton("Move Down")
        self.move_down.clicked.connect(lambda: self._move(1))
        for button in (self.add_mapping, self.remove_mapping, self.move_up, self.move_down):
            rows.addWidget(button)
        rows.addStretch(1)
        box.addLayout(rows)
        self.mappings.itemSelectionChanged.connect(self._sync)

    def mapping_rows(self) -> list[dict[str, Any]]:
        rows: list[dict[str, Any]] = []
        for row in range(self.mappings.rowCount()):
            item = self.mappings.item(row, 0)
            role = self.mappings.cellWidget(row, 1)
            picker = self.mappings.cellWidget(row, 2)
            role_key = role.currentData() if isinstance(role, QComboBox) else "viewer"
            cameras = picker.chosen() if isinstance(picker, _CameraPicker) else []
            rows.append(
                {
                    "group": item.text().strip() if item is not None else "",
                    "role": role_key,
                    "cameras": [] if role_key == "admin" else cameras,
                }
            )
        return rows

    def _add_row(self, group: str, role: str, cameras: list[str]) -> None:
        row = self.mappings.rowCount()
        self.mappings.insertRow(row)
        self.mappings.setItem(row, 0, QTableWidgetItem(group))
        self._set_widgets(row, role, cameras)
        self.mappings.setCurrentCell(row, 0)
        self._sync()

    def _set_widgets(self, row: int, role: str, cameras: list[str]) -> None:
        combo = QComboBox()
        combo.setAccessibleName("Role of this group")
        for key, name in ROLES:
            combo.addItem(name, key)
        combo.setCurrentIndex(max(0, combo.findData(role)))
        picker = _CameraPicker(self._cameras, cameras)
        # Admins have every camera.
        picker.setEnabled(role != "admin")
        combo.currentIndexChanged.connect(
            lambda _i, c=combo, p=picker: p.setEnabled(c.currentData() != "admin")
        )
        self.mappings.setCellWidget(row, 1, combo)
        self.mappings.setCellWidget(row, 2, picker)

    def _remove_row(self) -> None:
        row = self.mappings.currentRow()
        if 0 <= row < self.mappings.rowCount():
            self.mappings.removeRow(row)
        self._sync()

    def _move(self, step: int) -> None:
        row = self.mappings.currentRow()
        target = row + step
        if not (0 <= row < self.mappings.rowCount() and 0 <= target < self.mappings.rowCount()):
            return
        rows = self.mapping_rows()
        rows[row], rows[target] = rows[target], rows[row]
        for index in (row, target):
            mapping = rows[index]
            self.mappings.setItem(index, 0, QTableWidgetItem(mapping["group"]))
            self._set_widgets(index, mapping["role"], mapping["cameras"])
        self.mappings.setCurrentCell(target, 0)
        self._sync()

    def _sync(self) -> None:
        row = self.mappings.currentRow()
        count = self.mappings.rowCount()
        has = 0 <= row < count
        self.remove_mapping.setEnabled(has)
        self.move_up.setEnabled(has and row > 0)
        self.move_down.setEnabled(has and row < count - 1)

    def load_mappings(self, mappings: object) -> None:
        self.mappings.setRowCount(0)
        for mapping in mappings if isinstance(mappings, list) else []:
            if isinstance(mapping, dict):
                cameras = mapping.get("cameras")
                self._add_row(
                    _text(mapping.get("group")),
                    _text(mapping.get("role")) or "viewer",
                    [c for c in cameras if isinstance(c, str)] if isinstance(cameras, list) else [],
                )
        self._sync()


class DirectoryPanel(MappingRows, QWidget):
    """Every directory setting, the group mappings, and a connection test."""

    def __init__(self, cameras: list[tuple[str, str]], run: Run) -> None:
        super().__init__()
        self._cameras = cameras
        self._run = run
        self._has_password = False
        self.saved: dict[str, Any] | None = None

        outer = QVBoxLayout(self)
        outer.setContentsMargins(0, 0, 0, 0)
        scroll = QScrollArea()
        scroll.setWidgetResizable(True)
        scroll.setFrameShape(QScrollArea.Shape.NoFrame)
        outer.addWidget(scroll)
        body = QWidget()
        body.setObjectName("settingsPage")
        scroll.setWidget(body)
        layout = QVBoxLayout(body)
        layout.setContentsMargins(0, 0, 12, 0)
        layout.setSpacing(14)

        title = QLabel("Directory (LDAP / Active Directory)")
        title.setObjectName("settingsPageTitle")
        layout.addWidget(title)
        intro = QLabel(
            "Let people sign in with their LDAP or Active Directory account. Their groups "
            "decide their role here. Local accounts keep working, and at least one local "
            "admin is needed, so you can still sign in when the directory cannot be reached."
        )
        intro.setWordWrap(True)
        set_label_role(intro, "hint")
        layout.addWidget(intro)
        self.enabled = as_switch(QCheckBox("Allow sign-in with directory accounts"))
        layout.addWidget(self.enabled)

        server_card, server_box, _ = settings_card(
            "Connection",
            "The directory server, and the account NeuroWatch looks users up with.",
        )
        layout.addWidget(server_card)
        server = settings_form(server_box)
        self.label = QLineEdit()
        self.label.setMaxLength(64)
        self.label.setPlaceholderText("Directory")
        self.label.setAccessibleName("Name shown at sign-in")
        server.addRow("Name at sign-in", self.label)
        self.url = QLineEdit()
        self.url.setPlaceholderText("ldaps://dc.example.com")
        self.url.setAccessibleName("Directory server address")
        server.addRow("Server", self.url)
        self.starttls = QCheckBox("Use StartTLS (for ldap:// addresses)")
        server.addRow("", self.starttls)
        self.allow_insecure = QCheckBox("Allow unencrypted LDAP (not recommended)")
        server.addRow("", self.allow_insecure)
        self.insecure_warning = QLabel(INSECURE_WARNING)
        self.insecure_warning.setWordWrap(True)
        set_status_tone(self.insecure_warning, "warning")
        self.insecure_warning.hide()
        server.addRow("", self.insecure_warning)
        ca_row = QHBoxLayout()
        ca_row.setSpacing(8)
        self.ca_file = QLineEdit()
        self.ca_file.setPlaceholderText("optional: the directory's CA certificate (PEM)")
        self.ca_file.setAccessibleName("CA certificate file")
        browse = QPushButton("Browse…")
        browse.clicked.connect(self._browse_ca)
        ca_row.addWidget(self.ca_file, 1)
        ca_row.addWidget(browse)
        server.addRow("CA certificate", ca_row)
        self.fingerprint = QLineEdit()
        self.fingerprint.setPlaceholderText("optional: SHA-256 of the server certificate")
        self.fingerprint.setAccessibleName("Certificate fingerprint")
        server.addRow("Fingerprint", self.fingerprint)
        self.base_dn = QLineEdit()
        self.base_dn.setPlaceholderText("DC=example,DC=com")
        self.base_dn.setAccessibleName("Base DN")
        server.addRow("Base DN", self.base_dn)
        self.bind_dn = QLineEdit()
        self.bind_dn.setPlaceholderText("CN=neurowatch,OU=Service Accounts,DC=example,DC=com")
        self.bind_dn.setAccessibleName("Bind DN")
        server.addRow("Bind DN", self.bind_dn)
        self.bind_password = QLineEdit()
        self.bind_password.setEchoMode(QLineEdit.EchoMode.Password)
        self.bind_password.setAccessibleName("Bind password")
        server.addRow("Bind password", self.bind_password)
        self.user_filter = QLineEdit()
        self.user_filter.setAccessibleName("User filter")
        server.addRow("User filter", self.user_filter)
        self.username_attributes = QLineEdit()
        self.username_attributes.setPlaceholderText("sAMAccountName, userPrincipalName")
        self.username_attributes.setAccessibleName("Sign-in name attributes")
        server.addRow("Name attributes", self.username_attributes)
        self.group_attribute = QLineEdit()
        self.group_attribute.setPlaceholderText("memberOf")
        self.group_attribute.setAccessibleName("Group attribute")
        server.addRow("Group attribute", self.group_attribute)
        self.nested_groups = QCheckBox("Include nested groups (Active Directory)")
        server.addRow("", self.nested_groups)

        self._build_mappings(
            layout,
            "A group's DN, or its name. Of a user's groups listed here, the highest role "
            "wins; groups with that role add up their cameras. Without a listed group, "
            "nobody signs in.",
        )

        more_card, more_box, _ = settings_card(
            "Signed-in users",
            "How directory users stay signed in.",
        )
        layout.addWidget(more_card)
        more = settings_form(more_box)
        self.trust_mfa = QCheckBox("Trust the directory's own MFA")
        self.trust_mfa.setToolTip(
            "On: directory users are not asked for a NeuroWatch two-step code. Off: those who "
            "turned on two-step sign-in here give a code after their password."
        )
        more.addRow("", self.trust_mfa)
        self.recheck = QSpinBox()
        self.recheck.setRange(1, MAX_RECHECK_MINUTES)
        self.recheck.setSuffix(" min")
        self.recheck.setValue(DEFAULT_RECHECK_MINUTES)
        self.recheck.setAccessibleName("Check signed-in users again every")
        more.addRow("Check users again every", self.recheck)

        test_row = QHBoxLayout()
        test_row.setSpacing(8)
        self.test_user = QLineEdit()
        self.test_user.setPlaceholderText("optional: a user name to look up")
        self.test_user.setAccessibleName("Test user name")
        self.test = QPushButton("Test Connection")
        self.test.clicked.connect(self._test)
        test_row.addWidget(self.test_user, 1)
        test_row.addWidget(self.test)
        layout.addLayout(test_row)
        self.result = QLabel()
        self.result.setWordWrap(True)
        self.result.setTextInteractionFlags(Qt.TextInteractionFlag.TextSelectableByMouse)
        layout.addWidget(self.result)

        save_row = QHBoxLayout()
        save_row.addStretch(1)
        self.save = QPushButton("Save Directory Settings")
        set_button_variant(self.save, "primary")
        self.save.clicked.connect(self._save)
        save_row.addWidget(self.save)
        layout.addLayout(save_row)
        layout.addStretch(1)

        self.allow_insecure.toggled.connect(self.insecure_warning.setVisible)
        self._sync()

    # --- loading and reading ----------------------------------------------

    def load(self, directory: dict[str, Any]) -> None:
        """Show the recorder's settings (``accounts.get``'s ``directory``)."""
        self.enabled.setChecked(directory.get("enabled") is True)
        self.label.setText(_text(directory.get("label")))
        self.url.setText(_text(directory.get("url")))
        self.starttls.setChecked(directory.get("starttls") is True)
        self.allow_insecure.setChecked(directory.get("allow_insecure_ldap") is True)
        self.ca_file.setText(_text(directory.get("ca_file")))
        self.fingerprint.setText(_text(directory.get("fingerprint")))
        self.base_dn.setText(_text(directory.get("base_dn")))
        self.bind_dn.setText(_text(directory.get("bind_dn")))
        self.user_filter.setText(_text(directory.get("user_filter")))
        attributes = directory.get("username_attributes")
        self.username_attributes.setText(
            ", ".join(a for a in attributes if isinstance(a, str))
            if isinstance(attributes, list)
            else ""
        )
        self.group_attribute.setText(_text(directory.get("group_attribute")))
        self.nested_groups.setChecked(directory.get("nested_groups") is True)
        self.trust_mfa.setChecked(directory.get("trust_directory_mfa") is True)
        seconds = directory.get("recheck_interval_secs")
        minutes = seconds // 60 if isinstance(seconds, int) else DEFAULT_RECHECK_MINUTES
        self.recheck.setValue(max(1, min(MAX_RECHECK_MINUTES, minutes)))
        self._has_password = directory.get("has_bind_password") is True
        self.bind_password.clear()
        self.bind_password.setPlaceholderText(
            STORED_PASSWORD if self._has_password else "the service account's password"
        )
        self.load_mappings(directory.get("mappings"))

    def changes(self) -> dict[str, Any] | str:
        """``accounts.set_directory``'s ``directory``, or what is wrong. The
        bind password is sent only when one was typed."""
        mappings = self.mapping_rows()
        if any(not m["group"] for m in mappings):
            return "Enter a group for every row, or remove the empty row."
        attributes = [a.strip() for a in self.username_attributes.text().split(",") if a.strip()]
        changes: dict[str, Any] = {
            "enabled": self.enabled.isChecked(),
            "label": self.label.text().strip(),
            "url": self.url.text().strip(),
            "starttls": self.starttls.isChecked(),
            "allow_insecure_ldap": self.allow_insecure.isChecked(),
            "ca_file": self.ca_file.text().strip(),
            "fingerprint": self.fingerprint.text().strip(),
            "base_dn": self.base_dn.text().strip(),
            "bind_dn": self.bind_dn.text().strip(),
            "user_filter": self.user_filter.text().strip(),
            "username_attributes": attributes,
            "group_attribute": self.group_attribute.text().strip(),
            "nested_groups": self.nested_groups.isChecked(),
            "mappings": mappings,
            "trust_directory_mfa": self.trust_mfa.isChecked(),
            "recheck_interval_secs": self.recheck.value() * 60,
        }
        if self.bind_password.text():
            changes["bind_password"] = self.bind_password.text()
        return changes

    # --- actions ----------------------------------------------------------

    def _browse_ca(self) -> None:
        path, _ = QFileDialog.getOpenFileName(
            self, "CA certificate", "", "Certificates (*.pem *.crt *.cer);;All files (*)"
        )
        if path:
            self.ca_file.setText(path)

    def _show(self, text: str, tone: str) -> None:
        self.result.setText(text)
        set_status_tone(self.result, tone)

    def _save(self) -> None:
        changes = self.changes()
        if isinstance(changes, str):
            self._show(changes, "error")
            return
        self.save.setEnabled(False)

        def done(result: object) -> None:
            self.save.setEnabled(True)
            directory = result.get("directory") if isinstance(result, dict) else None
            if isinstance(directory, dict):
                self.saved = directory
                self.load(directory)
                self._show("Directory settings saved.", "success")
            else:
                self._show(f"Not saved: {result}", "error")

        self._run("accounts.set_directory", {"directory": changes}, done)

    def _test(self) -> None:
        changes = self.changes()
        if isinstance(changes, str):
            self._show(changes, "error")
            return
        params: dict[str, Any] = {"directory": changes}
        name = self.test_user.text().strip()
        if name:
            params["username"] = name
        self.test.setEnabled(False)
        self._show("Testing…", "muted")

        def done(result: object) -> None:
            self.test.setEnabled(True)
            self._show(*test_summary(result, name, dict(self._cameras)))

        self._run("accounts.test_directory", params, done)


def test_summary(result: object, name: str, cameras: dict[str, str]) -> tuple[str, str]:
    """What an ``accounts.test_directory`` answer means, and its tone."""
    if not isinstance(result, dict):
        return f"Test failed: {result}", "error"
    if result.get("ok") is not True:
        return f"Test failed: {result.get('error') or 'no answer'}", "error"
    user = result.get("user")
    if not isinstance(user, dict):
        return "Connected, and the service account signed in.", "success"
    groups = [g for g in user.get("groups") or [] if isinstance(g, str)]
    lines = [
        f"Found {name}: {_text(user.get('dn'))}",
        f"Signs in here as {_text(user.get('username'))}.",
        "Groups: " + ("; ".join(groups) if groups else "none"),
    ]
    if user.get("disabled") is True:
        lines.append("The account is turned off in the directory: it cannot sign in.")
        return "\n".join(lines), "warning"
    role = user.get("role")
    if not isinstance(role, str):
        lines.append("No group above matches: this user could not sign in.")
        return "\n".join(lines), "warning"
    allowed = [c for c in user.get("cameras") or [] if isinstance(c, str)]
    where = ", ".join(cameras.get(c, c) for c in allowed) if allowed else "every camera"
    lines.append(f"Role: {ROLE_NAMES.get(role, role)} · {where}")
    return "\n".join(lines), "success"
