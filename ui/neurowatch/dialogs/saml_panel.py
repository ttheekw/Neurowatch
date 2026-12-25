"""SAML 2.0 single sign-on settings, a page of Users & Permissions
(``accounts.saml.set``, ``accounts.saml.test``, ``accounts.saml.import_metadata``,
``accounts.saml.sp_metadata``).

Nothing here is secret: the recorder signs no requests and keeps only the
IdP's public signing certificates. The IdP's metadata can be imported from
its address or pasted; importing fills the form, and nothing is kept until
Save. Saving checks everything on the recorder (for example that a local
admin exists, so someone can always sign in when the IdP cannot be reached).
"""

from __future__ import annotations

from typing import Any

from PySide6.QtCore import Qt
from PySide6.QtGui import QGuiApplication
from PySide6.QtWidgets import (
    QCheckBox,
    QFileDialog,
    QHBoxLayout,
    QLabel,
    QLineEdit,
    QPlainTextEdit,
    QPushButton,
    QScrollArea,
    QSpinBox,
    QVBoxLayout,
    QWidget,
)

from neurowatch.dialogs.directory_panel import MappingRows, Run
from neurowatch.theme import as_switch, set_button_variant, set_label_role, set_status_tone
from neurowatch.widgets.form_parts import settings_card, settings_form

DEFAULT_SP_ENTITY_ID = "urn:neurowatch:recorder"
DEFAULT_GROUPS_ATTRIBUTE = "groups"
DEFAULT_EMAIL_ATTRIBUTE = "email"
DEFAULT_DISPLAY_NAME_ATTRIBUTE = "displayName"
#: Microsoft Entra ID's groups claim (object IDs of the user's groups).
ENTRA_GROUPS_ATTRIBUTE = "http://schemas.microsoft.com/ws/2008/06/identity/claims/groups"
#: A port many admins register; 0 means any free port.
SUGGESTED_ACS_PORT = 8485
ACS_PATH = "/saml/acs"
DEFAULT_MAX_SESSION_MINUTES = 12 * 60
MIN_SESSION_MINUTES = 5
MAX_SESSION_MINUTES = 7 * 24 * 60
#: The AuthnContextClassRef values that count as the IdP's MFA.
MFA_CONTEXTS = (
    "urn:oasis:names:tc:SAML:2.0:ac:classes:TimeSyncToken",
    "urn:oasis:names:tc:SAML:2.0:ac:classes:MobileTwoFactorContract",
    "urn:oasis:names:tc:SAML:2.0:ac:classes:MobileTwoFactorUnregistered",
    "urn:oasis:names:tc:SAML:2.0:ac:classes:SmartcardPKI",
    "urn:oasis:names:tc:SAML:2.0:ac:classes:SoftwarePKI",
    "https://refeds.org/profile/mfa",
    "http://schemas.microsoft.com/claims/multipleauthn",
)
TRUST_MFA_HELP = (
    "On: when the IdP's assertion says it checked a second factor (its AuthnContextClassRef "
    "is TimeSyncToken, MobileTwoFactorContract, MobileTwoFactorUnregistered, SmartcardPKI, "
    "SoftwarePKI, the REFEDS MFA profile, or Microsoft's multipleauthn), no NeuroWatch "
    "two-step code is asked. Otherwise users who turned on two-step sign-in here give a code "
    "after the IdP."
)
ACS_HELP = (
    "Register the SP entity ID and this ACS address with the IdP (HTTP-POST binding), or "
    "give it the SP metadata. Most IdPs need the exact address: choose a fixed port. The "
    "browser must run on this computer, since the address is on 127.0.0.1."
)
ATTRIBUTES_HELP = (
    "The names of the assertion's attributes (a name or a URI; a friendly name works too). "
    f"Microsoft Entra ID sends groups as {ENTRA_GROUPS_ATTRIBUTE} (group object IDs). "
    "Leave the user name attribute empty to use the NameID."
)


def _text(value: object) -> str:
    return value if isinstance(value, str) else ""


def acs_url(port: int) -> str:
    """The ACS address for ``port`` (0: any free port, chosen at sign-in)."""
    return f"http://127.0.0.1:{port}{ACS_PATH}" if port else f"http://127.0.0.1{ACS_PATH}"


