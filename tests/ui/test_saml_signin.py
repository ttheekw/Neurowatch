"""SAML 2.0 single sign-on in the app: the sign-in card's browser sign-in,
its settings in Users & Permissions, and its audit entries."""

from __future__ import annotations

import threading

import pytest

SAML = {"enabled": True, "label": "Head Office IdP"}
OIDC = {"enabled": True, "label": "Example IdP"}
REDIRECT = "https://idp.example.com/sso?SAMLRequest=abc&RelayState=s"
PEM = "-----BEGIN CERTIFICATE-----\nMIIB\n-----END CERTIFICATE-----\n"


@pytest.fixture(autouse=True)
def _signed_out():
    from neurowatch.ipc import auth

    auth.set_session(None)
    yield
    auth.set_session(None)


class Recorder:
    """The recorder's side of a browser sign-in (SAML or OpenID Connect):
    begin, a few pending polls, then ``final``; every call is kept."""

    def __init__(self, final: dict | None = None, pending: int = 1) -> None:
        self.calls: list[tuple[str, dict]] = []
        self.final = final or {
            "status": "complete",
            "token": "t0k",
            "user": {
                "username": "saml:alice@example.com",
                "role": "viewer",
                "cameras": [],
                "source": "saml",
            },
        }
        self.pending = pending
        self.lock = threading.Lock()

    def __call__(self, method: str, params: dict):
        with self.lock:
            self.calls.append((method, dict(params)))
            if method in ("auth.saml_begin", "auth.oidc_begin"):
                return {"flow_id": "flow-1", "authorize_url": REDIRECT, "expires_in_secs": 600}
            if method in ("auth.saml_poll", "auth.oidc_poll"):
                if self.pending > 0:
                    self.pending -= 1
                    return {"status": "pending", "expires_in_secs": 590}
                return self.final
            if method in ("auth.saml_cancel", "auth.oidc_cancel"):
                return {"cancelled": True}
            if method == "auth.login_code":
                user = {"username": "saml:alice@example.com", "role": "viewer", "cameras": []}
                return {"token": "t0k-2", "user": user}
            return {"token": "local", "user": {"username": params.get("username")}}

    def methods(self) -> list[str]:
        with self.lock:
            return [m for m, _ in self.calls]


def _prompt(qtbot, recorder: Recorder, opened: list, saml=SAML, **kwargs):
    from neurowatch.dialogs import sign_in

    def open_url(url: str) -> bool:
        opened.append(url)
        return True

    prompt = sign_in.SignInPrompt(ask=recorder, saml=saml, open_url=open_url, **kwargs)
    prompt._poll_timer.setInterval(10)
    qtbot.addWidget(prompt)
    return prompt


def test_only_a_turned_on_saml_sign_in_is_offered():
    from neurowatch.dialogs.sign_in import saml_button_text, saml_of

    assert saml_of({"enabled": True, "user": None}) is None, "older recorder"
    assert saml_of({"saml": {"enabled": False}}) is None
    assert saml_of({"saml": {"enabled": "yes"}}) is None
    assert saml_of(None) is None
    assert saml_of({"saml": SAML}) == SAML
    assert saml_button_text(SAML) == "Sign in with Head Office IdP"
    assert saml_button_text({"enabled": True}) == "Sign in with SAML single sign-on"
    assert saml_button_text({"enabled": True, "label": "x" * 500}) == "Sign in with " + "x" * 64


def test_the_card_shows_the_saml_button_only_when_offered(qtbot):
    from neurowatch.dialogs.sign_in import SignInPrompt

    prompt = SignInPrompt(ask=Recorder())
    qtbot.addWidget(prompt)
    assert not prompt.saml_button.isVisibleTo(prompt)
    prompt.set_saml(SAML)
    assert prompt.saml_button.isVisibleTo(prompt)
    assert prompt.saml_button.text() == "Sign in with Head Office IdP"
    assert not prompt.sso_button.isVisibleTo(prompt), "OpenID Connect is not on"
    prompt.set_saml({"enabled": False})
    assert not prompt.saml_button.isVisibleTo(prompt)


