"""Two-Step Sign-In (``dialogs/two_step_dialog.py``) against a fake recorder."""

from __future__ import annotations

import pytest

SECRET = "JBSWY3DPEHPK3PXPJBSWY3DPEHPK3PXP"
URI = (
    f"otpauth://totp/NeuroWatch:ann?secret={SECRET}&issuer=NeuroWatch"
    "&algorithm=SHA1&digits=6&period=30"
)
QR = (
    '<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 2 2">'
    '<rect width="1" height="1" fill="#000000"/></svg>'
)
CODES = [f"AAAA-BBBB-CCCC-DDD{n}" for n in "234567ABCD"]


@pytest.fixture(autouse=True)
def _signed_in():
    from neurowatch.ipc import auth

    auth.set_session("tok", {"username": "ann", "role": "viewer", "cameras": [], "two_step": False})
    yield
    auth.set_session(None)


def _recorder(calls: list):
    from neurowatch.ipc.sync_client import IpcError

    def ask(method, params):
        calls.append((method, dict(params)))
        assert params["token"] == "tok", "each call names this app's session"
        if method == "auth.two_step_begin":
            if params["password"] != "password-1":
                return IpcError(-32602, "The password is wrong")
            return {"secret": SECRET, "uri": URI, "qr_svg": QR, "expires_in": 600}
        if method == "auth.two_step_confirm":
            if params["code"] != "123456":
                return IpcError(-32602, "wrong code; check that the clocks are right")
            return {"recovery_codes": CODES}
        if method == "auth.two_step_recovery_codes":
            return {"recovery_codes": list(reversed(CODES))}
        if method == "auth.two_step_disable":
            if params["password"] != "password-1" or params["code"] != "654321":
                return IpcError(-32602, "wrong code")
            return {}
        raise AssertionError(method)

    return ask


def _texts(widget) -> list[str]:
    from PySide6.QtWidgets import QLabel

    return [label.text() for label in widget.findChildren(QLabel)]


def _dialog(qtbot, calls):
    from neurowatch.dialogs.two_step_dialog import TwoStepDialog

    dialog = TwoStepDialog(ask=_recorder(calls))
    qtbot.addWidget(dialog)
    return dialog


def _turn_on(qtbot, dialog):
    dialog.begin_password.setText("password-1")
    dialog.turn_on.click()
    qtbot.waitUntil(lambda: dialog.pages.currentWidget() is dialog.scan_page)
    dialog.confirm_code.setText("123456")
    dialog.confirm.click()
    qtbot.waitUntil(lambda: dialog.pages.currentWidget() is dialog.codes_page)


def test_enrolment_shows_qr_secret_and_uri_and_needs_a_code(qtbot):
    from PySide6.QtGui import QGuiApplication

    calls: list = []
    dialog = _dialog(qtbot, calls)
    assert dialog.pages.currentWidget() is dialog.off_page
    dialog.turn_on.click()
    assert dialog.error.text() == "Enter your password." and not calls
    dialog.begin_password.setText("nope")
    dialog.turn_on.click()
    qtbot.waitUntil(lambda: dialog.error.text() == "The password is wrong")
    assert dialog.pages.currentWidget() is dialog.off_page
    dialog.begin_password.setText("password-1")
    dialog.turn_on.click()
    qtbot.waitUntil(lambda: dialog.pages.currentWidget() is dialog.scan_page)
    assert dialog.begin_password.text() == "", "the password is not kept"
    assert dialog.secret.text() == "JBSW Y3DP EHPK 3PXP JBSW Y3DP EHPK 3PXP"
    assert dialog.uri.text() == URI
    pixmap = dialog.qr.pixmap()
    assert not pixmap.isNull() and pixmap.width() == pixmap.height()
    image = pixmap.toImage()
    assert image.pixelColor(image.width() - 1, image.height() - 1).name() == "#ffffff"
    assert image.pixelColor(1, 1).name() == "#000000", "dark modules drawn"
    dialog.copy_secret.click()
    assert QGuiApplication.clipboard().text() == SECRET
    dialog.copy_uri.click()
    assert QGuiApplication.clipboard().text() == URI
    # Not on until a code from the app is right.
    dialog.confirm_code.setText("000000")
    dialog.confirm.click()
    qtbot.waitUntil(lambda: dialog.error.text().startswith("Wrong code"))
    assert dialog.pages.currentWidget() is dialog.scan_page and not dialog.changed
    dialog.confirm_code.setText("123456")
    dialog.confirm.click()
    qtbot.waitUntil(lambda: dialog.pages.currentWidget() is dialog.codes_page)
    assert dialog.changed
    assert calls[-1] == ("auth.two_step_confirm", {"token": "tok", "code": "123456"})
    assert dialog.secret.text() == "" and dialog.qr.pixmap().isNull(), "not shown again"


