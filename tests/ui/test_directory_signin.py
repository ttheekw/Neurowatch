"""Directory (LDAP / Active Directory) sign-in in the app: the sign-in card's
directory or local choice, and the directory settings in Users & Permissions."""

from __future__ import annotations

import pytest

DIRECTORY = {"enabled": True, "label": "Example AD", "local_fallback": True}


@pytest.fixture(autouse=True)
def _signed_out():
    from neurowatch.ipc import auth

    auth.set_session(None)
    yield
    auth.set_session(None)


def _recorder(calls: list):
    def ask(method, params):
        calls.append((method, dict(params)))
        user = {"username": params["username"], "role": "viewer", "cameras": []}
        return {"token": "t0k", "user": user}

    return ask


def test_the_card_is_unchanged_without_directory_sign_in(qtbot):
    from neurowatch.dialogs.sign_in import PASSWORD_NOTE, SignInPrompt

    calls: list = []
    prompt = SignInPrompt(ask=_recorder(calls))
    qtbot.addWidget(prompt)
    assert not prompt.source_toggle.isVisibleTo(prompt)
    assert prompt.detail_label.text() == PASSWORD_NOTE
    assert prompt.username.maxLength() == 32
    prompt.username.setText("guard")
    prompt.password.setText("password-1")
    with qtbot.waitSignal(prompt.accepted):
        prompt._choose("sign_in")
    assert calls == [
        ("auth.login", {"username": "guard", "password": "password-1", "two_step": True})
    ], "no auth_source for recorders without directory sign-in"


def test_directory_sign_in_is_the_default_with_a_local_account_beside_it(qtbot):
    from neurowatch.dialogs.sign_in import USE_DIRECTORY, USE_LOCAL, SignInPrompt

    calls: list = []
    prompt = SignInPrompt(ask=_recorder(calls), directory=DIRECTORY)
    qtbot.addWidget(prompt)
    assert prompt.source_toggle.isVisibleTo(prompt)
    assert prompt.source_toggle.text() == USE_LOCAL
    assert "Example AD" in prompt.detail_label.text()
    assert prompt.username.maxLength() == 256, "user principal names fit"
    prompt.username.setText("ann@example.com")
    prompt.password.setText("directory-pw")
    with qtbot.waitSignal(prompt.accepted):
        prompt._choose("sign_in")
    assert calls[-1][1]["auth_source"] == "directory"

    local = SignInPrompt(ask=_recorder(calls), directory=DIRECTORY)
    qtbot.addWidget(local)
    local.username.setText("a-very-long-directory-name@example.com")
    local.source_toggle.click()
    assert local.source() == "local"
    assert local.source_toggle.text() == USE_DIRECTORY
    assert local.username.maxLength() == 32 and local.username.text() == ""
    assert "Example AD" not in local.detail_label.text()
    local.username.setText("root")
    local.password.setText("root-password")
    with qtbot.waitSignal(local.accepted):
        local._choose("sign_in")
    assert calls[-1] == (
        "auth.login",
        {"username": "root", "password": "root-password", "two_step": True, "auth_source": "local"},
    )


def test_the_card_asks_the_recorder_off_the_ui_thread(qtbot, monkeypatch):
    from neurowatch.dialogs.sign_in import SignInPrompt
    from neurowatch.ipc import sync_client

    asked: list = []

    class Client:
        def __init__(self, endpoint=None):
            pass

        def call(self, method, params):
            asked.append(method)
            return {"enabled": True, "user": None, "directory": DIRECTORY}

    monkeypatch.setattr(sync_client, "SyncIpcClient", Client)
    prompt = SignInPrompt("tcp:127.0.0.1:9")
    qtbot.addWidget(prompt)
    qtbot.waitUntil(lambda: prompt.source_toggle.isVisibleTo(prompt))
    assert asked == ["auth.status"]
    assert prompt.source() == "directory"


def test_only_a_turned_on_directory_is_offered():
    from neurowatch.dialogs.sign_in import directory_of

    assert directory_of({"enabled": True, "user": None}) is None, "older recorder"
    assert directory_of({"directory": {"enabled": False, "local_fallback": True}}) is None
    assert directory_of({"directory": {"enabled": "yes"}}) is None
    assert directory_of(None) is None
    assert directory_of({"directory": DIRECTORY}) == DIRECTORY