def test_signing_in_with_saml_uses_its_own_methods(qtbot):
    from neurowatch.ipc import auth

    recorder = Recorder(pending=2)
    opened: list = []
    prompt = _prompt(qtbot, recorder, opened, oidc=OIDC)
    # Both single sign-ons, and local accounts, side by side.
    assert prompt.saml_button.isVisibleTo(prompt)
    assert prompt.sso_button.isVisibleTo(prompt)
    assert prompt.fields.isVisibleTo(prompt)
    with qtbot.waitSignal(prompt.accepted, timeout=5000):
        prompt.saml_button.click()
        qtbot.waitUntil(lambda: opened == [REDIRECT])
        assert prompt.waiting_for_browser()
        assert not prompt.saml_button.isVisibleTo(prompt)
        assert not prompt.sso_button.isVisibleTo(prompt)
        assert "Head Office IdP" in prompt.detail_label.text()
    assert auth.current_session() == "t0k"
    assert auth.current_user()["username"] == "saml:alice@example.com"
    methods = recorder.methods()
    assert methods[0] == "auth.saml_begin"
    assert methods.count("auth.saml_poll") == 3
    assert not any(m.startswith("auth.oidc") for m in methods)


def test_a_two_step_code_follows_a_saml_sign_in(qtbot):
    from neurowatch.ipc import auth

    final = {"status": "complete", "two_step": {"challenge": "ch-1", "expires_in": 300}}
    recorder = Recorder(final=final, pending=0)
    prompt = _prompt(qtbot, recorder, [])
    prompt.saml_button.click()
    qtbot.waitUntil(prompt.in_code_step, timeout=5000)
    assert not prompt.saml_button.isVisibleTo(prompt)
    prompt.code.setText("123456")
    with qtbot.waitSignal(prompt.accepted, timeout=5000):
        prompt._choose("verify")
    assert recorder.calls[-1] == ("auth.login_code", {"challenge": "ch-1", "code": "123456"})
    assert auth.current_session() == "t0k-2"


def test_a_failed_saml_sign_in_goes_back_to_the_card(qtbot):
    final = {"status": "failed", "error": "The sign-in could not be verified."}
    recorder = Recorder(final=final, pending=0)
    prompt = _prompt(qtbot, recorder, [], oidc=OIDC)
    prompt.saml_button.click()
    qtbot.waitUntil(lambda: prompt.error.isVisibleTo(prompt), timeout=5000)
    assert "could not be verified" in prompt.error.text()
    assert prompt.saml_button.isVisibleTo(prompt)
    assert prompt.sso_button.isVisibleTo(prompt)
    assert prompt.saml_button.text() == "Sign in with Head Office IdP"


def test_cancelling_a_saml_sign_in_tells_the_recorder(qtbot):
    recorder = Recorder(pending=10**6)
    prompt = _prompt(qtbot, recorder, [])
    prompt.saml_button.click()
    qtbot.waitUntil(prompt.waiting_for_browser, timeout=5000)
    prompt.sso_cancel.click()
    assert not prompt.waiting_for_browser()
    qtbot.waitUntil(lambda: "auth.saml_cancel" in recorder.methods(), timeout=5000)
    assert "auth.oidc_cancel" not in recorder.methods()
    assert prompt.saml_button.isVisibleTo(prompt)


def test_only_an_https_idp_address_is_opened(qtbot):
    class Plain(Recorder):
        def __call__(self, method, params):
            if method == "auth.saml_begin":
                self.calls.append((method, dict(params)))
                return {"flow_id": "flow-1", "authorize_url": "http://idp.example.com/sso"}
            return super().__call__(method, params)

    recorder = Plain()
    opened: list = []
    prompt = _prompt(qtbot, recorder, opened)
    prompt.saml_button.click()
    qtbot.waitUntil(lambda: prompt.error.isVisibleTo(prompt), timeout=5000)
    assert opened == []
    assert "not HTTPS" in prompt.error.text()
    qtbot.waitUntil(lambda: "auth.saml_cancel" in recorder.methods(), timeout=5000)