def test_recovery_codes_shown_once_with_copy_and_stored_tick(qtbot):
    from PySide6.QtGui import QGuiApplication

    calls: list = []
    dialog = _dialog(qtbot, calls)
    _turn_on(qtbot, dialog)
    view = dialog.recovery
    assert view.codes.toPlainText().splitlines() == CODES
    assert view.codes.isReadOnly()
    assert any("Store these codes now" in text for text in _texts(dialog.codes_page))
    view.copy_all.click()
    assert QGuiApplication.clipboard().text().splitlines() == CODES
    assert not dialog.codes_done.isEnabled(), "only once they are stored"
    view.stored.setChecked(True)
    assert dialog.codes_done.isEnabled()
    dialog.codes_done.click()
    assert dialog.pages.currentWidget() is dialog.on_page
    assert view.codes.toPlainText() == "", "not shown again"
    assert "10 recovery codes left" in dialog.on_text.text()
    # A new set needs a current code and is shown the same way.
    dialog.new_codes.click()
    dialog.renew.click()
    assert dialog.error.text().startswith("Enter the code")
    dialog.renew_code.setText("222222")
    dialog.renew.click()
    qtbot.waitUntil(lambda: dialog.pages.currentWidget() is dialog.codes_page)
    assert calls[-1] == ("auth.two_step_recovery_codes", {"token": "tok", "code": "222222"})
    assert view.codes.toPlainText().splitlines() == list(reversed(CODES))
    assert not view.stored.isChecked() and not dialog.codes_done.isEnabled()


def test_turn_off_needs_password_and_code(qtbot):
    from neurowatch.ipc import auth

    auth.set_session(
        "tok", {"username": "ann", "role": "viewer", "two_step": True, "recovery_codes_left": 3}
    )
    calls: list = []
    dialog = _dialog(qtbot, calls)
    assert dialog.pages.currentWidget() is dialog.on_page
    shown = dialog.on_text.text()
    assert "on for ann" in shown and "3 recovery codes left" in shown
    dialog.turn_off.click()
    assert dialog.pages.currentWidget() is dialog.disable_page
    dialog.disable_password.setText("password-1")
    dialog.disable.click()
    assert "password and a code" in dialog.error.text() and not calls
    dialog.disable_code.setText("111111")
    dialog.disable.click()
    qtbot.waitUntil(lambda: dialog.error.text() == "Wrong code")
    assert dialog.disable_password.text() == "" and dialog.disable_code.text() == ""
    assert not dialog.changed
    dialog.disable_password.setText("password-1")
    dialog.disable_code.setText("654321")
    dialog.disable.click()
    qtbot.waitUntil(lambda: dialog.pages.currentWidget() is dialog.off_page)
    assert dialog.changed
    assert calls[-1] == (
        "auth.two_step_disable",
        {"token": "tok", "password": "password-1", "code": "654321"},
    )


def test_dialog_keeps_no_secret_after_close(qtbot):
    calls: list = []
    dialog = _dialog(qtbot, calls)
    dialog.begin_password.setText("password-1")
    dialog.turn_on.click()
    qtbot.waitUntil(lambda: dialog.pages.currentWidget() is dialog.scan_page)
    dialog.confirm_code.setText("12")
    dialog.reject()
    assert dialog._secret == "" and dialog._uri == ""
    assert dialog.secret.text() == "" and dialog.uri.text() == "" and dialog.qr.pixmap().isNull()
    assert dialog.confirm_code.text() == ""
    # After turning on, the codes are gone too.
    second = _dialog(qtbot, calls)
    _turn_on(qtbot, second)
    second.recovery.stored.setChecked(True)
    second.reject()
    assert second.recovery.codes.toPlainText() == ""
    for widget in (second, dialog):
        assert not any(SECRET in t or "AAAA-BBBB" in t for t in _texts(widget))


def test_the_codes_page_stays_until_the_codes_are_stored(qtbot):
    from PySide6.QtCore import Qt

    dialog = _dialog(qtbot, [])
    dialog.show()
    assert dialog.close_button.isEnabled()
    _turn_on(qtbot, dialog)
    assert not dialog.close_button.isEnabled()
    assert dialog.close_button.isHidden() and not dialog.codes_done.isHidden()
    qtbot.keyClick(dialog, Qt.Key.Key_Escape)
    dialog.close()  # the window's own close button
    dialog.reject()
    assert dialog.isVisible() and dialog.pages.currentWidget() is dialog.codes_page
    dialog.recovery.stored.setChecked(True)
    assert dialog.close_button.isEnabled()
    qtbot.keyClick(dialog, Qt.Key.Key_Escape)
    assert not dialog.isVisible()
    assert dialog.recovery.codes.toPlainText() == ""


