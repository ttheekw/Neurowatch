"""Two-Step Sign-In: the signed-in user turns a code from an authenticator
app on or off for their own account, and makes new recovery codes.

Turning it on: the password again (``auth.two_step_begin``), then the QR
code, the secret and the ``otpauth://`` address to add the account to an
authenticator app, then a code from that app (``auth.two_step_confirm``),
which shows the recovery codes once. Nothing is on until that code is
right. The dialog keeps no copy of the secret or the codes once closed.

A single sign-on user has no password on the recorder: the dialog asks none,
and the recorder instead wants their sign-in to be recent (it says so when it
is not).

The dialog does not close while a request is under way (its answer may be
the recovery codes), nor on the recovery codes until they are marked as
stored. Should it close anyway, a late answer is dropped.
"""

from __future__ import annotations

from collections.abc import Callable
from typing import Any

from PySide6.QtCore import QByteArray, QRectF, Qt
from PySide6.QtGui import QGuiApplication, QPainter, QPixmap
from PySide6.QtSvg import QSvgRenderer
from PySide6.QtWidgets import (
    QCheckBox,
    QDialog,
    QDialogButtonBox,
    QFormLayout,
    QHBoxLayout,
    QLabel,
    QLineEdit,
    QPlainTextEdit,
    QPushButton,
    QStackedWidget,
    QVBoxLayout,
    QWidget,
)

from neurowatch.dialogs.sign_in import Ask, _ask, _Call
from neurowatch.ipc import auth
from neurowatch.theme import (
    apply_dialog_theme,
    mono_font,
    set_button_variant,
    set_label_role,
    set_status_tone,
    style_button_box,
)
from neurowatch.widgets.window_chrome import install_dialog_chrome

#: Side of the QR code on screen, in pixels.
QR_SIDE = 220

UNSUPPORTED = (
    "This recorder does not support two-step sign-in. Update NeuroWatch on the recorder "
    "to turn it on."
)
#: Requests after which the recorder may have turned two-step sign-in on or
#: off, or made new recovery codes.
CHANGING = frozenset(
    {"auth.two_step_confirm", "auth.two_step_recovery_codes", "auth.two_step_disable"}
)
#: JSON-RPC's code for a method the recorder does not have (an older one).
METHOD_NOT_FOUND = -32601

STORE_NOTE = (
    "Store these codes now, somewhere other than your phone. Each works once, in place of a "
    "code from your app, and they are not shown again."
)


def qr_pixmap(svg: str, side: int = QR_SIDE) -> QPixmap:
    """The recorder's QR code, black on white whatever the theme, so phones read it."""
    pixmap = QPixmap(side, side)
    pixmap.fill(Qt.GlobalColor.white)
    renderer = QSvgRenderer(QByteArray(svg.encode()))
    if renderer.isValid():
        painter = QPainter(pixmap)
        renderer.render(painter, QRectF(0, 0, side, side))
        painter.end()
    return pixmap


def grouped(secret: str) -> str:
    """``ABCDEFGH…`` as ``ABCD EFGH …``, easier to type into an app."""
    return " ".join(secret[i : i + 4] for i in range(0, len(secret), 4))


def _plain(text: str = "") -> QLabel:
    label = QLabel(text)
    label.setTextFormat(Qt.TextFormat.PlainText)
    label.setWordWrap(True)
    return label


def _copy(text: str) -> None:
    clipboard = QGuiApplication.clipboard()
    if clipboard is not None:
        clipboard.setText(text)


class RecoveryCodesView(QWidget):
    """The recovery codes, once: a list to copy, a note, and a tick box that
    must be ticked before ``done`` is enabled."""

    def __init__(self, done: QPushButton, parent: QWidget | None = None) -> None:
        super().__init__(parent)
        self._done = done
        layout = QVBoxLayout(self)
        layout.setContentsMargins(0, 0, 0, 0)
        note = _plain(STORE_NOTE)
        layout.addWidget(note)
        self.codes = QPlainTextEdit()
        self.codes.setReadOnly(True)
        self.codes.setFont(mono_font(11))
        self.codes.setAccessibleName("Recovery codes")
        self.codes.setFixedHeight(200)
        layout.addWidget(self.codes)
        row = QHBoxLayout()
        self.copy_all = QPushButton("Copy All")
        self.copy_all.clicked.connect(lambda: _copy(self.codes.toPlainText()))
        row.addWidget(self.copy_all)
        row.addStretch(1)
        layout.addLayout(row)
        self.stored = QCheckBox("I have stored these codes")
        self.stored.toggled.connect(self._done.setEnabled)
        layout.addWidget(self.stored)

    def show_codes(self, codes: list[str]) -> None:
        self.codes.setPlainText("\n".join(codes))
        self.stored.setChecked(False)
        self._done.setEnabled(False)

    def clear(self) -> None:
        self.codes.clear()
        self.stored.setChecked(False)