def test_the_card_reads_saml_off_the_ui_thread(qtbot, monkeypatch):
    from neurowatch.dialogs.sign_in import SignInPrompt
    from neurowatch.ipc import sync_client

    class Client:
        def __init__(self, endpoint=None):
            pass

        def call(self, method, params):
            return {"enabled": True, "user": None, "saml": SAML}

    monkeypatch.setattr(sync_client, "SyncIpcClient", Client)
    prompt = SignInPrompt("tcp:127.0.0.1:9")
    qtbot.addWidget(prompt)
    qtbot.waitUntil(lambda: prompt.saml_button.isVisibleTo(prompt))
    assert prompt.saml_label() == "Head Office IdP"
    assert not prompt.sso_button.isVisibleTo(prompt)


SETTINGS = {
    "enabled": True,
    "label": "Head Office IdP",
    "sp_entity_id": "urn:neurowatch:recorder",
    "acs_port": 8485,
    "acs_url": "http://127.0.0.1:8485/saml/acs",
    "idp_entity_id": "https://idp.example.com/saml",
    "sso_url": "https://idp.example.com/sso",
    "idp_certificates": [PEM],
    "certificates": [
        {
            "subject": "idp.example.com",
            "fingerprint": "AB:CD",
            "key": "RSA 2048",
            "not_before": "2026-01-01T00:00:00Z",
            "not_after": "2028-01-01T00:00:00Z",
            "expired": False,
            "not_yet_valid": False,
        }
    ],
    "metadata_url": "",
    "ca_file": "",
    "fingerprint": "",
    "name_id_format": "",
    "username_attribute": "",
    "groups_attribute": "groups",
    "email_attribute": "email",
    "display_name_attribute": "displayName",
    "mappings": [
        {"group": "staff", "role": "viewer", "cameras": ["cam-1"]},
        {"group": "nvr-admins", "role": "admin", "cameras": []},
    ],
    "trust_provider_mfa": True,
    "max_session_secs": 43200,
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
        "saml": SETTINGS,
        "saml_users": [
            {
                "username": "saml:alice@example.com",
                "role": "viewer",
                "cameras": ["cam-1"],
                "two_step": False,
            },
        ],
        **more,
    }


def test_saml_settings_load_and_save(qtbot, monkeypatch):
    calls: list = []
    answers = {
        "accounts.get": _reply(),
        "accounts.saml.set": {"saml": {**SETTINGS, "label": "Branch IdP"}},
    }
    dialog = _users_dialog(qtbot, monkeypatch, answers, calls)
    qtbot.waitUntil(lambda: dialog.users.count() == 2)
    assert dialog.tabs.count() == 2
    assert dialog.tabs.tabText(1) == "SAML 2.0"
    assert dialog.users.item(1).text() == (
        "saml:alice@example.com · Viewer · Gate · SAML single sign-on"
    )
    dialog.users.setCurrentRow(1)
    assert not dialog.edit.isEnabled(), "roles come from the IdP's groups"
    assert dialog.remove.isEnabled()

    panel = dialog.saml
    assert panel.enabled.isChecked()
    assert panel.sp_entity_id.text() == "", "the default shows as the placeholder"
    assert panel.sp_entity() == "urn:neurowatch:recorder"
    assert panel.acs_port.value() == 8485
    assert panel.acs.isReadOnly()
    assert panel.acs.text() == "http://127.0.0.1:8485/saml/acs"
    assert panel.idp_entity_id.text() == "https://idp.example.com/saml"
    assert panel.certificates.toPlainText() == PEM
    assert "RSA 2048" in panel.certificate_info.text()
    assert panel.trust_mfa.isChecked()
    assert panel.max_session.value() == 720
    assert [m["group"] for m in panel.mapping_rows()] == ["staff", "nvr-admins"]

    panel.acs_port.setValue(0)
    assert panel.acs.text() == "http://127.0.0.1/saml/acs"
    panel.acs_port.setValue(9443)
    panel.label.setText("Branch IdP")
    panel.save.click()
    qtbot.waitUntil(lambda: "saved" in panel.result.text())
    method, params = calls[-1]
    assert method == "accounts.saml.set"
    sent = params["saml"]
    assert sent["label"] == "Branch IdP"
    assert sent["acs_port"] == 9443
    assert sent["idp_certificates"] == [PEM]
    assert sent["max_session_secs"] == 43200
    assert sent["mappings"][0] == {"group": "staff", "role": "viewer", "cameras": ["cam-1"]}