def certificate_lines(certificates: object) -> list[str]:
    """One line per certificate summary (``accounts.saml.*``'s
    ``certificates``)."""
    lines: list[str] = []
    for summary in certificates if isinstance(certificates, list) else []:
        if not isinstance(summary, dict):
            continue
        subject = _text(summary.get("subject")) or "no name"
        until = _text(summary.get("not_after"))[:10]
        note = ""
        if summary.get("expired") is True:
            note = " · EXPIRED"
        elif summary.get("not_yet_valid") is True:
            note = " · not valid yet"
        fingerprint = _text(summary.get("fingerprint"))
        lines.append(
            f"{subject} · {_text(summary.get('key'))} · until {until}{note}"
            + (f"\nSHA-256 {fingerprint}" if fingerprint else "")
        )
    return lines


def _copy(text: str) -> None:
    clipboard = QGuiApplication.clipboard()
    if clipboard is not None:
        clipboard.setText(text)


class SamlPanel(MappingRows, QWidget):
    """Every SAML setting, the group mappings, metadata import and export,
    and a test."""

    def __init__(self, cameras: list[tuple[str, str]], run: Run) -> None:
        super().__init__()
        self._cameras = cameras
        self._run = run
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

        title = QLabel("SAML 2.0")
        title.setObjectName("settingsPageTitle")
        layout.addWidget(title)
        intro = QLabel(
            "Let people sign in with your organization's SAML 2.0 identity provider (for "
            "example Microsoft Entra ID, AD FS, Okta, Keycloak or Shibboleth) in their "
            "browser. Their groups decide their role here. Local accounts keep working, and "
            "at least one local admin is needed, so you can still sign in when the IdP "
            "cannot be reached."
        )
        intro.setWordWrap(True)
        set_label_role(intro, "hint")
        layout.addWidget(intro)
        self.enabled = as_switch(QCheckBox("Allow sign-in with SAML 2.0"))
        layout.addWidget(self.enabled)
        names_card, names_box, _ = settings_card(
            "Sign-in",
            "What the sign-in window calls this provider.",
        )
        layout.addWidget(names_card)
        names = settings_form(names_box)
        self.label = QLineEdit()
        self.label.setMaxLength(64)
        self.label.setPlaceholderText("SAML single sign-on")
        self.label.setAccessibleName("IdP name shown at sign-in")
        names.addRow("Name at sign-in", self.label)

        # --- this recorder (the SP) ---
        sp_card, sp_box, _ = settings_card(
            "This recorder (service provider)",
            "What to register with your identity provider.",
        )
        layout.addWidget(sp_card)
        sp = settings_form(sp_box)
        self.sp_entity_id = QLineEdit()
        self.sp_entity_id.setPlaceholderText(DEFAULT_SP_ENTITY_ID)
        self.sp_entity_id.setAccessibleName("SP entity ID")
        self.copy_entity = QPushButton("Copy")
        self.copy_entity.setAccessibleName("Copy the SP entity ID")
        self.copy_entity.clicked.connect(lambda: _copy(self.sp_entity()))
        sp.addRow("SP entity ID", self._row(self.sp_entity_id, self.copy_entity))
        self.acs_port = QSpinBox()
        self.acs_port.setRange(0, 65535)
        self.acs_port.setSpecialValueText("Any free port")
        self.acs_port.setAccessibleName("Fixed ACS port")
        self.acs_port.valueChanged.connect(self._sync_acs)
        sp.addRow("ACS port", self.acs_port)
        self.acs = QLineEdit(acs_url(0))
        self.acs.setReadOnly(True)
        self.acs.setAccessibleName("ACS address to register with the IdP")
        self.copy_acs = QPushButton("Copy")
        self.copy_acs.setAccessibleName("Copy the ACS address")
        self.copy_acs.clicked.connect(lambda: _copy(self.acs.text()))
        sp.addRow("ACS address", self._row(self.acs, self.copy_acs))
        acs_help = QLabel(ACS_HELP)
        acs_help.setWordWrap(True)
        set_label_role(acs_help, "hint")
        sp.addRow("", acs_help)
        self.copy_metadata = QPushButton("Copy SP Metadata XML")
        self.copy_metadata.clicked.connect(self._copy_sp_metadata)
        sp.addRow("", self._row(self.copy_metadata))

        # --- the IdP ---
        idp_card, idp_box, _ = settings_card(
            "Identity provider",
            "Import its metadata, or enter its details yourself.",
        )
        layout.addWidget(idp_card)
        idp = settings_form(idp_box)
        self.metadata_url = QLineEdit()
        self.metadata_url.setPlaceholderText("https://idp.example.com/metadata")
        self.metadata_url.setAccessibleName("IdP metadata address")
        self.import_url = QPushButton("Import")
        self.import_url.setAccessibleName("Import the IdP metadata from its address")
        self.import_url.clicked.connect(self._import_url)
        idp.addRow("IdP metadata URL", self._row(self.metadata_url, self.import_url))
        self.metadata_xml = QPlainTextEdit()
        self.metadata_xml.setPlaceholderText("Or paste the IdP's metadata XML here")
        self.metadata_xml.setAccessibleName("Pasted IdP metadata XML")
        self.metadata_xml.setFixedHeight(70)
        idp.addRow("IdP metadata XML", self.metadata_xml)
        self.import_xml = QPushButton("Import Pasted XML")
        self.import_xml.clicked.connect(self._import_xml)
        idp.addRow("", self._row(self.import_xml))
        self.idp_entity_id = QLineEdit()
        self.idp_entity_id.setPlaceholderText("https://idp.example.com/saml")
        self.idp_entity_id.setAccessibleName("IdP entity ID")
        idp.addRow("IdP entity ID", self.idp_entity_id)
        self.sso_url = QLineEdit()
        self.sso_url.setPlaceholderText("https://idp.example.com/sso (HTTP-Redirect)")
        self.sso_url.setAccessibleName("IdP sign-in address")
        idp.addRow("SSO URL", self.sso_url)
        self.certificates = QPlainTextEdit()
        self.certificates.setPlaceholderText(
            "-----BEGIN CERTIFICATE-----\n…\n-----END CERTIFICATE-----\n"
            "(several during a certificate rotation)"
        )
        self.certificates.setAccessibleName("IdP signing certificates (PEM)")
        self.certificates.setFixedHeight(110)
        idp.addRow("Signing certificates", self.certificates)
        self.certificate_info = QLabel()
        self.certificate_info.setWordWrap(True)
        self.certificate_info.setTextInteractionFlags(Qt.TextInteractionFlag.TextSelectableByMouse)
        set_label_role(self.certificate_info, "hint")
        idp.addRow("", self.certificate_info)
        ca_row = QHBoxLayout()
        ca_row.setSpacing(8)
        self.ca_file = QLineEdit()
        self.ca_file.setPlaceholderText("optional: the metadata address's CA certificate (PEM)")
        self.ca_file.setAccessibleName("CA certificate file")
        browse = QPushButton("Browse…")
        browse.clicked.connect(self._browse_ca)
        ca_row.addWidget(self.ca_file, 1)
        ca_row.addWidget(browse)
        idp.addRow("CA certificate", ca_row)
        self.fingerprint = QLineEdit()
        self.fingerprint.setPlaceholderText(
            "optional: SHA-256 of the metadata address's certificate"
        )
        self.fingerprint.setAccessibleName("Certificate fingerprint")
        idp.addRow("Fingerprint", self.fingerprint)

        # --- attributes ---
        attributes_card, attributes_box, _ = settings_card(
            "Attributes",
            "Where the user name, groups and email are in the sign-in answer.",
        )
        layout.addWidget(attributes_card)
        attributes = settings_form(attributes_box)
        self.username_attribute = QLineEdit()
        self.username_attribute.setPlaceholderText("empty: the NameID")
        self.username_attribute.setAccessibleName("User name attribute")
        attributes.addRow("User name", self.username_attribute)
        self.groups_attribute = QLineEdit()
        self.groups_attribute.setPlaceholderText(DEFAULT_GROUPS_ATTRIBUTE)
        self.groups_attribute.setAccessibleName("Groups attribute")
        self.use_entra = QPushButton("Entra ID")
        self.use_entra.setToolTip(ENTRA_GROUPS_ATTRIBUTE)
        self.use_entra.setAccessibleName("Use Microsoft Entra ID's groups attribute")
        self.use_entra.clicked.connect(
            lambda: self.groups_attribute.setText(ENTRA_GROUPS_ATTRIBUTE)
        )
        attributes.addRow("Groups", self._row(self.groups_attribute, self.use_entra))
        self.email_attribute = QLineEdit()
        self.email_attribute.setPlaceholderText(DEFAULT_EMAIL_ATTRIBUTE)
        self.email_attribute.setAccessibleName("Email attribute")
        attributes.addRow("Email", self.email_attribute)
        self.display_name_attribute = QLineEdit()
        self.display_name_attribute.setPlaceholderText(DEFAULT_DISPLAY_NAME_ATTRIBUTE)
        self.display_name_attribute.setAccessibleName("Display name attribute")
        attributes.addRow("Display name", self.display_name_attribute)
        attributes_help = QLabel(ATTRIBUTES_HELP)
        attributes_help.setWordWrap(True)
        set_label_role(attributes_help, "hint")
        attributes.addRow("", attributes_help)

        self._build_mappings(
            layout,
            "A group as the IdP sends it in the groups attribute (a name, or an ID such as "
            "Entra ID's object IDs). Of a user's groups listed here, the highest role wins; "
            "groups with that role add up their cameras. Without a listed group, nobody signs "
            "in.",
        )

        more_card, more_box, _ = settings_card(
            "Signed-in users",
            "How SAML users stay signed in.",
        )
        layout.addWidget(more_card)
        more = settings_form(more_box)
        self.trust_mfa = QCheckBox("Trust provider MFA")
        self.trust_mfa.setToolTip(TRUST_MFA_HELP)
        more.addRow("", self.trust_mfa)
        trust_help = QLabel(TRUST_MFA_HELP)
        trust_help.setWordWrap(True)
        set_label_role(trust_help, "hint")
        more.addRow("", trust_help)
        self.max_session = QSpinBox()
        self.max_session.setRange(MIN_SESSION_MINUTES, MAX_SESSION_MINUTES)
        self.max_session.setSuffix(" min")
        self.max_session.setValue(DEFAULT_MAX_SESSION_MINUTES)
        self.max_session.setAccessibleName("Longest session")
        self.max_session.setToolTip(
            "A SAML session ends after this long, or sooner when the IdP's session ends "
            "(its SessionNotOnOrAfter)."
        )
        more.addRow("Longest session", self.max_session)

        test_row = QHBoxLayout()
        test_row.setSpacing(8)
        test_row.addStretch(1)
        self.test = QPushButton("Test Settings")
        self.test.clicked.connect(self._test)
        test_row.addWidget(self.test)
        layout.addLayout(test_row)
        self.result = QLabel()
        self.result.setWordWrap(True)
        self.result.setTextInteractionFlags(Qt.TextInteractionFlag.TextSelectableByMouse)
        layout.addWidget(self.result)

        save_row = QHBoxLayout()
        save_row.addStretch(1)
        self.save = QPushButton("Save SAML Settings")
        set_button_variant(self.save, "primary")
        self.save.clicked.connect(self._save)
        save_row.addWidget(self.save)
        layout.addLayout(save_row)
        layout.addStretch(1)
        self._sync()
        self.load({})

    @staticmethod
    def _row(*widgets: QWidget) -> QHBoxLayout:
        row = QHBoxLayout()
        row.setSpacing(8)
        for index, widget in enumerate(widgets):
            row.addWidget(widget, 1 if index == 0 and len(widgets) > 1 else 0)
        if len(widgets) == 1:
            row.addStretch(1)
        return row

    # --- loading and reading ----------------------------------------------

    def load(self, saml: dict[str, Any]) -> None:
        """Show the recorder's settings (``accounts.get``'s ``saml``)."""
        self.enabled.setChecked(saml.get("enabled") is True)
        self.label.setText(_text(saml.get("label")))
        entity = _text(saml.get("sp_entity_id"))
        self.sp_entity_id.setText("" if entity == DEFAULT_SP_ENTITY_ID else entity)
        port = saml.get("acs_port")
        self.acs_port.setValue(port if isinstance(port, int) and 0 <= port <= 65535 else 0)
        self._sync_acs()
        self.metadata_url.setText(_text(saml.get("metadata_url")))
        self.metadata_xml.clear()
        self.idp_entity_id.setText(_text(saml.get("idp_entity_id")))
        self.sso_url.setText(_text(saml.get("sso_url")))
        pems = saml.get("idp_certificates")
        self.certificates.setPlainText(
            "".join(p for p in pems if isinstance(p, str)) if isinstance(pems, list) else ""
        )
        self.certificate_info.setText("\n".join(certificate_lines(saml.get("certificates"))))
        self.ca_file.setText(_text(saml.get("ca_file")))
        self.fingerprint.setText(_text(saml.get("fingerprint")))
        self.username_attribute.setText(_text(saml.get("username_attribute")))
        self.groups_attribute.setText(
            _text(saml.get("groups_attribute")) or DEFAULT_GROUPS_ATTRIBUTE
        )
        self.email_attribute.setText(_text(saml.get("email_attribute")) or DEFAULT_EMAIL_ATTRIBUTE)
        self.display_name_attribute.setText(
            _text(saml.get("display_name_attribute")) or DEFAULT_DISPLAY_NAME_ATTRIBUTE
        )
        self.trust_mfa.setChecked(saml.get("trust_provider_mfa") is not False)
        seconds = saml.get("max_session_secs")
        minutes = seconds // 60 if isinstance(seconds, int) else DEFAULT_MAX_SESSION_MINUTES
        self.max_session.setValue(max(MIN_SESSION_MINUTES, min(MAX_SESSION_MINUTES, minutes)))
        self.load_mappings(saml.get("mappings"))

    def sp_entity(self) -> str:
        return self.sp_entity_id.text().strip() or DEFAULT_SP_ENTITY_ID

    def _sync_acs(self) -> None:
        self.acs.setText(acs_url(self.acs_port.value()))

    def changes(self) -> dict[str, Any] | str:
        """``accounts.saml.set``'s ``saml``, or what is wrong."""
        mappings = self.mapping_rows()
        if any(not m["group"] for m in mappings):
            return "Enter a group for every row, or remove the empty row."
        for field, what in (
            (self.sso_url, "The SSO URL"),
            (self.metadata_url, "The IdP metadata URL"),
        ):
            value = field.text().strip()
            if value and not value.lower().startswith("https://"):
                return f"{what} must start with https://."
        port = self.acs_port.value()
        if 0 < port < 1024:
            return "Use a fixed ACS port from 1024 to 65535, or any free port."
        return {
            "enabled": self.enabled.isChecked(),
            "label": self.label.text().strip(),
            "sp_entity_id": self.sp_entity(),
            "acs_port": port,
            "metadata_url": self.metadata_url.text().strip(),
            "idp_entity_id": self.idp_entity_id.text().strip(),
            "sso_url": self.sso_url.text().strip(),
            "idp_certificates": [self.certificates.toPlainText()]
            if self.certificates.toPlainText().strip()
            else [],
            "ca_file": self.ca_file.text().strip(),
            "fingerprint": self.fingerprint.text().strip(),
            "username_attribute": self.username_attribute.text().strip(),
            "groups_attribute": self.groups_attribute.text().strip() or DEFAULT_GROUPS_ATTRIBUTE,
            "email_attribute": self.email_attribute.text().strip() or DEFAULT_EMAIL_ATTRIBUTE,
            "display_name_attribute": self.display_name_attribute.text().strip()
            or DEFAULT_DISPLAY_NAME_ATTRIBUTE,
            "mappings": mappings,
            "trust_provider_mfa": self.trust_mfa.isChecked(),
            "max_session_secs": self.max_session.value() * 60,
        }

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

    def _copy_sp_metadata(self) -> None:
        changes = self.changes()
        if isinstance(changes, str):
            self._show(changes, "error")
            return
        self.copy_metadata.setEnabled(False)

        def done(result: object) -> None:
            self.copy_metadata.setEnabled(True)
            xml = result.get("xml") if isinstance(result, dict) else None
            if isinstance(xml, str) and xml:
                _copy(xml)
                self._show("SP metadata copied: give it to the IdP's admin.", "success")
            else:
                self._show(f"Could not make the SP metadata: {result}", "error")

        self._run("accounts.saml.sp_metadata", {"saml": changes}, done)

    def _import_url(self) -> None:
        url = self.metadata_url.text().strip()
        if not url.lower().startswith("https://"):
            self._show("Enter the IdP metadata URL (https://…) first.", "error")
            return
        params = {
            "url": url,
            "ca_file": self.ca_file.text().strip(),
            "fingerprint": self.fingerprint.text().strip(),
        }
        self._import(params, self.import_url)

    def _import_xml(self) -> None:
        xml = self.metadata_xml.toPlainText().strip()
        if not xml:
            self._show("Paste the IdP's metadata XML first.", "error")
            return
        self._import({"xml": xml}, self.import_xml)

    def _import(self, params: dict[str, Any], button: QPushButton) -> None:
        button.setEnabled(False)
        self._show("Reading the IdP metadata…", "muted")

        def done(result: object) -> None:
            button.setEnabled(True)
            self._show(*self.apply_metadata(result))

        self._run("accounts.saml.import_metadata", params, done)

    def apply_metadata(self, result: object) -> tuple[str, str]:
        """Fill the IdP's fields from an ``accounts.saml.import_metadata``
        answer; what to say, and its tone. Nothing is saved."""
        if not isinstance(result, dict):
            return f"Could not import the metadata: {result}", "error"
        if result.get("ok") is not True:
            return f"Could not import the metadata: {result.get('error') or 'no answer'}", "error"
        self.idp_entity_id.setText(_text(result.get("entity_id")))
        sso = _text(result.get("sso_url"))
        if sso:
            self.sso_url.setText(sso)
        pems = [p for p in result.get("idp_certificates") or [] if isinstance(p, str)]
        if pems:
            self.certificates.setPlainText("".join(pems))
        self.certificate_info.setText("\n".join(certificate_lines(result.get("certificates"))))
        self.metadata_xml.clear()
        lines = [
            f"Imported the IdP {_text(result.get('entity_id'))}: {len(pems)} signing "
            "certificate(s). Check the fields, then save."
        ]
        warnings = [w for w in result.get("warnings") or [] if isinstance(w, str)]
        lines.extend(warnings)
        return "\n".join(lines), "warning" if warnings else "success"

    def _save(self) -> None:
        changes = self.changes()
        if isinstance(changes, str):
            self._show(changes, "error")
            return
        self.save.setEnabled(False)

        def done(result: object) -> None:
            self.save.setEnabled(True)
            saml = result.get("saml") if isinstance(result, dict) else None
            if isinstance(saml, dict):
                self.saved = saml
                self.load(saml)
                self._show("SAML settings saved.", "success")
            else:
                self._show(f"Not saved: {result}", "error")

        self._run("accounts.saml.set", {"saml": changes}, done)

    def _test(self) -> None:
        changes = self.changes()
        if isinstance(changes, str):
            self._show(changes, "error")
            return
        self.test.setEnabled(False)
        self._show("Testing…", "muted")

        def done(result: object) -> None:
            self.test.setEnabled(True)
            self._show(*test_summary(result))

        self._run("accounts.saml.test", {"saml": changes}, done)


def test_summary(result: object) -> tuple[str, str]:
    """What an ``accounts.saml.test`` answer means, and its tone."""
    if not isinstance(result, dict):
        return f"Test failed: {result}", "error"
    errors = [e for e in result.get("errors") or [] if isinstance(e, str)]
    warnings = [w for w in result.get("warnings") or [] if isinstance(w, str)]
    lines: list[str] = []
    if result.get("ok") is True:
        lines.append("The settings can be used for sign-in.")
    else:
        lines.append("Not ready for sign-in:")
        lines.extend(errors or [_text(result.get("error")) or "no answer"])
    lines.append(f"SP entity ID: {_text(result.get('sp_entity_id'))}")
    lines.append(f"ACS address: {_text(result.get('acs_url'))}")
    lines.extend(certificate_lines(result.get("certificates")))
    metadata = result.get("metadata")
    if isinstance(metadata, dict) and metadata.get("reachable") is True:
        lines.append("IdP metadata: reached")
    lines.extend(warnings)
    if result.get("ok") is not True:
        return "\n".join(lines), "error"
    return "\n".join(lines), "warning" if warnings else "success"
