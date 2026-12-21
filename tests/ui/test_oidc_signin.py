"""Single sign-on (OpenID Connect) in the app: the sign-in card's browser
sign-in, its settings in Users & Permissions, and its audit entries."""

from __future__ import annotations

import threading

import pytest

OIDC = {"enabled": True, "label": "Example IdP"}
AUTHORIZE = "https://idp.example.com/authorize?client_id=nw&state=s"


@pytest.fixture(autouse=True)
def _signed_out():
    from neurowatch.ipc import auth

    auth.set_session(None)
    yield
    auth.set_session(None)


class Recorder:
    """The recorder's side of a browser sign-in: begin, a few pending polls,
    then ``final``; every call is kept."""

    def __init__(self, final: dict | None = None, pending: int = 1) -> None:
        self.calls: list[tuple[str, dict]] = []
        self.final = final or {
            "status": "complete",
            "token": "t0k",
            "user": {"username": "oidc:ann", "role": "viewer", "cameras": [], "source": "oidc"},
        }
        self.pending = pending
        self.lock = threading.Lock()

    def __call__(self, method: str, params: dict):
        with self.lock:
            self.calls.append((method, dict(params)))
            if method == "auth.oidc_begin":
                return {"flow_id": "flow-1", "authorize_url": AUTHORIZE, "expires_in_secs": 600}
            if method == "auth.oidc_poll":
                if self.pending > 0:
                    self.pending -= 1
                    return {"status": "pending", "expires_in_secs": 590}
                return self.final
            if method == "auth.oidc_cancel":
                return {"cancelled": True}
            if method == "auth.login_code":
                user = {"username": "oidc:ann", "role": "viewer", "cameras": []}
                return {"token": "t0k-2", "user": user}
            return {"token": "local", "user": {"username": params.get("username")}}

    def methods(self) -> list[str]:
        with self.lock:
            return [m for m, _ in self.calls]


def _prompt(qtbot, recorder: Recorder, opened: list, oidc=OIDC, browser_opens=True, **kwargs):
    from neurowatch.dialogs import sign_in

    def open_url(url: str) -> bool:
        opened.append(url)
        return browser_opens

    prompt = sign_in.SignInPrompt(ask=recorder, oidc=oidc, open_url=open_url, **kwargs)
    prompt._poll_timer.setInterval(10)
    qtbot.addWidget(prompt)
    return prompt


def test_only_a_turned_on_single_sign_on_is_offered():
    from neurowatch.dialogs.sign_in import oidc_of, sso_button_text

    assert oidc_of({"enabled": True, "user": None}) is None, "older recorder"
    assert oidc_of({"oidc": {"enabled": False}}) is None
    assert oidc_of({"oidc": {"enabled": "yes"}}) is None
    assert oidc_of(None) is None
    assert oidc_of({"oidc": OIDC}) == OIDC
    assert sso_button_text(OIDC) == "Sign in with Example IdP"
    assert sso_button_text({"enabled": True}) == "Sign in with single sign-on"
    assert sso_button_text({"enabled": True, "label": "Single sign-on"}) == (
        "Sign in with single sign-on"
    )
    assert sso_button_text({"enabled": True, "label": "x" * 500}) == "Sign in with " + "x" * 64


def test_the_card_has_no_single_sign_on_button_without_it(qtbot):
    from neurowatch.dialogs.sign_in import SignInPrompt

    prompt = SignInPrompt(ask=Recorder())
    qtbot.addWidget(prompt)
    assert not prompt.sso_button.isVisibleTo(prompt)
    prompt.set_oidc(OIDC)
    assert prompt.sso_button.isVisibleTo(prompt)
    assert prompt.sso_button.text() == "Sign in with Example IdP"
    prompt.set_oidc({"enabled": False})
    assert not prompt.sso_button.isVisibleTo(prompt)


def test_signing_in_in_the_browser_waits_then_takes_the_session(qtbot):
    from neurowatch.ipc import auth

    recorder = Recorder(pending=2)
    opened: list = []
    prompt = _prompt(qtbot, recorder, opened)
    assert prompt.sso_button.isVisibleTo(prompt)
    # Local accounts stay beside it.
    assert prompt.fields.isVisibleTo(prompt)
    with qtbot.waitSignal(prompt.accepted, timeout=5000):
        prompt.sso_button.click()
        qtbot.waitUntil(lambda: opened == [AUTHORIZE])
        assert prompt.waiting_for_browser()
        assert prompt.sso_waiting.isVisibleTo(prompt)
        assert not prompt.fields.isVisibleTo(prompt)
        assert "Example IdP" in prompt.detail_label.text()
    assert auth.current_session() == "t0k"
    assert auth.current_user()["username"] == "oidc:ann"
    methods = recorder.methods()
    assert methods[0] == "auth.oidc_begin"
    assert methods.count("auth.oidc_poll") == 3
    assert "auth.oidc_cancel" not in methods
    assert all(params.get("flow_id") == "flow-1" for m, params in recorder.calls[1:])