def test_saml_settings_are_checked_before_sending(qtbot, monkeypatch):
    dialog = _users_dialog(qtbot, monkeypatch, {"accounts.get": _reply()}, [])
    panel = dialog.saml
    qtbot.waitUntil(lambda: panel.idp_entity_id.text() != "")
    panel.sso_url.setText("http://idp.example.com/sso")
    assert "https://" in panel.changes()
    panel.sso_url.setText("https://idp.example.com/sso")
    panel.acs_port.setValue(80)
    assert "1024" in panel.changes()
    panel.acs_port.setValue(0)
    panel.add_mapping.click()
    assert panel.changes() == "Enter a group for every row, or remove the empty row."
    panel.remove_mapping.click()
    panel.groups_attribute.setText("")
    assert panel.changes()["groups_attribute"] == "groups"
    panel.use_entra.click()
    assert panel.groups_attribute.text() == (
        "http://schemas.microsoft.com/ws/2008/06/identity/claims/groups"
    )


def test_idp_metadata_is_imported_into_the_form_without_saving(qtbot, monkeypatch):
    found = {
        "ok": True,
        "entity_id": "https://new-idp.example.com/saml",
        "sso_url": "https://new-idp.example.com/sso",
        "idp_certificates": [PEM, PEM.replace("MIIB", "MIIC")],
        "certificates": SETTINGS["certificates"],
        "warnings": ["The IdP wants signed requests; NeuroWatch does not sign them."],
    }
    calls: list = []
    answers = {"accounts.get": _reply(), "accounts.saml.import_metadata": found}
    dialog = _users_dialog(qtbot, monkeypatch, answers, calls)
    panel = dialog.saml
    qtbot.waitUntil(lambda: panel.idp_entity_id.text() != "")
    panel.metadata_xml.setPlainText("<md:EntityDescriptor/>")
    panel.import_xml.click()
    qtbot.waitUntil(lambda: "Imported" in panel.result.text())
    method, params = calls[-1]
    assert (method, params) == (
        "accounts.saml.import_metadata",
        {"xml": "<md:EntityDescriptor/>"},
    )
    assert panel.idp_entity_id.text() == "https://new-idp.example.com/saml"
    assert panel.sso_url.text() == "https://new-idp.example.com/sso"
    assert panel.certificates.toPlainText().count("BEGIN CERTIFICATE") == 2
    assert "signed requests" in panel.result.text()
    assert not any(m == "accounts.saml.set" for m, _ in calls), "nothing saved"

    # From the IdP's address, with the trust settings.
    panel.metadata_url.setText("https://idp.example.com/metadata")
    panel.fingerprint.setText("AB:CD")
    before = len(calls)
    panel.import_url.click()
    qtbot.waitUntil(lambda: len(calls) > before)
    qtbot.waitUntil(lambda: panel.import_url.isEnabled())
    assert calls[-1][1] == {
        "url": "https://idp.example.com/metadata",
        "ca_file": "",
        "fingerprint": "AB:CD",
    }
    text, tone = panel.apply_metadata({"ok": False, "error": "cannot be reached"})
    assert tone == "error" and "cannot be reached" in text


def test_sp_metadata_and_addresses_are_copied(qtbot, monkeypatch):
    from PySide6.QtGui import QGuiApplication

    calls: list = []
    answers = {
        "accounts.get": _reply(),
        "accounts.saml.sp_metadata": {"xml": "<md:EntityDescriptor entityID='x'/>"},
    }
    dialog = _users_dialog(qtbot, monkeypatch, answers, calls)
    panel = dialog.saml
    qtbot.waitUntil(lambda: panel.idp_entity_id.text() != "")
    clipboard = QGuiApplication.clipboard()
    panel.copy_acs.click()
    assert clipboard.text() == "http://127.0.0.1:8485/saml/acs"
    panel.copy_entity.click()
    assert clipboard.text() == "urn:neurowatch:recorder"
    panel.copy_metadata.click()
    qtbot.waitUntil(lambda: "copied" in panel.result.text())
    assert clipboard.text() == "<md:EntityDescriptor entityID='x'/>"
    assert calls[-1][0] == "accounts.saml.sp_metadata"
    assert calls[-1][1]["saml"]["acs_port"] == 8485


