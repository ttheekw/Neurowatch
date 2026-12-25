"""Single sign-on (OpenID Connect) settings, a page of Users & Permissions
(``accounts.oidc.set``, ``accounts.oidc.test``).

The recorder keeps the client secret sealed and never sends it back: the
panel only learns whether one is stored, sends a secret only when the admin
types a new one, and can clear it (a public client, which PKCE protects).
Saving checks everything on the recorder (for example that a local admin
exists, so someone can always sign in when the provider cannot be reached).
"""

from __future__ import annotations

from typing import Any

from PySide6.QtCore import Qt
from PySide6.QtWidgets import (
    QCheckBox,
    QFileDialog,
    QHBoxLayout,
    QLabel,
    QLineEdit,
    QPushButton,
    QScrollArea,
    QSpinBox,
    QVBoxLayout,
    QWidget,
)

from neurowatch.dialogs.directory_panel import (
    DEFAULT_RECHECK_MINUTES,
    MAX_RECHECK_MINUTES,
    MappingRows,
    Run,
)
from neurowatch.theme import as_switch, set_button_variant, set_label_role, set_status_tone
from neurowatch.widgets.form_parts import settings_card, settings_form

DEFAULT_SCOPES = "openid profile email groups"
DEFAULT_GROUPS_CLAIM = "groups"
#: The address to register with the provider (any port: RFC 8252 loopback).
REDIRECT_HINT = "http://127.0.0.1/callback"
STORED_SECRET = "stored; leave empty to keep it"
TRUST_MFA_HELP = (
    "On: when the provider says the user passed its own MFA (the ID token's amr claim: mfa, "
    "otp, hwk, swk, fido, sms, totp or webauthn), no NeuroWatch two-step code is asked. "
    "Otherwise users who turned on two-step sign-in here give a code after the provider."
)
REDIRECT_HELP = (
    "Register this redirect address with the provider, for a native or desktop app. "
    "NeuroWatch adds a free port when signing in, which providers allow for 127.0.0.1."
)


def _text(value: object) -> str:
    return value if isinstance(value, str) else ""


