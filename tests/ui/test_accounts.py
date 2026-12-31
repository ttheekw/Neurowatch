from __future__ import annotations

import pytest


@pytest.fixture(autouse=True)
def _signed_out():
    from neurowatch.ipc import auth

    auth.set_session(None)
    yield
    auth.set_session(None)


def test_requests_carry_the_session_and_roles_grow():
    from neurowatch.ipc import auth

    request = {"jsonrpc": "2.0", "method": "camera.list"}
    assert "session" not in auth.with_auth(request, "unix:/tmp/x.sock")
    assert auth.may("admin"), "without sign-in the recorder decides"
    auth.set_session("tok", {"username": "ana", "role": "operator", "cameras": []})
    assert auth.with_auth(request, "unix:/tmp/x.sock")["session"] == "tok"
    assert auth.may("viewer") and auth.may("operator") and not auth.may("admin")
    auth.set_session(None, {"username": "ignored", "role": "admin"})
    assert auth.current_user() is None


def test_sign_in_asks_off_the_ui_thread_and_keeps_the_session(qtbot):
    from neurowatch.dialogs.sign_in import SignInPrompt
    from neurowatch.ipc import auth
    from neurowatch.ipc.sync_client import IpcError

    def ask(method, params):
        assert method == "auth.login"
        if params["password"] != "password-1":
            return IpcError(-32602, "wrong user name or password")
        return {"token": "t0k", "user": {"username": params["username"], "role": "viewer", "cameras": []}}

    prompt = SignInPrompt(ask=ask)
    qtbot.addWidget(prompt)
    prompt._choose("sign_in")
    assert prompt.error.text() == "Enter your user name and password."
    prompt.username.setText("guard")
    prompt.password.setText("nope")
    prompt._choose("sign_in")
    qtbot.waitUntil(lambda: prompt.error.text().startswith("Wrong"))
    assert prompt.password.text() == "" and auth.current_session() is None
    prompt.password.setText("password-1")
    with qtbot.waitSignal(prompt.accepted):
        prompt._choose("sign_in")
    assert prompt._chosen == "sign_in"
    assert auth.current_session() == "t0k" and auth.current_user()["role"] == "viewer"


def test_sign_in_is_asked_only_when_the_recorder_requires_it(monkeypatch):
    from neurowatch.dialogs import sign_in

    answers = {"value": {"enabled": True, "user": None}}
    monkeypatch.setattr(sign_in.probe, "request", lambda method, params, endpoint=None: answers["value"])
    assert sign_in.sign_in_required()
    answers["value"] = {"enabled": True, "user": {"username": "ana"}}
    assert not sign_in.sign_in_required()
    answers["value"] = {"enabled": False, "user": None}
    assert not sign_in.sign_in_required()
    answers["value"] = None  # an older recorder without accounts
    assert not sign_in.sign_in_required()


def test_menus_offer_only_what_the_account_may_do(qtbot):
    from neurowatch.ipc import auth
    from neurowatch.models.camera import CameraConfig
    from neurowatch.widgets.cell_widget import CellWidget
    from neurowatch.widgets.title_bar import TitleBar
    from neurowatch.widgets.toolbar import ToolBar

    auth.set_session("t", {"username": "guard", "role": "viewer", "cameras": []})
    bar = TitleBar()
    qtbot.addWidget(bar)
    labels = [a.text() for a in bar._build_file_menu().actions() if not a.isSeparator()]
    assert labels == [
        "License",  # the status line only: managing it is for administrators
        "Diagnostics",
        "Restreaming",  # viewers copy the stream addresses; the page is read-only
        "Change Password…",
        "Two-Step Sign-In…",
        "Sign Out (guard)",
        "About NeuroWatch",
    ]
    bar.apply_role()
    assert bar._tab_btns["settings"].isHidden()
    assert bar._tab_btns["plugins"].isHidden(), "plugins are configured by administrators"
    cell = CellWidget()
    qtbot.addWidget(cell)
    cell.set_camera(CameraConfig(id="cam", name="Gate", url="rtsp://offline/fixture"))
    texts = [a.text() for a in cell._build_context_menu().actions()]
    assert not {"Edit Camera", "Remove Camera", "PTZ Controls…", "Add Bookmark…", "Talk…"} & set(texts)
    toolbar = ToolBar()
    qtbot.addWidget(toolbar)
    toolbar.apply_role()
    assert toolbar._add_btn.isHidden() and toolbar._ptz_btn.isHidden()
    auth.set_session("t", {"username": "op", "role": "operator", "cameras": []})
    texts = [a.text() for a in cell._build_context_menu().actions()]
    assert "PTZ Controls…" in texts and "Edit Camera" not in texts
    labels = [a.text() for a in bar._build_file_menu().actions() if not a.isSeparator()]
    assert "Export Video…" in labels and "Settings" not in labels
    assert "Audit Log…" not in labels, "the audit log is for administrators"
    assert labels.index("Restreaming") == labels.index("Diagnostics") + 1
    auth.set_session("t", {"username": "root", "role": "admin", "cameras": []})
    labels = [a.text() for a in bar._build_file_menu().actions() if not a.isSeparator()]
    assert labels.index("Audit Log…") == labels.index("Users && Permissions…") + 1
    assert labels.index("Restreaming") == labels.index("Diagnostics") + 1
    requested: list[bool] = []
    bar.audit_log_requested.connect(lambda: requested.append(True))
    next(a for a in bar._build_file_menu().actions() if a.text() == "Audit Log…").trigger()
    assert requested == [True]


