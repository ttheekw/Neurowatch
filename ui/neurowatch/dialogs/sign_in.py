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

When the recorder has single sign-on on (OpenID Connect; ``auth.status``
says ``oidc.enabled``), the card also offers "Sign in with <provider>": the
recorder starts the sign-in (``auth.oidc_begin``), the system browser opens
the provider's page, and the card waits, asking the recorder now and then how
it went (``auth.oidc_poll``) until the browser comes back, a two-step code is
needed, or the user cancels (``auth.oidc_cancel``; also on closing the card
or choosing another way to sign in). The password never passes through this
app, and local accounts stay beside it.

SAML 2.0 single sign-on (``auth.status`` says ``saml.enabled``) works the
same way with its own button, "Sign in with <SAML provider>", and the
methods ``auth.saml_begin``, ``auth.saml_poll`` and ``auth.saml_cancel``.
"""

from __future__ import annotations

from collections.abc import Callable
from typing import Any

from PySide6.QtCore import Qt, QTimer, QUrl, Signal
from PySide6.QtGui import QDesktopServices
from PySide6.QtWidgets import QFormLayout, QLabel, QLineEdit, QPushButton, QVBoxLayout, QWidget

from neurowatch.ipc import auth
from neurowatch.service import probe
from neurowatch.theme import set_status_tone
from neurowatch.utils.threads import Worker
from neurowatch.widgets.centered_prompt import CenteredPrompt

Ask = Callable[[str, dict[str, Any]], Any]
#: Opens an address in the system browser; False when it could not.
OpenUrl = Callable[[str], bool]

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
#: Single sign-on's name when the admin gave the provider none.
SSO_DEFAULT_LABEL = "Single sign-on"
SAML_DEFAULT_LABEL = "SAML single sign-on"
SSO_WAITING_NOTE = (
    "Finish signing in to {label} in your browser. This card goes on by itself when you are done."
)
SSO_NO_BROWSER = (
    "The browser could not be opened. Open this address in a browser on this computer:\n{url}"
)
SSO_EXPIRED = "The sign-in took too long. Start it again."
#: How often the card asks the recorder how a browser sign-in is going.
SSO_POLL_MS = 1000
#: Unanswered polls in a row after which the card stops waiting.
SSO_POLL_FAILURES = 5


def directory_of(status: object) -> dict[str, Any] | None:
    """The directory sign-in an ``auth.status`` answer offers, or None when
    it is off or the recorder is older."""
    directory = status.get("directory") if isinstance(status, dict) else None
    if isinstance(directory, dict) and directory.get("enabled") is True:
        return directory
    return None


def oidc_of(status: object) -> dict[str, Any] | None:
    """The single sign-on an ``auth.status`` answer offers, or None when it
    is off or the recorder is older."""
    oidc = status.get("oidc") if isinstance(status, dict) else None
    if isinstance(oidc, dict) and oidc.get("enabled") is True:
        return oidc
    return None


def saml_of(status: object) -> dict[str, Any] | None:
    """The SAML single sign-on an ``auth.status`` answer offers, or None
    when it is off or the recorder is older."""
    saml = status.get("saml") if isinstance(status, dict) else None
    if isinstance(saml, dict) and saml.get("enabled") is True:
        return saml
    return None


def sso_button_text(oidc: dict[str, Any] | None) -> str:
    """ "Sign in with <provider>" for the card's button."""
    label = oidc.get("label") if isinstance(oidc, dict) else None
    text = label.strip()[:LABEL_MAX] if isinstance(label, str) else ""
    if not text or text.lower() == SSO_DEFAULT_LABEL.lower():
        return "Sign in with single sign-on"
    return f"Sign in with {text}"


def saml_button_text(saml: dict[str, Any] | None) -> str:
    """ "Sign in with <SAML provider>" for the card's SAML button."""
    label = saml.get("label") if isinstance(saml, dict) else None
    text = label.strip()[:LABEL_MAX] if isinstance(label, str) else ""
    return f"Sign in with {text or SAML_DEFAULT_LABEL}"