def test_a_two_step_code_follows_the_browser_when_asked(qtbot):
    from neurowatch.ipc import auth

    final = {"status": "complete", "two_step": {"challenge": "ch-1", "expires_in": 300}}
    recorder = Recorder(final=final, pending=0)
    prompt = _prompt(qtbot, recorder, [])
    prompt.sso_button.click()
    qtbot.waitUntil(prompt.in_code_step, timeout=5000)
    assert not prompt.waiting_for_browser()
    assert prompt.code_fields.isVisibleTo(prompt)
    assert not prompt.sso_button.isVisibleTo(prompt)
    prompt.code.setText("123456")
    with qtbot.waitSignal(prompt.accepted, timeout=5000):
        prompt._choose("verify")
    assert recorder.calls[-1] == ("auth.login_code", {"challenge": "ch-1", "code": "123456"})
    assert auth.current_session() == "t0k-2"


@pytest.mark.parametrize(
    ("final", "shown"),
    [
        ({"status": "failed", "error": "Your account is not allowed"}, "not allowed"),
        ({"status": "expired"}, "took too long"),
    ],
)
def test_a_failed_or_expired_sign_in_goes_back_to_the_card(qtbot, final, shown):
    recorder = Recorder(final=final, pending=0)
    prompt = _prompt(qtbot, recorder, [])
    prompt.sso_button.click()
    qtbot.waitUntil(lambda: prompt.error.isVisibleTo(prompt), timeout=5000)
    assert shown in prompt.error.text()
    assert not prompt.waiting_for_browser()
    assert prompt.fields.isVisibleTo(prompt)
    assert prompt.sso_button.isVisibleTo(prompt)


def test_cancel_closing_or_another_source_stop_the_sign_in(qtbot):
    from neurowatch.ipc import auth

    recorder = Recorder(pending=10**6)
    prompt = _prompt(qtbot, recorder, [])
    prompt.sso_button.click()
    qtbot.waitUntil(prompt.waiting_for_browser, timeout=5000)
    prompt.sso_cancel.click()
    assert not prompt.waiting_for_browser()
    qtbot.waitUntil(lambda: "auth.oidc_cancel" in recorder.methods(), timeout=5000)
    assert prompt.fields.isVisibleTo(prompt)
    assert auth.current_session() is None

    # Escape while waiting cancels the browser sign-in, not the card.
    prompt.sso_button.click()
    qtbot.waitUntil(prompt.waiting_for_browser, timeout=5000)
    prompt.reject()
    assert not prompt.waiting_for_browser()
    qtbot.waitUntil(lambda: recorder.methods().count("auth.oidc_cancel") == 2, timeout=5000)

    # Choosing a directory account instead.
    directory = {"enabled": True, "label": "Example AD"}
    both = _prompt(qtbot, recorder, [], directory=directory)
    both.sso_button.click()
    qtbot.waitUntil(both.waiting_for_browser, timeout=5000)
    both.source_toggle.click()
    assert not both.waiting_for_browser()
    qtbot.waitUntil(lambda: recorder.methods().count("auth.oidc_cancel") == 3, timeout=5000)

    # Quitting the card.
    last = _prompt(qtbot, recorder, [])
    last.sso_button.click()
    qtbot.waitUntil(last.waiting_for_browser, timeout=5000)
    last.done(0)
    qtbot.waitUntil(lambda: recorder.methods().count("auth.oidc_cancel") == 4, timeout=5000)


def test_the_address_is_shown_when_no_browser_opens(qtbot):
    recorder = Recorder(pending=10**6)
    prompt = _prompt(qtbot, recorder, [], browser_opens=False)
    prompt.sso_button.click()
    qtbot.waitUntil(lambda: prompt.sso_address.isVisibleTo(prompt), timeout=5000)
    assert AUTHORIZE in prompt.sso_address.text()
    prompt.done(0)


def test_only_an_https_address_is_opened(qtbot):
    class Plain(Recorder):
        def __call__(self, method, params):
            if method == "auth.oidc_begin":
                self.calls.append((method, dict(params)))
                return {"flow_id": "f", "authorize_url": "file:///etc/passwd"}
            return super().__call__(method, params)

    recorder = Plain()
    opened: list = []
    prompt = _prompt(qtbot, recorder, opened)
    prompt.sso_button.click()
    qtbot.waitUntil(lambda: prompt.error.isVisibleTo(prompt), timeout=5000)
    assert opened == []
    assert "not HTTPS" in prompt.error.text()
    qtbot.waitUntil(lambda: "auth.oidc_cancel" in recorder.methods(), timeout=5000)