def test_user_editor_checks_names_passwords_and_cameras(qtbot):
    from neurowatch.dialogs.users_dialog import UserDialog

    dialog = UserDialog(None, [("cam-1", "Gate"), ("cam-2", "Yard")])
    qtbot.addWidget(dialog)
    assert dialog.request() == "Enter a user name."
    dialog.username.setText("guard")
    dialog.password.setText("short")
    assert "at least 8" in dialog.request()
    dialog.password.setText("password-1")
    dialog.confirm.setText("password-2")
    assert dialog.request() == "The two passwords differ."
    dialog.confirm.setText("password-1")
    dialog.some_cameras.setChecked(True)
    assert "camera" in dialog.request()
    dialog.camera_list.boxes["cam-2"].setChecked(True)
    assert dialog.request() == {"username": "guard", "role": "viewer", "cameras": ["cam-2"],
                                "password": "password-1"}
    dialog.role.setCurrentIndex(dialog.role.findData("admin"))
    assert dialog.cameras_box.isHidden() and dialog.request()["cameras"] == []
    edit = UserDialog(None, [], {"username": "ana", "role": "operator", "cameras": []})
    qtbot.addWidget(edit)
    assert edit.username.isReadOnly()
    assert edit.request() == {"username": "ana", "role": "operator", "cameras": []}, "password kept"


def test_users_dialog_lists_accounts_and_needs_an_admin_before_sign_in(qtbot, monkeypatch):
    from neurowatch.dialogs import users_dialog

    reply = {"enabled": False, "users": [{"username": "guard", "role": "viewer", "cameras": ["cam-1"]}]}

    class Client:
        def __init__(self, endpoint):
            pass

        def call(self, method, params):
            return reply

    monkeypatch.setattr(users_dialog, "SyncIpcClient", Client)
    dialog = users_dialog.UsersDialog(None, [("cam-1", "Gate")])
    qtbot.addWidget(dialog)
    qtbot.waitUntil(lambda: dialog.users.count() == 1)
    assert dialog.users.item(0).text() == "guard · Viewer · Gate"
    assert not dialog.require.isEnabled(), "no admin yet"
    reply["users"].append({"username": "root", "role": "admin", "cameras": []})
    dialog._loaded(reply)
    assert dialog.require.isEnabled()


def _two_step_recorder(calls: list):
    """A recorder where "ann" has two-step sign-in: password, then code."""
    from neurowatch.ipc.sync_client import IpcError

    def ask(method, params):
        calls.append((method, dict(params)))
        if method == "auth.login":
            assert params.get("two_step") is True, "this app can ask for a code"
            if params["password"] != "password-1":
                return IpcError(-32602, "wrong user name or password")
            return {"two_step": {"challenge": "c-1", "expires_in": 300}}
        assert method == "auth.login_code"
        if params["challenge"] != "c-1":
            return IpcError(
                -32602,
                "The sign-in took too long or was already used; start again.",
                {"restart": True},
            )
        code = params["code"].replace(" ", "")  # the recorder ignores spaces
        if code in ("123456", "ABCD-EFGH-JKLM-NPQR"):
            left = 9 if "-" in code else 10
            user = {"username": "ann", "role": "admin", "cameras": [], "two_step": True,
                    "recovery_codes_left": left}
            return {"token": "t0k", "user": user}
        return IpcError(-32602, "wrong code")

    return ask


def _to_code_step(qtbot, prompt):
    prompt.username.setText("ann")
    prompt.password.setText("password-1")
    prompt._choose("sign_in")
    qtbot.waitUntil(prompt.in_code_step)