def test_a_long_or_missing_directory_name_is_shown_shortly(qtbot):
    from neurowatch.dialogs.sign_in import SignInPrompt

    prompt = SignInPrompt(ask=_recorder([]), directory={"enabled": True, "label": "x" * 500})
    qtbot.addWidget(prompt)
    assert prompt.directory_label() == "x" * 64
    prompt.set_directory({"enabled": True})
    assert prompt.directory_label() == "directory"
    prompt.set_directory(None)
    assert not prompt.source_toggle.isVisibleTo(prompt) and prompt.source() is None


SETTINGS = {
    "enabled": True,
    "label": "Example AD",
    "url": "ldaps://dc.example.com",
    "starttls": False,
    "allow_insecure_ldap": False,
    "ca_file": "",
    "fingerprint": "",
    "base_dn": "DC=example,DC=com",
    "bind_dn": "CN=svc,DC=example,DC=com",
    "has_bind_password": True,
    "user_filter": "(&(objectCategory=person)(objectClass=user))",
    "username_attributes": ["sAMAccountName", "userPrincipalName"],
    "group_attribute": "memberOf",
    "nested_groups": False,
    "mappings": [
        {"group": "Guards", "role": "viewer", "cameras": ["cam-1"]},
        {"group": "Admins", "role": "admin", "cameras": []},
    ],
    "trust_directory_mfa": False,
    "recheck_interval_secs": 900,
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


def test_directory_settings_load_without_the_password_and_save_changes(qtbot, monkeypatch):
    reply = {
        "enabled": True,
        "users": [{"username": "root", "role": "admin", "cameras": []}],
        "directory": SETTINGS,
        "directory_users": [
            {
                "username": "directory:ann",
                "role": "viewer",
                "cameras": ["cam-1"],
                "two_step": True,
                "source": "directory",
            },
        ],
    }
    calls: list = []
    answers = {
        "accounts.get": reply,
        "accounts.set_directory": {"directory": {**SETTINGS, "label": "Head office"}},
    }
    dialog = _users_dialog(qtbot, monkeypatch, answers, calls)
    qtbot.waitUntil(lambda: dialog.users.count() == 2)
    assert dialog.tabs.count() == 2
    assert dialog.tabs.tabText(1) == "Directory (LDAP / Active Directory)"
    assert dialog.users.item(1).text() == (
        "directory:ann · Viewer · Gate · from the directory · Two-step on"
    )
    dialog.users.setCurrentRow(1)
    assert not dialog.edit.isEnabled(), "roles come from the directory's groups"
    assert dialog.remove.isEnabled() and dialog.reset_two_step.isEnabled()

    panel = dialog.directory
    assert panel.url.text() == "ldaps://dc.example.com"
    assert panel.bind_password.text() == ""
    assert "stored" in panel.bind_password.placeholderText()
    assert panel.recheck.value() == 15
    assert [m["group"] for m in panel.mapping_rows()] == ["Guards", "Admins"]
    changes = panel.changes()
    assert isinstance(changes, dict)
    assert "bind_password" not in changes, "kept unless a new one is typed"
    assert changes["recheck_interval_secs"] == 900
    assert changes["username_attributes"] == ["sAMAccountName", "userPrincipalName"]

    panel.label.setText("Head office")
    panel.bind_password.setText("new-service-pw")
    panel.save.click()
    qtbot.waitUntil(lambda: "saved" in panel.result.text())
    method, params = calls[-1]
    assert method == "accounts.set_directory"
    assert params["directory"]["label"] == "Head office"
    assert params["directory"]["bind_password"] == "new-service-pw"
    assert panel.bind_password.text() == "", "not kept in the form after saving"


def test_mappings_are_added_reordered_and_checked(qtbot, monkeypatch):
    calls: list = []
    reply = {"enabled": True, "users": [], "directory": SETTINGS, "directory_users": []}
    dialog = _users_dialog(qtbot, monkeypatch, {"accounts.get": reply}, calls)
    panel = dialog.directory
    qtbot.waitUntil(lambda: panel.mappings.rowCount() == 2)
    panel.add_mapping.click()
    assert panel.changes() == "Enter a group for every row, or remove the empty row."
    panel.mappings.item(2, 0).setText("CN=Supervisors,OU=Groups,DC=example,DC=com")
    role = panel.mappings.cellWidget(2, 1)
    role.setCurrentIndex(role.findData("operator"))
    panel.mappings.setCurrentCell(2, 0)
    panel.move_up.click()
    panel.move_up.click()
    assert [m["role"] for m in panel.mapping_rows()] == ["operator", "viewer", "admin"]
    assert panel.mapping_rows()[1]["cameras"] == ["cam-1"], "cameras move with their group"
    assert not panel.move_up.isEnabled()
    panel.remove_mapping.click()
    assert [m["group"] for m in panel.mapping_rows()] == ["Guards", "Admins"]


def test_unencrypted_ldap_shows_a_warning(qtbot, monkeypatch):
    reply = {"enabled": True, "users": [], "directory": SETTINGS, "directory_users": []}
    dialog = _users_dialog(qtbot, monkeypatch, {"accounts.get": reply}, [])
    panel = dialog.directory
    qtbot.waitUntil(lambda: panel.url.text() != "")
    assert panel.insecure_warning.isHidden()
    panel.allow_insecure.setChecked(True)
    assert not panel.insecure_warning.isHidden()
    assert "readable" in panel.insecure_warning.text()


def test_a_connection_test_shows_what_the_directory_said(qtbot, monkeypatch):
    reply = {"enabled": True, "users": [], "directory": SETTINGS, "directory_users": []}
    found = {
        "ok": True,
        "user": {
            "dn": "CN=Ann,OU=People,DC=example,DC=com",
            "login": "ann",
            "username": "directory:ann",
            "groups": ["CN=Guards,OU=Groups,DC=example,DC=com"],
            "disabled": False,
            "role": "viewer",
            "cameras": ["cam-1"],
        },
    }
    calls: list = []
    answers = {"accounts.get": reply, "accounts.test_directory": found}
    dialog = _users_dialog(qtbot, monkeypatch, answers, calls)
    panel = dialog.directory
    qtbot.waitUntil(lambda: panel.url.text() != "")
    panel.test_user.setText("ann")
    panel.test.click()
    qtbot.waitUntil(lambda: "Found ann" in panel.result.text())
    method, params = calls[-1]
    assert method == "accounts.test_directory" and params["username"] == "ann"
    assert "bind_password" not in params["directory"]
    assert "Role: Viewer · Gate" in panel.result.text()


def test_test_summaries():
    from neurowatch.dialogs.directory_panel import test_summary

    assert test_summary({"ok": True}, "", {})[1] == "success"
    text, tone = test_summary({"ok": False, "error": "The service account was refused"}, "", {})
    assert tone == "error" and "refused" in text
    unmapped = {
        "ok": True,
        "user": {
            "dn": "CN=C",
            "username": "directory:c",
            "groups": [],
            "disabled": False,
            "role": None,
            "cameras": [],
        },
    }
    text, tone = test_summary(unmapped, "c", {})
    assert tone == "warning" and "could not sign in" in text
    off = {"ok": True, "user": {**unmapped["user"], "disabled": True, "role": "viewer"}}
    assert "turned off" in test_summary(off, "c", {})[0]


def test_older_recorders_show_no_directory_page(qtbot, monkeypatch):
    reply = {"enabled": False, "users": [{"username": "root", "role": "admin", "cameras": []}]}
    dialog = _users_dialog(qtbot, monkeypatch, {"accounts.get": reply}, [])
    qtbot.waitUntil(lambda: dialog.users.count() == 1)
    assert dialog.tabs.count() == 1


def test_directory_audit_entries_have_readable_names():
    from neurowatch.dialogs.audit_dialog import action_label

    assert action_label("directory_settings_changed") == "Directory settings changed"
    assert action_label("directory_session_revoked") == "Directory session ended"