def test_a_saml_test_shows_problems_and_certificates(qtbot, monkeypatch):
    found = {
        "ok": True,
        "errors": [],
        "warnings": ["The certificate 'idp.example.com' expires on 2027-01-20"],
        "certificates": SETTINGS["certificates"],
        "sp_entity_id": "urn:neurowatch:recorder",
        "acs_url": "http://127.0.0.1:8485/saml/acs",
        "metadata": None,
    }
    calls: list = []
    answers = {"accounts.get": _reply(), "accounts.saml.test": found}
    dialog = _users_dialog(qtbot, monkeypatch, answers, calls)
    panel = dialog.saml
    qtbot.waitUntil(lambda: panel.idp_entity_id.text() != "")
    panel.test.click()
    qtbot.waitUntil(lambda: "can be used" in panel.result.text())
    assert calls[-1][0] == "accounts.saml.test"
    assert "expires on" in panel.result.text()
    assert "http://127.0.0.1:8485/saml/acs" in panel.result.text()


def test_saml_test_summaries():
    from neurowatch.dialogs.saml_panel import test_summary

    assert test_summary({"ok": True, "warnings": []})[1] == "success"
    text, tone = test_summary({"ok": False, "errors": ["Add the IdP's signing certificate."]})
    assert tone == "error" and "signing certificate" in text
    text, tone = test_summary({"ok": True, "warnings": ["No fixed ACS port"]})
    assert tone == "warning" and "fixed ACS port" in text
    assert test_summary(RuntimeError("down"))[1] == "error"


def test_certificate_lines_say_when_one_expired():
    from neurowatch.dialogs.saml_panel import certificate_lines

    lines = certificate_lines([{**SETTINGS["certificates"][0], "expired": True}, "junk"])
    assert len(lines) == 1
    assert "EXPIRED" in lines[0] and "AB:CD" in lines[0]
    assert certificate_lines(None) == []


def test_older_recorders_show_no_saml_page(qtbot, monkeypatch):
    reply = {"enabled": False, "users": [{"username": "root", "role": "admin", "cameras": []}]}
    dialog = _users_dialog(qtbot, monkeypatch, {"accounts.get": reply}, [])
    qtbot.waitUntil(lambda: dialog.users.count() == 1)
    assert dialog.tabs.count() == 1


def test_a_saml_admin_is_not_the_local_admin_sign_in_needs():
    from neurowatch.dialogs.users_dialog import is_external_user, is_saml_user, user_summary

    user = {"username": "saml:dana", "role": "admin", "cameras": [], "source": "saml"}
    assert is_saml_user(user)
    assert is_external_user(user)
    assert user_summary(user, {}).endswith("· SAML single sign-on")


def test_saml_users_change_two_step_without_a_password(qtbot):
    from neurowatch.dialogs.two_step_dialog import TwoStepDialog
    from neurowatch.ipc import auth

    calls: list = []

    def ask(method, params):
        calls.append((method, dict(params)))
        return RuntimeError("stop here")

    user = {"username": "saml:alice", "role": "viewer", "two_step": False, "source": "saml"}
    auth.set_session("t0k", user)
    dialog = TwoStepDialog(ask=ask)
    qtbot.addWidget(dialog)
    assert not dialog.begin_password.isVisibleTo(dialog)
    dialog.turn_on.click()
    qtbot.waitUntil(lambda: bool(calls))
    assert calls[0] == ("auth.two_step_begin", {"token": "t0k"})
    qtbot.waitUntil(lambda: dialog.turn_on.isEnabled())


def test_saml_audit_entries_have_readable_names():
    from neurowatch.dialogs.audit_dialog import action_label

    assert action_label("saml_settings_changed") == "SAML settings changed"
    assert action_label("saml_session_ended") == "SAML session ended"