def test_sign_in_asks_for_a_code_for_two_step_accounts(qtbot):
    from neurowatch.dialogs.sign_in import SignInPrompt
    from neurowatch.ipc import auth

    calls: list = []
    prompt = SignInPrompt(ask=_two_step_recorder(calls))
    qtbot.addWidget(prompt)
    _to_code_step(qtbot, prompt)
    assert auth.current_session() is None, "the password alone gives no session"
    assert prompt.fields.isHidden() and not prompt.code_fields.isHidden()
    assert prompt.password.text() == "", "the password is not kept"
    assert prompt.verify.isVisibleTo(prompt) and prompt.back.isVisibleTo(prompt)
    assert not prompt.sign_in.isVisibleTo(prompt)
    assert "authenticator app" in prompt.code.accessibleName()
    prompt._choose("verify")
    assert prompt.error.text().startswith("Enter the code")
    prompt.code.setText("123 456")
    with qtbot.waitSignal(prompt.accepted):
        prompt.code.returnPressed.emit()
    assert calls[-1] == ("auth.login_code", {"challenge": "c-1", "code": "123 456"})
    assert prompt._chosen == "sign_in" and auth.current_session() == "t0k"
    assert auth.current_user()["two_step"] is True


def test_code_step_errors_back_and_expired_challenge(qtbot):
    from neurowatch.dialogs.sign_in import SignInPrompt
    from neurowatch.ipc import auth

    calls: list = []
    prompt = SignInPrompt(ask=_two_step_recorder(calls))
    qtbot.addWidget(prompt)
    _to_code_step(qtbot, prompt)
    prompt.code.setText("000000")
    prompt._choose("verify")
    qtbot.waitUntil(lambda: prompt.error.text() == "Wrong code")
    assert prompt.in_code_step() and prompt.code.text() == ""
    # Back returns to the password and forgets the challenge.
    prompt._choose("back")
    assert not prompt.in_code_step() and not prompt.fields.isHidden()
    assert prompt.sign_in.isVisibleTo(prompt) and not prompt.verify.isVisibleTo(prompt)
    # A challenge the recorder no longer knows: back to the password, saying why.
    _to_code_step(qtbot, prompt)
    prompt._challenge = "c-old"
    prompt.code.setText("123456")
    prompt._choose("verify")
    qtbot.waitUntil(lambda: not prompt.in_code_step())
    assert "start again" in prompt.error.text() and not prompt.error.isHidden()
    assert prompt.code_fields.isHidden() and prompt.password.text() == ""
    assert auth.current_session() is None


def test_escape_in_the_code_step_goes_back_and_never_quits(qtbot):
    from PySide6.QtCore import Qt, QTimer

    from neurowatch.dialogs.sign_in import SignInPrompt

    prompt = SignInPrompt(ask=_two_step_recorder([]))
    seen: dict = {}

    def act():
        _to_code_step(qtbot, prompt)
        assert not prompt.button("quit").isVisibleTo(prompt)
        qtbot.keyClick(prompt.code, Qt.Key.Key_Escape)
        seen["back"] = not prompt.in_code_step() and not prompt.fields.isHidden()
        seen["open"] = prompt.isVisible()
        # The window's own close button too.
        _to_code_step(qtbot, prompt)
        prompt.close()
        seen["closed in the code step"] = not prompt.in_code_step() and prompt.isVisible()
        # In the password step Escape still cancels, as Quit does.
        qtbot.keyClick(prompt.password, Qt.Key.Key_Escape)

    QTimer.singleShot(0, act)
    assert prompt.choose() is None
    assert seen == {"back": True, "open": True, "closed in the code step": True}


def test_admin_resetting_their_own_two_step_reads_the_user_again(monkeypatch, qtbot):
    from types import SimpleNamespace

    import neurowatch.main as main_mod
    from neurowatch.dialogs import sign_in, two_step_dialog, users_dialog
    from neurowatch.ipc import auth

    auth.set_session("tok", {"username": "ann", "role": "admin", "cameras": [], "two_step": True,
                             "recovery_codes_left": 10})
    recorder = {"two_step": True}

    def status(method, params, endpoint=None):
        assert (method, params) == ("auth.status", {"token": "tok"})
        user = {"username": "ann", "role": "admin", "cameras": [], **recorder,
                "recovery_codes_left": 10 if recorder["two_step"] else 0}
        return {"enabled": True, "user": user}

    class Users:
        requires_sign_in_now = False

        def __init__(self, *args):
            pass

    def run(dialog):
        if isinstance(dialog, Users):
            recorder["two_step"] = False  # Reset Two-Step… on ann herself
            return 0
        opened.append(dialog.pages.currentWidget() is dialog.off_page)
        dialog.done(0)
        return 0

    opened: list = []
    monkeypatch.setattr(sign_in.probe, "request", status)
    monkeypatch.setattr(users_dialog, "UsersDialog", Users)
    monkeypatch.setattr(main_mod, "run_dialog", run)
    real = two_step_dialog.TwoStepDialog
    monkeypatch.setattr(two_step_dialog, "TwoStepDialog", lambda endpoint, parent: real(endpoint))
    window = SimpleNamespace(_cameras=[], _ipc_endpoint=lambda: None)
    main_mod.MainWindow._open_users(window)  # type: ignore[arg-type]
    assert auth.current_user()["two_step"] is False
    main_mod.MainWindow._two_step(window)  # type: ignore[arg-type]
    assert opened == [True], "Two-Step Sign-In offers to turn it on again"
    # Reset from another admin's desktop: the dialog reads the recorder first.
    auth.set_session("tok", {"username": "ann", "role": "admin", "cameras": [], "two_step": True})
    opened.clear()
    main_mod.MainWindow._two_step(window)  # type: ignore[arg-type]
    assert opened == [True]