def test_the_card_reads_single_sign_on_off_the_ui_thread(qtbot, monkeypatch):
    from neurowatch.dialogs.sign_in import SignInPrompt
    from neurowatch.ipc import sync_client

    class Client:
        def __init__(self, endpoint=None):
            pass

        def call(self, method, params):
            return {"enabled": True, "user": None, "oidc": OIDC}

    monkeypatch.setattr(sync_client, "SyncIpcClient", Client)
    prompt = SignInPrompt("tcp:127.0.0.1:9")
    qtbot.addWidget(prompt)
    qtbot.waitUntil(lambda: prompt.sso_button.isVisibleTo(prompt))
    assert prompt.oidc_label() == "Example IdP"


SETTINGS = {
    "enabled": True,
    "label": "Example IdP",
    "issuer": "https://idp.example.com",
    "client_id": "neurowatch-desktop",
    "has_client_secret": True,
    "scopes": ["openid", "profile", "email", "groups"],
    "groups_claim": "groups",
    "userinfo_groups": True,
    "username_claim": "preferred_username",
    "ca_file": "",
    "fingerprint": "",
    "mappings": [
        {"group": "Guards", "role": "viewer", "cameras": ["cam-1"]},
        {"group": "Admins", "role": "admin", "cameras": []},
    ],
    "trust_provider_mfa": True,
    "recheck_interval_secs": 900,
    "redirect_uri": "http://127.0.0.1/callback",
}


def _users_dialog(qtbot, monkeypatch, answers: dict, calls: list):
    from neurowatch.dialogs import users_dialog

    class Client:
        def __init__(self, endpoint):
            pass

        def call(self, method, params):
            calls.append((method, params))
            return answers.get(method, answers["accounts.get"])

    monkeypatch.setattr(users_dialog, "SyncIpcClient", Client)
    dialog = users_dialog.UsersDialog(None, [("cam-1", "Gate"), ("cam-2", "Yard")])
    qtbot.addWidget(dialog)
    return dialog


def _reply(**more):
    return {
        "enabled": True,
        "users": [{"username": "root", "role": "admin", "cameras": []}],
        "directory": None,
        "oidc": SETTINGS,
        "oidc_users": [
            {"username": "oidc:ann", "role": "viewer", "cameras": ["cam-1"], "two_step": False},
        ],
        **more,
    }


def test_single_sign_on_settings_load_without_the_secret_and_save_changes(qtbot, monkeypatch):
    calls: list = []
    answers = {
        "accounts.get": _reply(),
        "accounts.oidc.set": {"oidc": {**SETTINGS, "label": "Head office"}},
    }
    dialog = _users_dialog(qtbot, monkeypatch, answers, calls)
    qtbot.waitUntil(lambda: dialog.users.count() == 2)
    assert dialog.tabs.count() == 2
    assert dialog.tabs.tabText(1) == "Single sign-on (OIDC)"
    assert dialog.users.item(1).text() == "oidc:ann · Viewer · Gate · single sign-on"
    dialog.users.setCurrentRow(1)
    assert not dialog.edit.isEnabled(), "roles come from the provider's groups"
    assert dialog.remove.isEnabled()

    panel = dialog.oidc
    assert panel.issuer.text() == "https://idp.example.com"
    assert panel.client_secret.text() == ""
    assert "stored" in panel.client_secret.placeholderText()
    assert panel.clear_secret.isVisibleTo(panel)
    assert panel.scopes.text() == "openid profile email groups"
    assert panel.redirect.isReadOnly()
    assert panel.redirect.text() == "http://127.0.0.1/callback"
    assert panel.trust_mfa.isChecked()
    assert panel.recheck.value() == 15
    assert [m["group"] for m in panel.mapping_rows()] == ["Guards", "Admins"]
    changes = panel.changes()
    assert isinstance(changes, dict)
    assert "client_secret" not in changes, "kept unless a new one is typed"
    assert "clear_client_secret" not in changes
    assert changes["recheck_interval_secs"] == 900

    panel.label.setText("Head office")
    panel.client_secret.setText("new-client-secret")
    panel.save.click()
    qtbot.waitUntil(lambda: "saved" in panel.result.text())
    method, params = calls[-1]
    assert method == "accounts.oidc.set"
    assert params["oidc"]["label"] == "Head office"
    assert params["oidc"]["client_secret"] == "new-client-secret"
    assert panel.client_secret.text() == "", "not kept in the form after saving"

    # Clearing the stored secret: a public client.
    panel.clear_secret.setChecked(True)
    assert not panel.client_secret.isEnabled()
    changes = panel.changes()
    assert changes["clear_client_secret"] is True and "client_secret" not in changes