class TwoStepDialog(QDialog):
    """Pages: off, scan (turning on), codes, on, new codes, turn off."""

    def __init__(
        self,
        endpoint: str | None = None,
        parent: QWidget | None = None,
        ask: Ask | None = None,
    ) -> None:
        super().__init__(parent)
        self._ask = ask or _ask(endpoint)
        #: Requests under way, with their method.
        self._running: dict[_Call, str] = {}
        self._closed = False
        #: Two-step sign-in was (or may have been) turned on or off here.
        self.changed = False
        #: The secret and address being set up (shown on the scan page only).
        self._secret = ""
        self._uri = ""
        user = auth.current_user() or {}
        self._username = str(user.get("username", ""))
        self._codes_left = user.get("recovery_codes_left")
        #: Single sign-on: no password here to give.
        self._no_password = user.get("source") in ("oidc", "saml")
        self.setWindowTitle("Two-Step Sign-In")
        self.setMinimumWidth(520)
        apply_dialog_theme(self)
        layout = install_dialog_chrome(self, "Two-step sign-in")
        layout.setSpacing(10)
        self.pages = QStackedWidget()
        layout.addWidget(self.pages)
        self.error = _plain()
        set_status_tone(self.error, "error")
        self.error.hide()
        layout.addWidget(self.error)
        close = QDialogButtonBox(QDialogButtonBox.StandardButton.Close)
        close.rejected.connect(self.reject)
        style_button_box(close)
        layout.addWidget(close)
        self.close_button = close.button(QDialogButtonBox.StandardButton.Close)

        self.off_page = self._build_off()
        self.scan_page = self._build_scan()
        self.codes_page = self._build_codes()
        self.on_page = self._build_on()
        self.renew_page = self._build_renew()
        self.disable_page = self._build_disable()
        for page in (
            self.off_page,
            self.scan_page,
            self.codes_page,
            self.on_page,
            self.renew_page,
            self.disable_page,
        ):
            self.pages.addWidget(page)
        self.recovery.stored.toggled.connect(lambda _stored: self._update_close())
        self._show(self.on_page if user.get("two_step") else self.off_page)
        if "two_step" not in user:
            # An older recorder: its user record says nothing of two-step sign-in.
            self._unsupported()

    # --- pages -------------------------------------------------------------

    def _build_off(self) -> QWidget:
        page = QWidget()
        box = QVBoxLayout(page)
        box.setContentsMargins(0, 0, 0, 0)
        box.addWidget(
            _plain(
                "Two-step sign-in asks for a code from an authenticator app on your phone "
                "each time you sign in, after your password. Someone who learns your "
                "password still cannot sign in without your phone."
            )
        )
        hint = _plain(
            "Use an authenticator app that supports time-based codes (TOTP). Keep the "
            "recorder's clock right: codes change every 30 seconds."
        )
        set_label_role(hint, "hint")
        box.addWidget(hint)
        form = QFormLayout()
        self.begin_password = QLineEdit()
        self.begin_password.setEchoMode(QLineEdit.EchoMode.Password)
        self.begin_password.setAccessibleName("Your password")
        self.begin_password.returnPressed.connect(self._begin)
        form.addRow("Your password", self.begin_password)
        form.setRowVisible(self.begin_password, not self._no_password)
        box.addLayout(form)
        row = QHBoxLayout()
        row.addStretch(1)
        self.turn_on = QPushButton("Turn On…")
        set_button_variant(self.turn_on, "primary")
        self.turn_on.clicked.connect(self._begin)
        row.addWidget(self.turn_on)
        box.addLayout(row)
        box.addStretch(1)
        return page

    def _build_scan(self) -> QWidget:
        page = QWidget()
        box = QVBoxLayout(page)
        box.setContentsMargins(0, 0, 0, 0)
        box.addWidget(
            _plain(
                "Scan this code with your authenticator app, or type the key into it. "
                "Then enter the 6-digit code the app shows."
            )
        )
        self.qr = QLabel()
        self.qr.setAccessibleName("QR code for your authenticator app")
        self.qr.setFixedSize(QR_SIDE, QR_SIDE)
        box.addWidget(self.qr, alignment=Qt.AlignmentFlag.AlignHCenter)
        grid = QFormLayout()
        self.secret = _plain()
        self.secret.setFont(mono_font(11))
        self.secret.setTextInteractionFlags(Qt.TextInteractionFlag.TextSelectableByMouse)
        self.secret.setAccessibleName("Key")
        self.copy_secret = QPushButton("Copy")
        self.copy_secret.setAccessibleName("Copy key")
        self.copy_secret.clicked.connect(lambda: _copy(self._secret))
        grid.addRow("Key", self._with_button(self.secret, self.copy_secret))
        self.uri = _plain()
        self.uri.setTextInteractionFlags(Qt.TextInteractionFlag.TextSelectableByMouse)
        self.uri.setAccessibleName("Address")
        set_label_role(self.uri, "hint")
        self.copy_uri = QPushButton("Copy")
        self.copy_uri.setAccessibleName("Copy address")
        self.copy_uri.clicked.connect(lambda: _copy(self._uri))
        grid.addRow("Address", self._with_button(self.uri, self.copy_uri))
        self.confirm_code = QLineEdit()
        self.confirm_code.setAccessibleName("Code from your authenticator app")
        self.confirm_code.setMaxLength(12)
        self.confirm_code.setPlaceholderText("123456")
        self.confirm_code.returnPressed.connect(self._confirm)
        grid.addRow("Code", self.confirm_code)
        box.addLayout(grid)
        row = QHBoxLayout()
        row.addStretch(1)
        self.confirm = QPushButton("Confirm")
        set_button_variant(self.confirm, "primary")
        self.confirm.clicked.connect(self._confirm)
        row.addWidget(self.confirm)
        box.addLayout(row)
        return page

    def _build_codes(self) -> QWidget:
        page = QWidget()
        box = QVBoxLayout(page)
        box.setContentsMargins(0, 0, 0, 0)
        self.codes_title = _plain()
        set_label_role(self.codes_title, "sectionLabel")
        box.addWidget(self.codes_title)
        self.codes_done = QPushButton("Done")
        set_button_variant(self.codes_done, "primary")
        self.codes_done.clicked.connect(self._codes_stored)
        self.recovery = RecoveryCodesView(self.codes_done)
        box.addWidget(self.recovery)
        row = QHBoxLayout()
        row.addStretch(1)
        row.addWidget(self.codes_done)
        box.addLayout(row)
        return page

    def _build_on(self) -> QWidget:
        page = QWidget()
        box = QVBoxLayout(page)
        box.setContentsMargins(0, 0, 0, 0)
        self.on_text = _plain()
        box.addWidget(self.on_text)
        row = QHBoxLayout()
        self.new_codes = QPushButton("New Recovery Codes…")
        self.new_codes.clicked.connect(lambda: self._show(self.renew_page))
        self.turn_off = QPushButton("Turn Off…")
        set_button_variant(self.turn_off, "ghost")
        self.turn_off.clicked.connect(lambda: self._show(self.disable_page))
        row.addWidget(self.new_codes)
        row.addWidget(self.turn_off)
        row.addStretch(1)
        box.addLayout(row)
        box.addStretch(1)
        return page

    def _build_renew(self) -> QWidget:
        page = QWidget()
        box = QVBoxLayout(page)
        box.setContentsMargins(0, 0, 0, 0)
        box.addWidget(
            _plain(
                "Enter the current code from your authenticator app. Your old recovery "
                "codes stop working."
            )
        )
        form = QFormLayout()
        self.renew_code = QLineEdit()
        self.renew_code.setAccessibleName("Code from your authenticator app")
        self.renew_code.setMaxLength(12)
        self.renew_code.returnPressed.connect(self._renew)
        form.addRow("Code", self.renew_code)
        box.addLayout(form)
        row = QHBoxLayout()
        row.addStretch(1)
        back = QPushButton("Back")
        back.clicked.connect(lambda: self._show(self.on_page))
        self.renew = QPushButton("Make New Codes")
        set_button_variant(self.renew, "primary")
        self.renew.clicked.connect(self._renew)
        row.addWidget(back)
        row.addWidget(self.renew)
        box.addLayout(row)
        box.addStretch(1)
        return page

    def _build_disable(self) -> QWidget:
        page = QWidget()
        box = QVBoxLayout(page)
        box.setContentsMargins(0, 0, 0, 0)
        box.addWidget(
            _plain(
                "Turn two-step sign-in off for your account. You will sign in with your "
                "password alone."
            )
        )
        form = QFormLayout()
        self.disable_password = QLineEdit()
        self.disable_password.setEchoMode(QLineEdit.EchoMode.Password)
        self.disable_password.setAccessibleName("Your password")
        self.disable_code = QLineEdit()
        self.disable_code.setAccessibleName("Code from your authenticator app, or a recovery code")
        self.disable_code.setMaxLength(32)
        self.disable_code.returnPressed.connect(self._disable)
        form.addRow("Your password", self.disable_password)
        form.setRowVisible(self.disable_password, not self._no_password)
        form.addRow("Code or recovery code", self.disable_code)
        box.addLayout(form)
        row = QHBoxLayout()
        row.addStretch(1)
        back = QPushButton("Back")
        back.clicked.connect(lambda: self._show(self.on_page))
        self.disable = QPushButton("Turn Off")
        set_button_variant(self.disable, "danger")
        self.disable.clicked.connect(self._disable)
        row.addWidget(back)
        row.addWidget(self.disable)
        box.addLayout(row)
        box.addStretch(1)
        return page

    @staticmethod
    def _with_button(label: QLabel, button: QPushButton) -> QWidget:
        holder = QWidget()
        row = QHBoxLayout(holder)
        row.setContentsMargins(0, 0, 0, 0)
        row.addWidget(label, 1)
        row.addWidget(button)
        return holder

    # --- flow --------------------------------------------------------------

    def _show(self, page: QWidget) -> None:
        self.error.hide()
        if page is self.on_page:
            left = self._codes_left
            count = (
                f" You have {left} recovery code{'s' if left != 1 else ''} left."
                if isinstance(left, int)
                else ""
            )
            self.on_text.setText(
                f"Two-step sign-in is on for {self._username}. Each sign-in asks for a code "
                f"from your authenticator app or a recovery code.{count}"
            )
        self.pages.setCurrentWidget(page)
        self._update_close()

    def can_close(self) -> bool:
        """Not while a request is under way, nor on the recovery codes until
        "I have stored these codes" is ticked."""
        on_codes = self.pages.currentWidget() is self.codes_page
        return not self._running and not (on_codes and not self.recovery.stored.isChecked())

    def _update_close(self) -> None:
        self.close_button.setEnabled(self.can_close())
        # The recovery codes have Done: a second button under it says nothing.
        self.close_button.setVisible(self.pages.currentWidget() is not self.codes_page)

    def _unsupported(self) -> None:
        self.begin_password.setEnabled(False)
        self.turn_on.setEnabled(False)
        self._fail(UNSUPPORTED)

    def _fail(self, text: str) -> None:
        self.error.setText(text[:1].upper() + text[1:])
        self.error.show()

    def _call(self, method: str, params: dict[str, Any], done: Callable[[object], None]) -> None:
        call = _Call(self._ask, method, {"token": auth.current_session() or "", **params})
        self._running[call] = method
        # An answer after the dialog closed would put a secret back into it.
        call.done.connect(lambda result: None if self._closed else done(result))
        call.finished.connect(lambda: self._finished(call))
        call.finished.connect(call.deleteLater)
        self._update_close()
        call.start()

    def _finished(self, call: _Call) -> None:
        self._running.pop(call, None)
        self._update_close()

    def _begin(self) -> None:
        if self._no_password:
            self.turn_on.setEnabled(False)
            self._call("auth.two_step_begin", {}, self._begun)
            return
        if not self.begin_password.text():
            self._fail("Enter your password.")
            return
        self.turn_on.setEnabled(False)
        self._call("auth.two_step_begin", {"password": self.begin_password.text()}, self._begun)

    def _begun(self, result: object) -> None:
        self.turn_on.setEnabled(True)
        self.begin_password.clear()
        if getattr(result, "code", None) == METHOD_NOT_FOUND:
            self._unsupported()
            return
        if not isinstance(result, dict) or not isinstance(result.get("secret"), str):
            self._fail(str(result))
            return
        self._secret = str(result["secret"])
        self._uri = str(result.get("uri", ""))
        self.secret.setText(grouped(self._secret))
        self.uri.setText(self._uri)
        self.qr.setPixmap(qr_pixmap(str(result.get("qr_svg", ""))))
        self.confirm_code.clear()
        self._show(self.scan_page)
        self.confirm_code.setFocus()

    def _confirm(self) -> None:
        if not self.confirm_code.text().strip():
            self._fail("Enter the code your authenticator app shows.")
            return
        self.confirm.setEnabled(False)
        self._call(
            "auth.two_step_confirm", {"code": self.confirm_code.text().strip()}, self._confirmed
        )

    def _confirmed(self, result: object) -> None:
        self.confirm.setEnabled(True)
        self.confirm_code.clear()
        codes = result.get("recovery_codes") if isinstance(result, dict) else None
        if not isinstance(codes, list):
            if "start again" in str(result):
                # The setup expired on the recorder: begin again from the password.
                self._forget_secret()
                self._show(self.off_page)
            self._fail(str(result))
            return
        self._forget_secret()
        self.changed = True
        self._codes_left = len(codes)
        self.codes_title.setText("Two-step sign-in is on. Your recovery codes:")
        self.recovery.show_codes([str(c) for c in codes])
        self._show(self.codes_page)

    def _renew(self) -> None:
        if not self.renew_code.text().strip():
            self._fail("Enter the code your authenticator app shows.")
            return
        self.renew.setEnabled(False)
        self._call(
            "auth.two_step_recovery_codes", {"code": self.renew_code.text().strip()}, self._renewed
        )

    def _renewed(self, result: object) -> None:
        self.renew.setEnabled(True)
        self.renew_code.clear()
        codes = result.get("recovery_codes") if isinstance(result, dict) else None
        if not isinstance(codes, list):
            self._fail(str(result))
            return
        self.changed = True
        self._codes_left = len(codes)
        self.codes_title.setText("New recovery codes. The old ones no longer work:")
        self.recovery.show_codes([str(c) for c in codes])
        self._show(self.codes_page)

    def _codes_stored(self) -> None:
        self.recovery.clear()
        self._show(self.on_page)

    def _disable(self) -> None:
        code = self.disable_code.text().strip()
        if self._no_password:
            if not code:
                self._fail("Enter a code from your app or a recovery code.")
                return
            params = {"code": code}
        else:
            if not self.disable_password.text() or not code:
                self._fail("Enter your password and a code from your app or a recovery code.")
                return
            params = {"password": self.disable_password.text(), "code": code}
        self.disable.setEnabled(False)
        self._call("auth.two_step_disable", params, self._disabled)

    def _disabled(self, result: object) -> None:
        self.disable.setEnabled(True)
        self.disable_password.clear()
        self.disable_code.clear()
        if not isinstance(result, dict):
            self._fail(str(result))
            return
        self.changed = True
        self._codes_left = None
        self._show(self.off_page)

    def _forget_secret(self) -> None:
        self._secret = ""
        self._uri = ""
        self.secret.clear()
        self.uri.clear()
        self.qr.clear()

    def reject(self) -> None:
        # Escape, the Close button and the window's own close button.
        if self.can_close():
            super().reject()

    def done(self, result: int) -> None:
        self._closed = True
        for call, method in list(self._running.items()):
            call.wait(10_000)
            # Its answer is dropped, but the recorder may have changed the
            # account: the app reads its user again.
            if method in CHANGING:
                self.changed = True
        # Nothing of the secret or the codes outlives the dialog.
        self._forget_secret()
        self.recovery.clear()
        for field in (
            self.begin_password,
            self.confirm_code,
            self.renew_code,
            self.disable_password,
            self.disable_code,
        ):
            field.clear()
        super().done(result)