def test_sign_in_accepts_a_recovery_code(qtbot):
    from neurowatch.dialogs.sign_in import SignInPrompt, recovery_codes_note
    from neurowatch.ipc import auth

    calls: list = []
    prompt = SignInPrompt(ask=_two_step_recorder(calls))
    qtbot.addWidget(prompt)
    _to_code_step(qtbot, prompt)
    prompt.code.setText("ABCD-EFGH-JKLM-NPQR")
    with qtbot.waitSignal(prompt.accepted):
        prompt._choose("verify")
    assert auth.current_user()["recovery_codes_left"] == 9
    assert recovery_codes_note() is None, "plenty left"
    for left, says in ((2, "2 recovery codes left"), (1, "1 recovery code left"),
                       (0, "no recovery codes left")):
        auth.set_session("t0k", {"username": "ann", "two_step": True, "recovery_codes_left": left})
        assert says in recovery_codes_note()
    auth.set_session("t0k", {"username": "bob", "two_step": False, "recovery_codes_left": 0})
    assert recovery_codes_note() is None


def test_old_style_error_is_shown_plainly(qtbot):
    from neurowatch.dialogs.sign_in import SignInPrompt
    from neurowatch.ipc.sync_client import IpcError

    message = (
        "This account uses two-step sign-in. Update NeuroWatch to sign in with a code from "
        "your authenticator app."
    )
    prompt = SignInPrompt(ask=lambda method, params: IpcError(-32004, message, {"two_step": True}))
    qtbot.addWidget(prompt)
    prompt.username.setText("ann")
    prompt.password.setText("password-1")
    prompt._choose("sign_in")
    qtbot.waitUntil(lambda: not prompt.error.isHidden())
    assert prompt.error.text() == message
    assert not prompt.in_code_step()


def test_users_dialog_shows_two_step_and_admin_reset(qtbot, monkeypatch):
    from neurowatch.dialogs import confirm, users_dialog

    reply = {"enabled": True, "users": [
        {"username": "root", "role": "admin", "cameras": [], "two_step": True},
        {"username": "guard", "role": "viewer", "cameras": [], "two_step": False},
    ]}
    calls: list = []

    class Client:
        def __init__(self, endpoint):
            pass

        def call(self, method, params):
            calls.append((method, params))
            if method == "accounts.reset_two_step":
                reply["users"][0]["two_step"] = False
            return reply

    answers = {"confirm": False}
    monkeypatch.setattr(users_dialog, "SyncIpcClient", Client)
    monkeypatch.setattr(confirm, "confirm_action", lambda *a, **k: answers["confirm"])
    dialog = users_dialog.UsersDialog(None, [])
    qtbot.addWidget(dialog)
    qtbot.waitUntil(lambda: dialog.users.count() == 2)
    assert dialog.users.item(0).text() == "root · Admin · every camera · Two-step on"
    assert dialog.users.item(1).text() == "guard · Viewer · every camera"
    assert not dialog.reset_two_step.isEnabled(), "nothing selected"
    dialog.users.setCurrentRow(1)
    assert not dialog.reset_two_step.isEnabled(), "guard has it off"
    dialog.users.setCurrentRow(0)
    assert dialog.reset_two_step.isEnabled()
    assert "turn it on again" in dialog.reset_two_step.toolTip()
    dialog.reset_two_step.click()
    assert calls == [("accounts.get", {})], "cancelled: nothing sent"
    answers["confirm"] = True
    dialog.reset_two_step.click()
    qtbot.waitUntil(lambda: dialog.users.item(0).text() == "root · Admin · every camera")
    assert calls[-1] == ("accounts.reset_two_step", {"username": "root"})
    assert "off for root" in dialog.status.text()