def test_settings_are_checked_before_sending(qtbot, monkeypatch):
    dialog = _users_dialog(qtbot, monkeypatch, {"accounts.get": _reply()}, [])
    panel = dialog.oidc
    qtbot.waitUntil(lambda: panel.issuer.text() != "")
    panel.issuer.setText("http://idp.example.com")
    assert "https://" in panel.changes()
    panel.issuer.setText("https://idp.example.com")
    panel.add_mapping.click()
    assert panel.changes() == "Enter a group for every row, or remove the empty row."
    panel.remove_mapping.click()
    panel.scopes.setText("")
    assert panel.changes()["scopes"] == ["openid", "profile", "email", "groups"]


def test_a_test_shows_what_the_provider_said_and_sends_no_secret(qtbot, monkeypatch):
    found = {
        "ok": True,
        "issuer": "https://idp.example.com",
        "userinfo_endpoint": "https://idp.example.com/userinfo",
        "jwks_keys": 2,
        "signing_algs": ["RS256", "ES256"],
        "code_challenge_methods": ["S256"],
        "redirect_uri": "http://127.0.0.1/callback",
        "warnings": [],
    }
    calls: list = []
    answers = {"accounts.get": _reply(), "accounts.oidc.test": found}
    dialog = _users_dialog(qtbot, monkeypatch, answers, calls)
    panel = dialog.oidc
    qtbot.waitUntil(lambda: panel.issuer.text() != "")
    panel.client_secret.setText("typed-but-not-sent")
    panel.test.click()
    qtbot.waitUntil(lambda: "Found the provider" in panel.result.text())
    method, params = calls[-1]
    assert method == "accounts.oidc.test"
    assert "client_secret" not in params["oidc"]
    assert "Signing keys: 2 (RS256, ES256)" in panel.result.text()


def test_test_summaries():
    from neurowatch.dialogs.oidc_panel import test_summary

    assert test_summary({"ok": True, "jwks_keys": 1, "warnings": []})[1] == "success"
    text, tone = test_summary({"ok": False, "error": "The provider cannot be reached"})
    assert tone == "error" and "cannot be reached" in text
    text, tone = test_summary({"ok": True, "warnings": ["Without the offline_access scope"]})
    assert tone == "warning" and "offline_access" in text
    assert test_summary(RuntimeError("down"))[1] == "error"


def test_older_recorders_show_no_single_sign_on_page(qtbot, monkeypatch):
    reply = {"enabled": False, "users": [{"username": "root", "role": "admin", "cameras": []}]}
    dialog = _users_dialog(qtbot, monkeypatch, {"accounts.get": reply}, [])
    qtbot.waitUntil(lambda: dialog.users.count() == 1)
    assert dialog.tabs.count() == 1


def test_a_single_sign_on_admin_is_not_the_local_admin_sign_in_needs():
    from neurowatch.dialogs.users_dialog import is_external_user, user_summary

    user = {"username": "oidc:dana", "role": "admin", "cameras": [], "source": "oidc"}
    assert is_external_user(user)
    assert user_summary(user, {}).endswith("· single sign-on")


def test_single_sign_on_users_change_two_step_without_a_password(qtbot):
    from neurowatch.dialogs.two_step_dialog import TwoStepDialog
    from neurowatch.ipc import auth

    calls: list = []

    def ask(method, params):
        calls.append((method, dict(params)))
        return RuntimeError("stop here")

    user = {"username": "oidc:ann", "role": "viewer", "two_step": False, "source": "oidc"}
    auth.set_session("t0k", user)
    dialog = TwoStepDialog(ask=ask)
    qtbot.addWidget(dialog)
    assert not dialog.begin_password.isVisibleTo(dialog)
    dialog.turn_on.click()
    qtbot.waitUntil(lambda: bool(calls))
    assert calls[0] == ("auth.two_step_begin", {"token": "t0k"})
    qtbot.waitUntil(lambda: dialog.turn_on.isEnabled())

    auth.set_session("t0k", {**user, "two_step": True})
    on = TwoStepDialog(ask=ask)
    qtbot.addWidget(on)
    assert not on.disable_password.isVisibleTo(on)
    on.disable_code.setText("123456")
    on._disable()
    qtbot.waitUntil(lambda: len(calls) == 2)
    assert calls[1] == ("auth.two_step_disable", {"token": "t0k", "code": "123456"})
    qtbot.waitUntil(lambda: on.disable.isEnabled())


def test_single_sign_on_audit_entries_have_readable_names():
    from neurowatch.dialogs.audit_dialog import action_label

    assert action_label("oidc_settings_changed") == "Single sign-on settings changed"
    assert action_label("oidc_session_revoked") == "Single sign-on session ended"
