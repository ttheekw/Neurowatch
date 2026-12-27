"""Users & Permissions: the recorder's local accounts (``accounts.*``) and
whether it requires sign-in; and changing your own password.

Changes apply at once on the recorder (each on a worker thread): there is
nothing to save at the end. Recorders that offer directory sign-in (LDAP or
Active Directory) get a second page for its settings
(``dialogs.directory_panel``); the users list then also shows the directory
users who signed in here. Likewise recorders that offer single sign-on
(OpenID Connect) get a page for it (``dialogs.oidc_panel``), and list its
users; and so do recorders that offer SAML 2.0 single sign-on
(``dialogs.saml_panel``).
"""

from __future__ import annotations

from typing import Any

from PySide6.QtCore import QSize, Signal
from PySide6.QtWidgets import (
    QButtonGroup,
    QCheckBox,
    QComboBox,
    QDialog,
    QDialogButtonBox,
    QFormLayout,
    QGridLayout,
    QHBoxLayout,
    QLabel,
    QLineEdit,
    QListWidget,
    QPushButton,
    QRadioButton,
    QTabWidget,
    QVBoxLayout,
    QWidget,
)

from neurowatch.ipc import auth
from neurowatch.ipc.sync_client import SyncIpcClient
from neurowatch.theme import (
    apply_dialog_theme,
    as_switch,
    set_button_variant,
    set_label_role,
    set_status_tone,
    style_button_box,
)
from neurowatch.utils.dialogs import run_dialog
from neurowatch.utils.forms import align_labels, name_box
from neurowatch.utils.screens import screen_of
from neurowatch.utils.threads import Worker
from neurowatch.widgets.form_parts import SectionMenu
from neurowatch.widgets.window_chrome import install_dialog_chrome, resize_window

ROLES: tuple[tuple[str, str, str], ...] = (
    ("viewer", "Viewer", "Watches live video and recordings and reviews events."),
    (
        "operator",
        "Operator",
        "Also steers PTZ cameras, adds bookmarks, exports clips and starts or stops recording.",
    ),
    ("admin", "Admin", "Also changes settings, cameras, alerts and accounts, on every camera."),
)
ROLE_NAMES = {key: name for key, name, _ in ROLES}
MIN_PASSWORD = 8


class _Call(Worker):
    done = Signal(object)

    def __init__(self, endpoint: str | None, method: str, params: dict[str, Any]) -> None:
        super().__init__()
        self._endpoint, self._method, self._params = endpoint, method, params

    def run(self) -> None:
        try:
            self.done.emit(SyncIpcClient(endpoint=self._endpoint).call(self._method, self._params))
        except Exception as exc:
            self.done.emit(exc)


def is_directory_user(user: dict[str, Any]) -> bool:
    return user.get("source") == "directory"


def is_oidc_user(user: dict[str, Any]) -> bool:
    return user.get("source") == "oidc"


def is_saml_user(user: dict[str, Any]) -> bool:
    return user.get("source") == "saml"


def is_external_user(user: dict[str, Any]) -> bool:
    """A user whose role comes from their groups elsewhere (a directory or a
    single sign-on provider), not from this recorder."""
    return is_directory_user(user) or is_oidc_user(user) or is_saml_user(user)


def user_summary(user: dict[str, Any], cameras: dict[str, str]) -> str:
    role = ROLE_NAMES.get(str(user.get("role")), str(user.get("role")))
    allowed = user.get("cameras") or []
    where = ", ".join(cameras.get(c, c) for c in allowed) if allowed else "every camera"
    summary = f"{user.get('username', '')} · {role} · {where}"
    if is_directory_user(user):
        summary = f"{summary} · from the directory"
    elif is_oidc_user(user):
        summary = f"{summary} · single sign-on"
    elif is_saml_user(user):
        summary = f"{summary} · SAML single sign-on"
    return f"{summary} · Two-step on" if user.get("two_step") else summary


