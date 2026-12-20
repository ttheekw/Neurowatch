"""Sign in to a recorder that requires it (local accounts, ``auth.login``).

Shown before the main window when ``auth.status`` says sign-in is on. The
password check runs on the recorder (deliberately slow), so it is asked on a
worker thread. A successful sign-in sets this app's session
(``ipc.auth.set_session``): every request carries it from then on.

An account with two-step sign-in answers a right password with a challenge
instead of a session; the prompt then asks for a code from the user's
authenticator app, or a recovery code, in the same card
(``auth.login_code``).

When the recorder has directory sign-in on (LDAP or Active Directory; its
``auth.status`` says ``directory.enabled``), the card signs in with a
directory account by default and offers "Use a local account" beside it:
local accounts always work, also when the directory cannot be reached. With
directory sign-in off the card is unchanged.
"""

from __future__ import annotations

from collections.abc import Callable
from typing import Any

from PySide6.QtCore import Signal
from PySide6.QtWidgets import QFormLayout, QLabel, QLineEdit, QPushButton, QWidget

from neurowatch.ipc import auth
from neurowatch.service import probe
from neurowatch.theme import set_status_tone
from neurowatch.utils.threads import Worker
from neurowatch.widgets.centered_prompt import CenteredPrompt

Ask = Callable[[str, dict[str, Any]], Any]

PASSWORD_NOTE = "This recorder asks who is using it. Your account decides what you can do."
CODE_NOTE = (
    "Your account uses two-step sign-in. Enter the 6-digit code your authenticator app "
    "shows for NeuroWatch, or one of your recovery codes."
)
#: Recovery codes left at or below which the app suggests making new ones.
FEW_RECOVERY_CODES = 2
#: Shown in directory mode; ``{label}`` is the directory's name on this recorder.
DIRECTORY_NOTE = "Sign in with your {label} account, as you do on your organization's computers."
USE_LOCAL = "Use a local account"
USE_DIRECTORY = "Use a directory account"
#: The longest local user name, and the longest directory name typed
#: (for example a user principal name, name@example.com).
LOCAL_NAME_MAX = 32
DIRECTORY_NAME_MAX = 256
#: The longest directory name shown on the card.
LABEL_MAX = 64


def directory_of(status: object) -> dict[str, Any] | None:
    """The directory sign-in an ``auth.status`` answer offers, or None when
    it is off or the recorder is older."""
    directory = status.get("directory") if isinstance(status, dict) else None
    if isinstance(directory, dict) and directory.get("enabled") is True:
        return directory
    return None


def _ask(endpoint: str | None) -> Ask:
    def ask(method: str, params: dict[str, Any]) -> Any:
        # The probe answers None for errors too; ask the client for the reason.
        from neurowatch.ipc.sync_client import SyncIpcClient

        try:
            return SyncIpcClient(endpoint=endpoint).call(method, params)
        except Exception as exc:
            return exc

    return ask


def sign_in_required(endpoint: str | None = None) -> bool:
    """Whether the recorder requires sign-in and this app has no session."""
    status = probe.request("auth.status", {"token": auth.current_session()}, endpoint=endpoint)
    return isinstance(status, dict) and bool(status.get("enabled")) and status.get("user") is None


def refresh_user(endpoint: str | None = None) -> None:
    """Read this app's user again (``auth.status``), e.g. after two-step
    sign-in was turned on or off."""
    token = auth.current_session()
    if not token:
        return
    status = probe.request("auth.status", {"token": token}, endpoint=endpoint)
    user = status.get("user") if isinstance(status, dict) else None
    if isinstance(user, dict):
        auth.set_session(token, user)