def _held(calls: list):
    """The fake recorder, answering only once ``gate`` is set."""
    import threading

    gate = threading.Event()
    recorder = _recorder(calls)

    def ask(method, params):
        assert gate.wait(10)
        return recorder(method, params)

    return ask, gate


def test_closing_waits_for_a_request_and_shows_its_codes(qtbot):
    from PySide6.QtCore import Qt

    from neurowatch.dialogs.two_step_dialog import TwoStepDialog

    ask, gate = _held([])
    dialog = TwoStepDialog(ask=ask)
    qtbot.addWidget(dialog)
    dialog.show()
    dialog.begin_password.setText("password-1")
    dialog.turn_on.click()
    assert not dialog.close_button.isEnabled(), "a request is under way"
    qtbot.keyClick(dialog, Qt.Key.Key_Escape)
    dialog.close()
    assert dialog.isVisible()
    gate.set()
    qtbot.waitUntil(lambda: dialog.pages.currentWidget() is dialog.scan_page)
    qtbot.waitUntil(dialog.close_button.isEnabled)
    # Escape while Confirm is checked: turning it on still shows the codes.
    gate.clear()
    dialog.confirm_code.setText("123456")
    dialog.confirm.click()
    qtbot.keyClick(dialog, Qt.Key.Key_Escape)
    gate.set()
    qtbot.waitUntil(lambda: dialog.pages.currentWidget() is dialog.codes_page)
    assert dialog.isVisible() and dialog.recovery.codes.toPlainText().splitlines() == CODES


def test_an_answer_after_the_dialog_closed_is_dropped(qtbot):
    from neurowatch.dialogs.two_step_dialog import TwoStepDialog

    # Closed anyway (its window went away) while the secret was asked for.
    ask, gate = _held([])
    dialog = TwoStepDialog(ask=ask)
    qtbot.addWidget(dialog)
    dialog.begin_password.setText("password-1")
    dialog.turn_on.click()
    gate.set()
    dialog.done(0)
    qtbot.wait(100)
    assert dialog._secret == "" and dialog.secret.text() == "" and dialog.uri.text() == ""
    assert dialog.qr.pixmap().isNull() and dialog.pages.currentWidget() is dialog.off_page
    assert not dialog.changed
    # While Confirm was checked: the codes are dropped, and the app reads its
    # user again since two-step sign-in may now be on.
    ask, gate = _held([])
    dialog = TwoStepDialog(ask=ask)
    qtbot.addWidget(dialog)
    dialog.begin_password.setText("password-1")
    dialog.turn_on.click()
    gate.set()
    qtbot.waitUntil(lambda: dialog.pages.currentWidget() is dialog.scan_page)
    gate.clear()
    dialog.confirm_code.setText("123456")
    dialog.confirm.click()
    gate.set()
    dialog.done(0)
    assert dialog.changed
    qtbot.wait(100)
    assert dialog.recovery.codes.toPlainText() == "" and dialog._secret == ""
    assert not any(SECRET in t or "AAAA-BBBB" in t for t in _texts(dialog))


def test_an_older_recorder_gets_a_clear_message(qtbot):
    from neurowatch.dialogs.two_step_dialog import UNSUPPORTED, TwoStepDialog
    from neurowatch.ipc import auth
    from neurowatch.ipc.sync_client import IpcError

    # Its user record says nothing of two-step sign-in.
    auth.set_session("tok", {"username": "ann", "role": "admin", "cameras": []})
    calls: list = []
    dialog = _dialog(qtbot, calls)
    assert dialog.pages.currentWidget() is dialog.off_page
    assert dialog.error.text() == UNSUPPORTED and not dialog.error.isHidden()
    assert not dialog.turn_on.isEnabled() and not dialog.begin_password.isEnabled()
    # Or the recorder does not know the method.
    auth.set_session("tok", {"username": "ann", "role": "admin", "two_step": False})
    dialog = TwoStepDialog(ask=lambda method, params: IpcError(-32601, "Method not found"))
    qtbot.addWidget(dialog)
    dialog.begin_password.setText("password-1")
    dialog.turn_on.click()
    qtbot.waitUntil(lambda: dialog.error.text() == UNSUPPORTED)
    assert not dialog.turn_on.isEnabled()
    assert "does not support two-step sign-in" in UNSUPPORTED and "Update" in UNSUPPORTED


def test_a_username_that_looks_like_html_is_shown_as_written(qtbot):
    from PySide6.QtCore import Qt

    from neurowatch.ipc import auth

    name = '<img src="no-such-picture.png"><b>ann</b>'
    auth.set_session("tok", {"username": name, "role": "viewer", "two_step": True})
    dialog = _dialog(qtbot, [])
    assert name in dialog.on_text.text()
    assert dialog.on_text.textFormat() == Qt.TextFormat.PlainText