def password_problem(password: str, confirm: str, required: bool) -> str | None:
    if not password and not required:
        return None
    if len(password) < MIN_PASSWORD:
        return f"Use a password of at least {MIN_PASSWORD} characters."
    if password != confirm:
        return "The two passwords differ."
    return None


class _Worker:
    """Runs calls one at a time for a dialog and keeps them alive."""

    def __init__(self, endpoint: str | None) -> None:
        self.endpoint = endpoint
        self.running: set[_Call] = set()

    def run(self, method: str, params: dict[str, Any], done: Any) -> None:
        call = _Call(self.endpoint, method, params)
        self.running.add(call)
        call.done.connect(done)
        call.finished.connect(lambda: self.running.discard(call))
        call.finished.connect(call.deleteLater)
        call.start()

    def wait(self) -> None:
        for call in list(self.running):
            call.wait(10_000)


class UserDialog(QDialog):
    """A new user, or an existing user's role, cameras and password."""

    def __init__(
        self,
        endpoint: str | None,
        cameras: list[tuple[str, str]],
        user: dict[str, Any] | None = None,
        parent: QWidget | None = None,
    ) -> None:
        super().__init__(parent)
        self._calls = _Worker(endpoint)
        self._new = user is None
        self.saved: dict[str, Any] | None = None
        self.setWindowTitle("User")
        self.setMinimumWidth(480)
        apply_dialog_theme(self)
        title = "Add user" if user is None else f"Edit {user['username']}"
        layout = install_dialog_chrome(self, title)
        layout.setSpacing(12)
        form = QFormLayout()
        form.setVerticalSpacing(10)
        self.username = QLineEdit("" if user is None else str(user["username"]))
        self.username.setMaxLength(32)
        self.username.setPlaceholderText("letters, digits, . _ -")
        self.username.setAccessibleName("User name")
        self.username.setReadOnly(not self._new)
        form.addRow("User name", self.username)
        self.role = QComboBox()
        self.role.setAccessibleName("Role")
        for key, name, _ in ROLES:
            self.role.addItem(name, key)
        self.role.setCurrentIndex(max(0, self.role.findData((user or {}).get("role", "viewer"))))
        form.addRow("Role", self.role)
        self.role_help = QLabel()
        self.role_help.setWordWrap(True)
        set_label_role(self.role_help, "hint")
        form.addRow("", self.role_help)
        layout.addLayout(form)

        self.cameras_box = QWidget()
        cameras_layout = QVBoxLayout(self.cameras_box)
        cameras_layout.setContentsMargins(0, 0, 0, 0)
        heading = QLabel("Cameras")
        set_label_role(heading, "sectionLabel")
        cameras_layout.addWidget(heading)
        self.all_cameras = QRadioButton("Every camera")
        self.some_cameras = QRadioButton("Only these cameras")
        group = QButtonGroup(self)
        group.addButton(self.all_cameras)
        group.addButton(self.some_cameras)
        cameras_layout.addWidget(self.all_cameras)
        cameras_layout.addWidget(self.some_cameras)
        grid = QGridLayout()
        grid.setContentsMargins(24, 0, 0, 0)
        allowed = (user or {}).get("cameras") or []
        self.camera_boxes: dict[str, QCheckBox] = {}
        for index, (camera_id, name) in enumerate(cameras):
            box = name_box(name, 120)
            box.setChecked(camera_id in allowed)
            self.camera_boxes[camera_id] = box
            grid.addWidget(box, index // 3, index % 3)
        cameras_layout.addLayout(grid)
        (self.some_cameras if allowed else self.all_cameras).setChecked(True)
        self.some_cameras.toggled.connect(self._sync)
        layout.addWidget(self.cameras_box)

        passwords = QFormLayout()
        self.password = QLineEdit()
        self.password.setEchoMode(QLineEdit.EchoMode.Password)
        self.password.setAccessibleName("Password")
        self.password.setPlaceholderText(
            f"at least {MIN_PASSWORD} characters"
            if self._new
            else "leave empty to keep the password"
        )
        self.confirm = QLineEdit()
        self.confirm.setEchoMode(QLineEdit.EchoMode.Password)
        self.confirm.setAccessibleName("Repeat password")
        passwords.addRow("Password", self.password)
        passwords.addRow("Repeat it", self.confirm)
        layout.addLayout(passwords)
        align_labels(form, passwords)

        self.error = QLabel()
        self.error.setWordWrap(True)
        set_status_tone(self.error, "error")
        self.error.hide()
        layout.addWidget(self.error)
        buttons = QDialogButtonBox(
            QDialogButtonBox.StandardButton.Save | QDialogButtonBox.StandardButton.Cancel
        )
        self._save = buttons.button(QDialogButtonBox.StandardButton.Save)
        buttons.accepted.connect(self._submit)
        buttons.rejected.connect(self.reject)
        style_button_box(buttons)
        layout.addWidget(buttons)
        self.role.currentIndexChanged.connect(self._sync)
        self._sync()

    def _sync(self) -> None:
        role = self.role.currentData()
        self.role_help.setText(next(text for key, _, text in ROLES if key == role))
        # Admins manage every camera.
        self.cameras_box.setVisible(role != "admin")
        for box in self.camera_boxes.values():
            box.setEnabled(self.some_cameras.isChecked())

    def request(self) -> dict[str, Any] | str:
        """``accounts.set_user`` parameters, or what is wrong."""
        name = self.username.text().strip()
        if not name:
            return "Enter a user name."
        problem = password_problem(self.password.text(), self.confirm.text(), self._new)
        if problem:
            return problem
        role = str(self.role.currentData())
        cameras = (
            [cid for cid, box in self.camera_boxes.items() if box.isChecked()]
            if role != "admin" and self.some_cameras.isChecked()
            else []
        )
        if role != "admin" and self.some_cameras.isChecked() and not cameras:
            return "Choose at least one camera, or Every camera."
        params: dict[str, Any] = {"username": name, "role": role, "cameras": cameras}
        if self.password.text():
            params["password"] = self.password.text()
        return params

    def _submit(self) -> None:
        params = self.request()
        if isinstance(params, str):
            self._show(params)
            return
        self._save.setEnabled(False)
        self._calls.run("accounts.set_user", params, self._done)

    def _show(self, text: str) -> None:
        self.error.setText(text)
        self.error.show()

    def _done(self, result: object) -> None:
        self._save.setEnabled(True)
        if isinstance(result, dict):
            self.saved = result
            self.accept()
        else:
            self._show(f"Not saved: {result}")

    def done(self, result: int) -> None:
        self._calls.wait()
        super().done(result)


class UsersDialog(QDialog):
    def __init__(
        self, endpoint: str | None, cameras: list[tuple[str, str]], parent: QWidget | None = None
    ) -> None:
        super().__init__(parent)
        self._endpoint = endpoint
        self._cameras = cameras
        self._calls = _Worker(endpoint)
        self._users: list[dict[str, Any]] = []
        self._enabled = False
        #: Sign-in was turned on here while this app had no session.
        self.requires_sign_in_now = False
        self.setWindowTitle("Users & Permissions")
        self.setMinimumSize(820, 560)
        apply_dialog_theme(self)
        outer = install_dialog_chrome(self, "Users & permissions", resizable=True)
        outer.setSpacing(10)
        body = QHBoxLayout()
        body.setSpacing(20)
        self.tabs = QTabWidget()
        self.menu = SectionMenu(self.tabs, "Users & permissions sections")
        self.menu.setFixedWidth(190)
        body.addWidget(self.menu)
        body.addWidget(self.tabs, 1)
        outer.addLayout(body, 1)
        accounts_page = QWidget()
        layout = QVBoxLayout(accounts_page)
        layout.setContentsMargins(0, 0, 0, 0)
        layout.setSpacing(12)
        title = QLabel("Accounts")
        title.setObjectName("settingsPageTitle")
        layout.addWidget(title)
        self.menu.add_page(accounts_page, "Accounts")
        from neurowatch.dialogs.directory_panel import DirectoryPanel

        self.directory = DirectoryPanel(cameras, self._calls.run)
        # Shown once the recorder says it offers directory sign-in.
        self._directory_tab = -1
        from neurowatch.dialogs.oidc_panel import OidcPanel

        self.oidc = OidcPanel(cameras, self._calls.run)
        # Shown once the recorder says it offers single sign-on.
        self._oidc_tab = -1
        from neurowatch.dialogs.saml_panel import SamlPanel

        self.saml = SamlPanel(cameras, self._calls.run)
        # Shown once the recorder says it offers SAML single sign-on.
        self._saml_tab = -1
        intro = QLabel(
            "Accounts decide who may use NeuroWatch on this recorder and what they may do. "
            "They protect the app and its connection; whoever controls this computer's "
            "user account can still change NeuroWatch's files."
        )
        intro.setWordWrap(True)
        set_label_role(intro, "hint")
        layout.addWidget(intro)
        self.require = as_switch(QCheckBox("Require sign-in on this recorder"))
        self.require.setAccessibleName("Require sign-in")
        self.require.clicked.connect(self._toggle_required)
        layout.addWidget(self.require)
        self.users = QListWidget()
        self.users.setAccessibleName("Users")
        self.users.itemDoubleClicked.connect(lambda _item: self._edit())
        self.users.currentRowChanged.connect(lambda _row: self._sync())
        layout.addWidget(self.users, 1)
        row = QHBoxLayout()
        self.add = QPushButton("Add User…")
        set_button_variant(self.add, "primary")
        self.add.clicked.connect(self._add)
        self.edit = QPushButton("Edit…")
        self.edit.clicked.connect(self._edit)
        self.remove = QPushButton("Remove")
        set_button_variant(self.remove, "ghost")
        self.remove.clicked.connect(self._remove)
        self.reset_two_step = QPushButton("Reset Two-Step…")
        set_button_variant(self.reset_two_step, "ghost")
        self.reset_two_step.setToolTip(
            "Turn two-step sign-in off for this user, for example after a lost phone. "
            "They sign in with their password and can turn it on again from their own account."
        )
        self.reset_two_step.clicked.connect(self._reset_two_step)
        for button in (self.add, self.edit, self.remove, self.reset_two_step):
            row.addWidget(button)
        row.addStretch(1)
        layout.addLayout(row)
        self.status = QLabel()
        self.status.setWordWrap(True)
        layout.addWidget(self.status)
        close = QDialogButtonBox(QDialogButtonBox.StandardButton.Close)
        close.rejected.connect(self.reject)
        style_button_box(close)
        # Each page has its own main action.
        set_button_variant(close.button(QDialogButtonBox.StandardButton.Close), "secondary")
        outer.addWidget(close)
        screen = screen_of(parent)
        if screen is not None:  # room for the sign-in forms on a larger screen
            available = screen.availableGeometry()
            size = QSize(
                max(820, min(980, int(available.width() * 0.75))),
                max(560, min(760, int(available.height() * 0.75))),
            )
            resize_window(self, size.expandedTo(self.minimumSizeHint()))
        self._calls.run("accounts.get", {}, self._loaded)
        self._sync()

    def _note(self, text: str, tone: str = "muted") -> None:
        self.status.setText(text)
        set_status_tone(self.status, tone)

    def _loaded(self, result: object) -> None:
        if not isinstance(result, dict):
            self._note(f"Could not read the accounts: {result}", "error")
            return
        self._users = [u for u in result.get("users", []) if isinstance(u, dict)]
        # Directory users who signed in here (newer recorders).
        self._users += [
            {**u, "source": "directory"}
            for u in result.get("directory_users", [])
            if isinstance(u, dict)
        ]
        # Single sign-on users who signed in here (newer recorders).
        self._users += [
            {**u, "source": "oidc"} for u in result.get("oidc_users", []) if isinstance(u, dict)
        ]
        # SAML users who signed in here (newer recorders).
        self._users += [
            {**u, "source": "saml"} for u in result.get("saml_users", []) if isinstance(u, dict)
        ]
        directory = result.get("directory")
        if isinstance(directory, dict):
            if self._directory_tab < 0:
                self._directory_tab = self.menu.add_page(self.directory, "Directory (LDAP)")
            self.directory.load(directory)
        oidc = result.get("oidc")
        if isinstance(oidc, dict):
            if self._oidc_tab < 0:
                self._oidc_tab = self.menu.add_page(self.oidc, "Single sign-on (OIDC)")
            self.oidc.load(oidc)
        saml = result.get("saml")
        if isinstance(saml, dict):
            if self._saml_tab < 0:
                self._saml_tab = self.menu.add_page(self.saml, "SAML 2.0")
            self.saml.load(saml)
        self._enabled = bool(result.get("enabled"))
        self.require.setChecked(self._enabled)
        names = dict(self._cameras)
        self.users.clear()
        for user in self._users:
            self.users.addItem(user_summary(user, names))
        if not self._users:
            self._note("Add an admin first; then turn on sign-in.")
        self._sync()

    def _sync(self) -> None:
        has = 0 <= self.users.currentRow() < len(self._users)
        row = self.users.currentRow()
        # A directory or single sign-on user's role and cameras come from
        # their groups.
        self.edit.setEnabled(has and not is_external_user(self._users[row]))
        self.remove.setEnabled(has)
        self.reset_two_step.setEnabled(has and bool(self._users[row].get("two_step")))
        has_admin = any(u.get("role") == "admin" and not is_external_user(u) for u in self._users)
        self.require.setEnabled(self._enabled or has_admin)
        self.require.setToolTip("" if has_admin else "Add an admin account first")

    def _toggle_required(self, on: bool) -> None:
        if on:
            from neurowatch.dialogs.confirm import confirm_action

            if not confirm_action(
                self,
                "Require sign-in",
                "Require sign-in on this recorder?",
                confirm_text="Require Sign-In",
                informative_text="Everyone using NeuroWatch here must sign in, and accounts "
                "limit what they can do. Make sure you know an admin password.",
            ):
                self.require.setChecked(False)
                return
        self.require.setEnabled(False)

        def done(result: object) -> None:
            if isinstance(result, dict):
                self._enabled = bool(result.get("enabled"))
                if self._enabled and auth.current_session() is None:
                    self.requires_sign_in_now = True
                self._note(
                    "Sign-in is required now." if self._enabled else "Sign-in is off.", "success"
                )
            else:
                self._note(f"Not changed: {result}", "error")
            self.require.setChecked(self._enabled)
            self._sync()

        self._calls.run("accounts.set_enabled", {"enabled": on}, done)

    def _add(self) -> None:
        dialog = UserDialog(self._endpoint, self._cameras, None, self)
        if run_dialog(dialog) and dialog.saved is not None:
            self._loaded({**dialog.saved, "enabled": self._enabled})
            self._note("User added.", "success")

    def _edit(self) -> None:
        row = self.users.currentRow()
        if not 0 <= row < len(self._users) or is_external_user(self._users[row]):
            return
        dialog = UserDialog(self._endpoint, self._cameras, self._users[row], self)
        if run_dialog(dialog) and dialog.saved is not None:
            self._loaded({**dialog.saved, "enabled": self._enabled})
            self._note("User saved.", "success")

    def _remove(self) -> None:
        row = self.users.currentRow()
        if not 0 <= row < len(self._users):
            return
        from neurowatch.dialogs.confirm import confirm_action

        name = str(self._users[row].get("username"))
        if is_directory_user(self._users[row]):
            informative = (
                "They are signed out at once. They can sign in again with their directory "
                "account while their groups allow it; their two-step sign-in here is removed."
            )
        elif is_oidc_user(self._users[row]):
            informative = (
                "They are signed out at once. They can sign in again with single sign-on "
                "while their groups allow it; their two-step sign-in here is removed."
            )
        elif is_saml_user(self._users[row]):
            informative = (
                "They are signed out at once. They can sign in again with SAML single "
                "sign-on while their groups allow it; their two-step sign-in here is removed."
            )
        else:
            informative = "They are signed out at once."
        if not confirm_action(
            self,
            "Remove user",
            f"Remove {name}?",
            confirm_text="Remove User",
            destructive=True,
            informative_text=informative,
        ):
            return

        def done(result: object) -> None:
            if isinstance(result, dict):
                self._loaded({**result, "enabled": self._enabled})
                self._note(f"{name} removed.", "success")
            else:
                self._note(f"Not removed: {result}", "error")

        self._calls.run("accounts.remove_user", {"username": name}, done)

    def _reset_two_step(self) -> None:
        row = self.users.currentRow()
        if not 0 <= row < len(self._users) or not self._users[row].get("two_step"):
            return
        from neurowatch.dialogs.confirm import confirm_action

        name = str(self._users[row].get("username"))
        if not confirm_action(
            self,
            "Reset two-step sign-in",
            f"Turn two-step sign-in off for {name}?",
            confirm_text="Reset Two-Step",
            destructive=True,
            informative_text="Their authenticator app and recovery codes stop working, and "
            "they sign in with their password alone. They can turn two-step sign-in on "
            "again from their own account.",
        ):
            return

        def done(result: object) -> None:
            if isinstance(result, dict):
                self._loaded({**result, "enabled": self._enabled})
                self._note(f"Two-step sign-in is off for {name}.", "success")
            else:
                self._note(f"Not reset: {result}", "error")

        self._calls.run("accounts.reset_two_step", {"username": name}, done)

    def done(self, result: int) -> None:
        self._calls.wait()
        super().done(result)


class ChangePasswordDialog(QDialog):
    def __init__(self, endpoint: str | None, parent: QWidget | None = None) -> None:
        super().__init__(parent)
        self._calls = _Worker(endpoint)
        self.setWindowTitle("Change Password")
        self.setMinimumWidth(420)
        apply_dialog_theme(self)
        layout = install_dialog_chrome(self, "Change password")
        form = QFormLayout()
        self.current = QLineEdit()
        self.new = QLineEdit()
        self.confirm = QLineEdit()
        for edit, label in (
            (self.current, "Current"),
            (self.new, "New"),
            (self.confirm, "Repeat new"),
        ):
            edit.setEchoMode(QLineEdit.EchoMode.Password)
            edit.setAccessibleName(f"{label} password")
            form.addRow(label, edit)
        layout.addLayout(form)
        self.error = QLabel()
        self.error.setWordWrap(True)
        set_status_tone(self.error, "error")
        self.error.hide()
        layout.addWidget(self.error)
        buttons = QDialogButtonBox(
            QDialogButtonBox.StandardButton.Save | QDialogButtonBox.StandardButton.Cancel
        )
        self._save = buttons.button(QDialogButtonBox.StandardButton.Save)
        self._save.setText("Change Password")
        buttons.accepted.connect(self._submit)
        buttons.rejected.connect(self.reject)
        style_button_box(buttons)
        layout.addWidget(buttons)

    def _submit(self) -> None:
        problem = password_problem(self.new.text(), self.confirm.text(), True)
        if problem:
            self.error.setText(problem)
            self.error.show()
            return
        self._save.setEnabled(False)
        self._calls.run(
            "auth.change_password",
            {
                "token": auth.current_session() or "",
                "current": self.current.text(),
                "new": self.new.text(),
            },
            self._done,
        )

    def _done(self, result: object) -> None:
        self._save.setEnabled(True)
        if isinstance(result, dict):
            self.accept()
        else:
            self.error.setText(str(result))
            self.error.show()

    def done(self, result: int) -> None:
        self._calls.wait()
        super().done(result)
