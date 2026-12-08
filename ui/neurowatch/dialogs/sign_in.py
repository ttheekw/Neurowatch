"""Sign in to a recorder that requires it (local accounts, ``auth.login``).

Shown before the main window when ``auth.status`` says sign-in is on. The
password check runs on the recorder (deliberately slow), so it is asked on a
worker thread. A successful sign-in sets this app's session
(``ipc.auth.set_session``): every request carries it from then on.

An account with two-step sign-in answers a right password with a challenge
instead of a session; the prompt then asks for a code from the user's
authenticator app, or a recovery code, in the same card
(``auth.login_code``).
"""

from __future__ import annotations

from collections.abc import Callable
from typing import Any

from PySide6.QtCore import Signal
from PySide6.QtWidgets import QFormLayout, QLabel, QLineEdit, QWidget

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

    def __init__(self, endpoint: str | None = None, ask: Ask | None = None, note: str = "") -> None:
        super().__init__("Sign in", "Sign in to NeuroWatch", note or PASSWORD_NOTE)
        self._note = note or PASSWORD_NOTE
        self._ask = ask or _ask(endpoint)
        self._worker: _Call | None = None
        self._challenge: str | None = None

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
        self.sign_in.setText("Signing in…")
        self._run(
            "auth.login",
            {
                "username": self.username.text().strip(),
                "password": self.password.text(),
                "two_step": True,
            },
            self._password_checked,
        )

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
        if self._worker is not None and self._worker.isRunning():
            self._worker.wait(10_000)
        self._challenge = None
        self.code.clear()
        self.password.clear()
        super().done(result)


def sign_out(endpoint: str | None = None) -> None:
    token = auth.current_session()
    if token:
        probe.request("auth.logout", {"token": token}, endpoint=endpoint)
    auth.set_session(None)