def recovery_codes_note() -> str | None:
    """A reminder when the signed-in user has few recovery codes left."""
    user = auth.current_user()
    if not user or not user.get("two_step"):
        return None
    left = user.get("recovery_codes_left")
    if not isinstance(left, int) or left > FEW_RECOVERY_CODES:
        return None
    count = (
        "no recovery codes" if left == 0 else f"{left} recovery code" + ("s" if left > 1 else "")
    )
    return (
        f"You have {count} left. Make a new set from ≡ → Two-Step Sign-In… so you can "
        "still sign in if you lose your phone."
    )


def _restarts(result: object) -> bool:
    """Whether a failed code means signing in again from the password."""
    data = getattr(result, "data", None)
    return isinstance(data, dict) and bool(data.get("restart"))


def _sentence(result: object) -> str:
    message = str(result) if isinstance(result, Exception) else "The recorder did not answer."
    return message[:1].upper() + message[1:]


class _Call(Worker):
    done = Signal(object)

    def __init__(self, ask: Ask, method: str, params: dict[str, Any]) -> None:
        super().__init__()
        self._ask, self._method, self._params = ask, method, params

    def run(self) -> None:
        self.done.emit(self._ask(self._method, self._params))


class SignInPrompt(CenteredPrompt):
    """User name and password, then a code for two-step accounts;
    ``choose()`` returns "sign_in" once signed in."""

    def __init__(
        self,
        endpoint: str | None = None,
        ask: Ask | None = None,
        note: str = "",
        directory: dict[str, Any] | None = None,
    ) -> None:
        super().__init__("Sign in", "Sign in to NeuroWatch", note or PASSWORD_NOTE)
        self._given_note = note
        self._note = note or PASSWORD_NOTE
        self._ask = ask or _ask(endpoint)
        self._worker: _Call | None = None
        self._status_worker: _Call | None = None
        self._challenge: str | None = None
        #: Directory sign-in the recorder offers (``auth.status``), or None.
        self._directory: dict[str, Any] | None = None
        #: "directory" or "local" while directory sign-in is offered.
        self._source = "local"

        self.fields = QWidget(self)
        form = QFormLayout(self.fields)
        form.setContentsMargins(0, 6, 0, 0)
        self.username = QLineEdit()
        self.username.setAccessibleName("User name")
        self.username.setMaxLength(32)
        self.password = QLineEdit()
        self.password.setAccessibleName("Password")
        self.password.setEchoMode(QLineEdit.EchoMode.Password)
        self.password.returnPressed.connect(lambda: self._choose("sign_in"))
        self.username.returnPressed.connect(self.password.setFocus)
        form.addRow("User name", self.username)
        form.addRow("Password", self.password)
        self.source_toggle = QPushButton(USE_LOCAL)
        self.source_toggle.setFlat(True)
        self.source_toggle.setAutoDefault(False)
        self.source_toggle.clicked.connect(self._toggle_source)
        self.source_toggle.hide()
        form.addRow(self.source_toggle)
        self.add_content(self.fields)

        self.code_fields = QWidget(self)
        code_form = QFormLayout(self.code_fields)
        code_form.setContentsMargins(0, 6, 0, 0)
        self.code = QLineEdit()
        self.code.setAccessibleName("Code from your authenticator app, or a recovery code")
        self.code.setMaxLength(32)
        self.code.setPlaceholderText("123456 or a recovery code")
        self.code.returnPressed.connect(lambda: self._choose("verify"))
        code_label = QLabel("Code from your authenticator app, or a recovery code")
        code_label.setWordWrap(True)
        code_form.addRow(code_label)
        code_form.addRow(self.code)
        self.add_content(self.code_fields)
        self.code_fields.hide()

        self.error = QLabel()
        self.error.setWordWrap(True)
        set_status_tone(self.error, "error")
        self.error.hide()
        self.add_content(self.error)

        self.add_button("quit", "Quit")
        self.back = self.add_button("back", "Back")
        self.sign_in = self.add_button("sign_in", "Sign In", "primary")
        self.verify = self.add_button("verify", "Verify", "primary")
        self.back.hide()
        self.verify.hide()
        self.sign_in.setDefault(True)
        self.username.setFocus()

        if directory is not None:
            self.set_directory(directory)
        elif ask is None:
            # Off the UI thread: a recorder that is slow to answer does not
            # hold the card up (local sign-in works meanwhile).
            worker = _Call(self._ask, "auth.status", {})
            self._status_worker = worker
            worker.done.connect(self._status_read)
            worker.finished.connect(worker.deleteLater)
            worker.start()

    # --- directory sign-in -------------------------------------------------

    def _status_read(self, status: object) -> None:
        self._status_worker = None
        self.set_directory(directory_of(status))

    def set_directory(self, directory: dict[str, Any] | None) -> None:
        """Offer directory sign-in (``auth.status``'s ``directory``) or not."""
        if not (isinstance(directory, dict) and directory.get("enabled") is True):
            self._directory = None
            self.source_toggle.hide()
            self._use_source("local")
            return
        self._directory = directory
        self.source_toggle.show()
        self._use_source("directory")

    def directory_label(self) -> str:
        label = self._directory.get("label") if self._directory else None
        text = label.strip() if isinstance(label, str) else ""
        return text[:LABEL_MAX] or "directory"

    def source(self) -> str | None:
        """``auth_source`` for ``auth.login``; None when the recorder offers
        local accounts only (older recorders do not know the parameter)."""
        return self._source if self._directory is not None else None

    def _toggle_source(self) -> None:
        if self._worker is not None or self.in_code_step():
            return
        self._use_source("local" if self._source == "directory" else "directory")
        self.error.hide()
        self.username.setFocus()

    def _use_source(self, source: str) -> None:
        self._source = source if self._directory is not None else "local"
        if self._source == "directory":
            self.username.setMaxLength(DIRECTORY_NAME_MAX)
            self.username.setPlaceholderText("name or name@example.com")
            self.username.setAccessibleName(f"{self.directory_label()} user name")
            self.source_toggle.setText(USE_LOCAL)
            self._note = self._given_note or DIRECTORY_NOTE.format(label=self.directory_label())
        else:
            if len(self.username.text()) > LOCAL_NAME_MAX:
                self.username.clear()
            self.username.setMaxLength(LOCAL_NAME_MAX)
            self.username.setPlaceholderText("")
            self.username.setAccessibleName("User name")
            self.source_toggle.setText(USE_DIRECTORY)
            self._note = self._given_note or PASSWORD_NOTE
        if not self.in_code_step():
            self._set_texts("Sign in to NeuroWatch", self._note)
            self.adjustSize()

    # --- steps -------------------------------------------------------------

    def _set_texts(self, text: str, detail: str) -> None:
        # The prompt's labels have fixed heights for their text: measure again.
        for label, value in ((self.text_label, text), (self.detail_label, detail)):
            label.setText(value)
            label.setFixedHeight(
                max(label.heightForWidth(label.width()), label.sizeHint().height())
            )

    def in_code_step(self) -> bool:
        return self._challenge is not None

    def _show_code_step(self, challenge: str) -> None:
        self._challenge = challenge
        self.password.clear()
        self.code.clear()
        self.error.hide()
        self._set_texts("Two-step sign-in", CODE_NOTE)
        self.fields.hide()
        self.code_fields.show()
        self.button("quit").hide()
        self.sign_in.hide()
        self.back.show()
        self.verify.show()
        self.sign_in.setDefault(False)
        self.verify.setDefault(True)
        self.code.setFocus()
        self.adjustSize()

    def _show_password_step(self, error: str = "") -> None:
        self._challenge = None
        self.code.clear()
        self.password.clear()
        self._set_texts("Sign in to NeuroWatch", self._note)
        self.code_fields.hide()
        self.fields.show()
        self.back.hide()
        self.verify.hide()
        self.button("quit").show()
        self.sign_in.show()
        self.verify.setDefault(False)
        self.sign_in.setDefault(True)
        if error:
            self._show_error(error)
        else:
            self.error.hide()
        self.password.setFocus()
        self.adjustSize()

    # --- actions -----------------------------------------------------------

    def _choose(self, key: str) -> None:
        if key not in ("sign_in", "verify", "back"):
            super()._choose(key)
            return
        if self._worker is not None:
            return
        if key == "back":
            self._show_password_step()
        elif key == "sign_in" and not self.in_code_step():
            self._ask_password()
        elif key == "verify" and self.in_code_step():
            self._ask_code()

    def _run(self, method: str, params: dict[str, Any], done: Callable[[object], None]) -> None:
        worker = _Call(self._ask, method, params)
        self._worker = worker
        worker.done.connect(done)
        worker.finished.connect(worker.deleteLater)
        worker.start()

    def _ask_password(self) -> None:
        if not self.username.text().strip() or not self.password.text():
            self._show_error("Enter your user name and password.")
            return
        self.sign_in.setEnabled(False)
        self.source_toggle.setEnabled(False)
        self.sign_in.setText("Signing in…")
        params: dict[str, Any] = {
            "username": self.username.text().strip(),
            "password": self.password.text(),
            "two_step": True,
        }
        source = self.source()
        if source is not None:
            params["auth_source"] = source
        self._run("auth.login", params, self._password_checked)

    def _ask_code(self) -> None:
        code = self.code.text().strip()
        if not code:
            self._show_error("Enter the code from your authenticator app or a recovery code.")
            return
        self.verify.setEnabled(False)
        self.back.setEnabled(False)
        self.verify.setText("Checking…")
        self._run(
            "auth.login_code",
            {"challenge": self._challenge or "", "code": code},
            self._code_checked,
        )

    def _show_error(self, text: str) -> None:
        self.error.setText(text)
        self.error.show()
        self.adjustSize()

    def _accept_session(self, result: dict[str, Any]) -> None:
        self._challenge = None
        self.code.clear()
        auth.set_session(
            result["token"],
            result.get("user") if isinstance(result.get("user"), dict) else None,
        )
        super()._choose("sign_in")

    def _password_checked(self, result: object) -> None:
        self._worker = None
        self.sign_in.setEnabled(True)
        self.source_toggle.setEnabled(True)
        self.sign_in.setText("Sign In")
        if isinstance(result, dict) and isinstance(result.get("token"), str):
            self._accept_session(result)
            return
        step = result.get("two_step") if isinstance(result, dict) else None
        if isinstance(step, dict) and isinstance(step.get("challenge"), str):
            self._show_code_step(step["challenge"])
            return
        self.password.clear()
        self.password.setFocus()
        self._show_error(_sentence(result))

    def _code_checked(self, result: object) -> None:
        self._worker = None
        self.verify.setEnabled(True)
        self.back.setEnabled(True)
        self.verify.setText("Verify")
        if isinstance(result, dict) and isinstance(result.get("token"), str):
            self._accept_session(result)
            return
        if _restarts(result):
            self._show_password_step(_sentence(result))
            return
        self.code.clear()
        self.code.setFocus()
        self._show_error(_sentence(result))

    def reject(self) -> None:
        # Escape (or the window's close button) in the code step goes back to
        # the password, as Back does: Quit is not offered there.
        if self.in_code_step():
            if self._worker is None:
                self._show_password_step()
            return
        super().reject()

    def done(self, result: int) -> None:
        for worker in (self._worker, self._status_worker):
            if worker is not None and worker.isRunning():
                worker.wait(10_000)
        self._challenge = None
        self.code.clear()
        self.password.clear()
        super().done(result)


def sign_out(endpoint: str | None = None) -> None:
    token = auth.current_session()
    if token:
        probe.request("auth.logout", {"token": token}, endpoint=endpoint)
    auth.set_session(None)