def _open_in_browser(url: str) -> bool:
    return QDesktopServices.openUrl(QUrl(url))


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
        oidc: dict[str, Any] | None = None,
        open_url: OpenUrl | None = None,
        saml: dict[str, Any] | None = None,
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
        #: Single sign-on the recorder offers (``auth.status``), or None.
        self._oidc: dict[str, Any] | None = None
        #: SAML single sign-on the recorder offers (``auth.status``), or None.
        self._saml: dict[str, Any] | None = None
        #: Which single sign-on the browser sign-in under way uses: "oidc" or
        #: "saml" (the prefix of its ``auth.*`` methods).
        self._sso_kind = "oidc"
        self._open_url = open_url or _open_in_browser
        #: The browser sign-in being waited for, if any.
        self._flow_id: str | None = None
        self._poll_worker: _Call | None = None
        self._poll_failures = 0
        self._cancel_workers: list[_Call] = []
        self._poll_timer = QTimer(self)
        self._poll_timer.setInterval(SSO_POLL_MS)
        self._poll_timer.timeout.connect(self._poll_sso)

        self.sso_button = QPushButton(sso_button_text(None))
        self.sso_button.setAccessibleName("Sign in with single sign-on in the browser")
        self.sso_button.setAutoDefault(False)
        self.sso_button.clicked.connect(lambda: self._begin_sso("oidc"))
        self.sso_button.hide()
        self.add_content(self.sso_button)
        self.saml_button = QPushButton(saml_button_text(None))
        self.saml_button.setAccessibleName("Sign in with SAML single sign-on in the browser")
        self.saml_button.setAutoDefault(False)
        self.saml_button.clicked.connect(lambda: self._begin_sso("saml"))
        self.saml_button.hide()
        self.add_content(self.saml_button)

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

        # Waiting for the browser.
        self.sso_waiting = QWidget(self)
        waiting = QVBoxLayout(self.sso_waiting)
        waiting.setContentsMargins(0, 6, 0, 0)
        self.sso_address = QLabel()
        self.sso_address.setWordWrap(True)
        self.sso_address.setTextInteractionFlags(Qt.TextInteractionFlag.TextSelectableByMouse)
        self.sso_address.hide()
        waiting.addWidget(self.sso_address)
        self.sso_cancel = QPushButton("Cancel")
        self.sso_cancel.setAccessibleName("Cancel the single sign-on")
        self.sso_cancel.setAutoDefault(False)
        self.sso_cancel.clicked.connect(lambda: self.cancel_sso())
        waiting.addWidget(self.sso_cancel)
        self.add_content(self.sso_waiting)
        self.sso_waiting.hide()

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

        if oidc is not None:
            self.set_oidc(oidc)
        if saml is not None:
            self.set_saml(saml)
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
        self.set_oidc(oidc_of(status))
        self.set_saml(saml_of(status))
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
        # Choosing another way to sign in ends a browser sign-in under way.
        self.cancel_sso()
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

    # --- single sign-on ----------------------------------------------------

    def set_oidc(self, oidc: dict[str, Any] | None) -> None:
        """Offer single sign-on (``auth.status``'s ``oidc``) or not."""
        if not (isinstance(oidc, dict) and oidc.get("enabled") is True):
            if self._sso_kind == "oidc":
                self.cancel_sso()
            self._oidc = None
            self.sso_button.hide()
            return
        self._oidc = oidc
        self.sso_button.setText(sso_button_text(oidc))
        if not self.in_code_step() and self._flow_id is None:
            self.sso_button.show()
        self.adjustSize()

    def set_saml(self, saml: dict[str, Any] | None) -> None:
        """Offer SAML single sign-on (``auth.status``'s ``saml``) or not."""
        if not (isinstance(saml, dict) and saml.get("enabled") is True):
            if self._sso_kind == "saml":
                self.cancel_sso()
            self._saml = None
            self.saml_button.hide()
            return
        self._saml = saml
        self.saml_button.setText(saml_button_text(saml))
        if not self.in_code_step() and self._flow_id is None:
            self.saml_button.show()
        self.adjustSize()

    def oidc_label(self) -> str:
        label = self._oidc.get("label") if self._oidc else None
        text = label.strip() if isinstance(label, str) else ""
        return text[:LABEL_MAX] or SSO_DEFAULT_LABEL

    def saml_label(self) -> str:
        label = self._saml.get("label") if self._saml else None
        text = label.strip() if isinstance(label, str) else ""
        return text[:LABEL_MAX] or SAML_DEFAULT_LABEL

    def sso_label(self) -> str:
        """The name of the single sign-on under way (or last started)."""
        return self.saml_label() if self._sso_kind == "saml" else self.oidc_label()

    def _offered(self, kind: str) -> dict[str, Any] | None:
        return self._saml if kind == "saml" else self._oidc

    def _show_sso_buttons(self) -> None:
        if self._oidc is not None:
            self.sso_button.show()
        if self._saml is not None:
            self.saml_button.show()

    def _hide_sso_buttons(self) -> None:
        self.sso_button.hide()
        self.saml_button.hide()

    def _restore_sso_buttons(self) -> None:
        for button in (self.sso_button, self.saml_button):
            button.setEnabled(True)
        self.sso_button.setText(sso_button_text(self._oidc))
        self.saml_button.setText(saml_button_text(self._saml))

    def waiting_for_browser(self) -> bool:
        return self._flow_id is not None

    def _begin_sso(self, kind: str = "oidc") -> None:
        if self._worker is not None or self._offered(kind) is None or self.in_code_step():
            return
        if self._flow_id is not None:
            return
        self._sso_kind = kind
        self.error.hide()
        button = self.saml_button if kind == "saml" else self.sso_button
        for each in (self.sso_button, self.saml_button):
            each.setEnabled(False)
        self.sign_in.setEnabled(False)
        button.setText("Starting…")
        self._run(f"auth.{kind}_begin", {}, self._sso_begun)

    def _sso_begun(self, result: object) -> None:
        self._worker = None
        self.sign_in.setEnabled(True)
        self._restore_sso_buttons()
        flow_id = result.get("flow_id") if isinstance(result, dict) else None
        url = result.get("authorize_url") if isinstance(result, dict) else None
        if not isinstance(flow_id, str) or not isinstance(url, str):
            self._show_error(_sentence(result))
            return
        if not url.startswith("https://"):
            # Only the provider's HTTPS page is opened.
            self._flow_id = flow_id
            self.cancel_sso()
            self._show_error("The recorder gave an address that is not HTTPS; it was not opened.")
            return
        self._flow_id = flow_id
        self._poll_failures = 0
        self._show_waiting_step(url)
        self._poll_timer.start()

    def _show_waiting_step(self, url: str) -> None:
        self.error.hide()
        self._set_texts(
            f"Signing in with {self.sso_label()}",
            SSO_WAITING_NOTE.format(label=self.sso_label()),
        )
        self.fields.hide()
        self._hide_sso_buttons()
        self.sign_in.hide()
        self.sso_waiting.show()
        if self._open_url(url):
            self.sso_address.hide()
        else:
            self.sso_address.setText(SSO_NO_BROWSER.format(url=url))
            self.sso_address.show()
        self.sso_cancel.setFocus()
        self.adjustSize()

    def _leave_waiting_step(self) -> None:
        self._poll_timer.stop()
        self._flow_id = None
        self.sso_waiting.hide()
        self.sso_address.clear()
        self.sso_address.hide()

    def _poll_sso(self) -> None:
        if self._flow_id is None or self._poll_worker is not None:
            return
        worker = _Call(self._ask, f"auth.{self._sso_kind}_poll", {"flow_id": self._flow_id})
        self._poll_worker = worker
        flow_id = self._flow_id
        worker.done.connect(lambda result: self._sso_polled(flow_id, result))
        worker.finished.connect(worker.deleteLater)
        worker.start()

    def _sso_polled(self, flow_id: str, result: object) -> None:
        self._poll_worker = None
        if flow_id != self._flow_id:
            return  # cancelled meanwhile
        status = result.get("status") if isinstance(result, dict) else None
        if status == "pending":
            self._poll_failures = 0
            return
        if status is None:
            # The recorder did not answer: try again a few times.
            self._poll_failures += 1
            if self._poll_failures < SSO_POLL_FAILURES:
                return
            self.cancel_sso()
            self._show_error(_sentence(result))
            return
        self._leave_waiting_step()
        if status == "complete" and isinstance(result, dict):
            if isinstance(result.get("token"), str):
                self._accept_session(result)
                return
            step = result.get("two_step")
            if isinstance(step, dict) and isinstance(step.get("challenge"), str):
                self._show_code_step(step["challenge"])
                return
        if status == "failed" and isinstance(result, dict):
            error = result.get("error")
            message = error if isinstance(error, str) and error else "The sign-in failed."
        elif status == "expired":
            message = SSO_EXPIRED
        elif status == "cancelled":
            message = ""
        else:
            message = "The recorder gave an answer this app does not know."
        self._show_password_step(message)

    def cancel_sso(self) -> None:
        """Stop waiting for the browser, and tell the recorder so its
        listener stops at once."""
        flow_id = self._flow_id
        if flow_id is None:
            return
        self._leave_waiting_step()
        worker = _Call(self._ask, f"auth.{self._sso_kind}_cancel", {"flow_id": flow_id})
        self._cancel_workers.append(worker)
        worker.done.connect(lambda _result: self._forget_cancel(worker))
        worker.finished.connect(worker.deleteLater)
        worker.start()
        self._show_password_step()

    def _forget_cancel(self, worker: _Call) -> None:
        if worker in self._cancel_workers:
            self._cancel_workers.remove(worker)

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
        self._hide_sso_buttons()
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
        self.sso_waiting.hide()
        self.fields.show()
        self._show_sso_buttons()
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
            self.cancel_sso()
            super()._choose(key)
            return
        if self._worker is not None or self.waiting_for_browser():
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
        # Escape while waiting for the browser cancels that sign-in only.
        if self.waiting_for_browser():
            self.cancel_sso()
            return
        # Escape (or the window's close button) in the code step goes back to
        # the password, as Back does: Quit is not offered there.
        if self.in_code_step():
            if self._worker is None:
                self._show_password_step()
            return
        super().reject()

    def done(self, result: int) -> None:
        # Closing the card ends a browser sign-in under way.
        self.cancel_sso()
        for worker in (self._worker, self._status_worker, self._poll_worker, *self._cancel_workers):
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