class OidcPanel(MappingRows, QWidget):
    """Every single sign-on setting, the group mappings, and a test."""

    def __init__(self, cameras: list[tuple[str, str]], run: Run) -> None:
        super().__init__()
        self._cameras = cameras
        self._run = run
        self._has_secret = False
        self.saved: dict[str, Any] | None = None

        outer = QVBoxLayout(self)
        outer.setContentsMargins(0, 0, 0, 0)
        scroll = QScrollArea()
        scroll.setWidgetResizable(True)
        scroll.setFrameShape(QScrollArea.Shape.NoFrame)
        outer.addWidget(scroll)
        body = QWidget()
        body.setObjectName("settingsPage")
        scroll.setWidget(body)
        layout = QVBoxLayout(body)
        layout.setContentsMargins(0, 0, 12, 0)
        layout.setSpacing(14)

        title = QLabel("Single sign-on (OpenID Connect)")
        title.setObjectName("settingsPageTitle")
        layout.addWidget(title)
        intro = QLabel(
            "Let people sign in with your organization's sign-in provider (OpenID Connect: "
            "for example Microsoft Entra ID, Okta, Keycloak or Google) in their browser. "
            "Their groups decide their role here. Local accounts keep working, and at least "
            "one local admin is needed, so you can still sign in when the provider cannot be "
            "reached."
        )
        intro.setWordWrap(True)
        set_label_role(intro, "hint")
        layout.addWidget(intro)
        self.enabled = as_switch(QCheckBox("Allow sign-in with single sign-on"))
        layout.addWidget(self.enabled)

        provider_card, provider_box, _ = settings_card(
            "Provider",
            "Your sign-in provider, and how NeuroWatch is registered with it.",
        )
        layout.addWidget(provider_card)
        provider = settings_form(provider_box)
        self.label = QLineEdit()
        self.label.setMaxLength(64)
        self.label.setPlaceholderText("Single sign-on")
        self.label.setAccessibleName("Provider name shown at sign-in")
        provider.addRow("Name at sign-in", self.label)
        self.issuer = QLineEdit()
        self.issuer.setPlaceholderText("https://login.example.com/realms/staff")
        self.issuer.setAccessibleName("Issuer address")
        provider.addRow("Issuer", self.issuer)
        self.client_id = QLineEdit()
        self.client_id.setAccessibleName("Client ID")
        provider.addRow("Client ID", self.client_id)
        self.client_secret = QLineEdit()
        self.client_secret.setEchoMode(QLineEdit.EchoMode.Password)
        self.client_secret.setAccessibleName("Client secret")
        provider.addRow("Client secret", self.client_secret)
        self.clear_secret = QCheckBox("Remove the stored secret (a public client)")
        self.clear_secret.toggled.connect(self._sync_secret)
        provider.addRow("", self.clear_secret)
        self.scopes = QLineEdit()
        self.scopes.setPlaceholderText(DEFAULT_SCOPES)
        self.scopes.setAccessibleName("Scopes")
        provider.addRow("Scopes", self.scopes)
        self.groups_claim = QLineEdit()
        self.groups_claim.setPlaceholderText(DEFAULT_GROUPS_CLAIM)
        self.groups_claim.setAccessibleName("Groups claim")
        provider.addRow("Groups claim", self.groups_claim)
        self.userinfo_groups = QCheckBox("Read groups from UserInfo when the ID token has none")
        provider.addRow("", self.userinfo_groups)
        ca_row = QHBoxLayout()
        ca_row.setSpacing(8)
        self.ca_file = QLineEdit()
        self.ca_file.setPlaceholderText("optional: the provider's CA certificate (PEM)")
        self.ca_file.setAccessibleName("CA certificate file")
        browse = QPushButton("Browse…")
        browse.clicked.connect(self._browse_ca)
        ca_row.addWidget(self.ca_file, 1)
        ca_row.addWidget(browse)
        provider.addRow("CA certificate", ca_row)
        self.fingerprint = QLineEdit()
        self.fingerprint.setPlaceholderText("optional: SHA-256 of the provider's certificate")
        self.fingerprint.setAccessibleName("Certificate fingerprint")
        provider.addRow("Fingerprint", self.fingerprint)
        self.redirect = QLineEdit(REDIRECT_HINT)
        self.redirect.setReadOnly(True)
        self.redirect.setAccessibleName("Redirect address to register with the provider")
        provider.addRow("Redirect address", self.redirect)
        redirect_help = QLabel(REDIRECT_HELP)
        redirect_help.setWordWrap(True)
        set_label_role(redirect_help, "hint")
        provider.addRow("", redirect_help)

        self._build_mappings(
            layout,
            "A group as the provider names it in the groups claim (a name, or an ID such as "
            "Entra ID's object IDs). Of a user's groups listed here, the highest role wins; "
            "groups with that role add up their cameras. Without a listed group, nobody signs "
            "in.",
        )

        more_card, more_box, _ = settings_card(
            "Signed-in users",
            "How single sign-on users stay signed in.",
        )
        layout.addWidget(more_card)
        more = settings_form(more_box)
        self.trust_mfa = QCheckBox("Trust the provider's MFA")
        self.trust_mfa.setToolTip(TRUST_MFA_HELP)
        more.addRow("", self.trust_mfa)
        trust_help = QLabel(TRUST_MFA_HELP)
        trust_help.setWordWrap(True)
        set_label_role(trust_help, "hint")
        more.addRow("", trust_help)
        self.recheck = QSpinBox()
        self.recheck.setRange(1, MAX_RECHECK_MINUTES)
        self.recheck.setSuffix(" min")
        self.recheck.setValue(DEFAULT_RECHECK_MINUTES)
        self.recheck.setAccessibleName("Check signed-in users again every")
        more.addRow("Check users again every", self.recheck)

        test_row = QHBoxLayout()
        test_row.setSpacing(8)
        test_row.addStretch(1)
        self.test = QPushButton("Test Connection")
        self.test.clicked.connect(self._test)
        test_row.addWidget(self.test)
        layout.addLayout(test_row)
        self.result = QLabel()
        self.result.setWordWrap(True)
        self.result.setTextInteractionFlags(Qt.TextInteractionFlag.TextSelectableByMouse)
        layout.addWidget(self.result)

        save_row = QHBoxLayout()
        save_row.addStretch(1)
        self.save = QPushButton("Save Single Sign-On Settings")
        set_button_variant(self.save, "primary")
        self.save.clicked.connect(self._save)
        save_row.addWidget(self.save)
        layout.addLayout(save_row)
        layout.addStretch(1)
        self._sync()
        self.load({})

    # --- loading and reading ----------------------------------------------

    def load(self, oidc: dict[str, Any]) -> None:
        """Show the recorder's settings (``accounts.get``'s ``oidc``)."""
        self.enabled.setChecked(oidc.get("enabled") is True)
        self.label.setText(_text(oidc.get("label")))
        self.issuer.setText(_text(oidc.get("issuer")))
        self.client_id.setText(_text(oidc.get("client_id")))
        scopes = oidc.get("scopes")
        self.scopes.setText(
            " ".join(s for s in scopes if isinstance(s, str))
            if isinstance(scopes, list)
            else DEFAULT_SCOPES
        )
        self.groups_claim.setText(_text(oidc.get("groups_claim")) or DEFAULT_GROUPS_CLAIM)
        self.userinfo_groups.setChecked(oidc.get("userinfo_groups") is not False)
        self.ca_file.setText(_text(oidc.get("ca_file")))
        self.fingerprint.setText(_text(oidc.get("fingerprint")))
        self.trust_mfa.setChecked(oidc.get("trust_provider_mfa") is not False)
        seconds = oidc.get("recheck_interval_secs")
        minutes = seconds // 60 if isinstance(seconds, int) else DEFAULT_RECHECK_MINUTES
        self.recheck.setValue(max(1, min(MAX_RECHECK_MINUTES, minutes)))
        redirect = oidc.get("redirect_uri")
        self.redirect.setText(redirect if isinstance(redirect, str) else REDIRECT_HINT)
        self._has_secret = oidc.get("has_client_secret") is True
        self.client_secret.clear()
        self.clear_secret.setChecked(False)
        self.clear_secret.setVisible(self._has_secret)
        self._sync_secret()
        self.load_mappings(oidc.get("mappings"))

    def _sync_secret(self) -> None:
        clearing = self.clear_secret.isChecked()
        self.client_secret.setEnabled(not clearing)
        if clearing:
            self.client_secret.clear()
        if self._has_secret and not clearing:
            placeholder = STORED_SECRET
        elif clearing:
            placeholder = "removed when saved"
        else:
            placeholder = "only for a confidential client"
        self.client_secret.setPlaceholderText(placeholder)

    def changes(self) -> dict[str, Any] | str:
        """``accounts.oidc.set``'s ``oidc``, or what is wrong. The client
        secret is sent only when one was typed."""
        mappings = self.mapping_rows()
        if any(not m["group"] for m in mappings):
            return "Enter a group for every row, or remove the empty row."
        issuer = self.issuer.text().strip()
        if issuer and not issuer.lower().startswith("https://"):
            return "The issuer address must start with https://."
        changes: dict[str, Any] = {
            "enabled": self.enabled.isChecked(),
            "label": self.label.text().strip(),
            "issuer": issuer,
            "client_id": self.client_id.text().strip(),
            "scopes": self.scopes.text().split() or DEFAULT_SCOPES.split(),
            "groups_claim": self.groups_claim.text().strip() or DEFAULT_GROUPS_CLAIM,
            "userinfo_groups": self.userinfo_groups.isChecked(),
            "ca_file": self.ca_file.text().strip(),
            "fingerprint": self.fingerprint.text().strip(),
            "mappings": mappings,
            "trust_provider_mfa": self.trust_mfa.isChecked(),
            "recheck_interval_secs": self.recheck.value() * 60,
        }
        if self.clear_secret.isChecked():
            changes["clear_client_secret"] = True
        elif self.client_secret.text():
            changes["client_secret"] = self.client_secret.text()
        return changes

    # --- actions ----------------------------------------------------------

    def _browse_ca(self) -> None:
        path, _ = QFileDialog.getOpenFileName(
            self, "CA certificate", "", "Certificates (*.pem *.crt *.cer);;All files (*)"
        )
        if path:
            self.ca_file.setText(path)

    def _show(self, text: str, tone: str) -> None:
        self.result.setText(text)
        set_status_tone(self.result, tone)

    def _save(self) -> None:
        changes = self.changes()
        if isinstance(changes, str):
            self._show(changes, "error")
            return
        self.save.setEnabled(False)

        def done(result: object) -> None:
            self.save.setEnabled(True)
            oidc = result.get("oidc") if isinstance(result, dict) else None
            if isinstance(oidc, dict):
                self.saved = oidc
                self.load(oidc)
                self._show("Single sign-on settings saved.", "success")
            else:
                self._show(f"Not saved: {result}", "error")

        self._run("accounts.oidc.set", {"oidc": changes}, done)

    def _test(self) -> None:
        changes = self.changes()
        if isinstance(changes, str):
            self._show(changes, "error")
            return
        # The test never sends a secret.
        changes.pop("client_secret", None)
        changes.pop("clear_client_secret", None)
        self.test.setEnabled(False)
        self._show("Testing…", "muted")

        def done(result: object) -> None:
            self.test.setEnabled(True)
            self._show(*test_summary(result))

        self._run("accounts.oidc.test", {"oidc": changes}, done)


def test_summary(result: object) -> tuple[str, str]:
    """What an ``accounts.oidc.test`` answer means, and its tone."""
    if not isinstance(result, dict):
        return f"Test failed: {result}", "error"
    if result.get("ok") is not True:
        return f"Test failed: {result.get('error') or 'no answer'}", "error"
    keys = result.get("jwks_keys")
    algs = [a for a in result.get("signing_algs") or [] if isinstance(a, str)]
    lines = [
        f"Found the provider: {_text(result.get('issuer'))}",
        f"Signing keys: {keys if isinstance(keys, int) else 0}"
        + (f" ({', '.join(algs)})" if algs else ""),
        "UserInfo: " + ("yes" if result.get("userinfo_endpoint") else "no"),
        f"Redirect address to register: {_text(result.get('redirect_uri')) or REDIRECT_HINT}",
    ]
    warnings = [w for w in result.get("warnings") or [] if isinstance(w, str)]
    lines.extend(warnings)
    return "\n".join(lines), "warning" if warnings else "success"
