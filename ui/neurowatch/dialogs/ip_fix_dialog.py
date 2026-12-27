"""Fix IP: move a camera found on another subnet onto the recorder's network.

The Add Camera dialog's search lists such a camera as "Wrong subnet". For
the camera families whose maker's discovery protocol can change the address
(``models.discovery.IP_FIX_FAMILIES``), this dialog shows exactly what will
be sent — the camera, its MAC address, its address now and the address it
will get (or DHCP) — and asks for the camera's admin password. Nothing is
sent until "Change Address" is clicked; the recorder then does the change in
the background (``camera.discovery.ip_fix``).
"""

from __future__ import annotations

from PySide6.QtCore import Qt
from PySide6.QtWidgets import (
    QButtonGroup,
    QDialog,
    QDialogButtonBox,
    QFormLayout,
    QHBoxLayout,
    QLabel,
    QLineEdit,
    QRadioButton,
    QWidget,
)

from neurowatch.models.discovery import Candidate, IpFixPlan, check_ip_fix
from neurowatch.theme import apply_dialog_theme, set_label_role, set_status_tone, style_button_box
from neurowatch.utils.forms import align_labels
from neurowatch.widgets.window_chrome import install_dialog_chrome


class IpFixDialog(QDialog):
    """Confirms one address change and collects the camera's password."""

    def __init__(self, plan: IpFixPlan, candidate: Candidate, parent: QWidget | None = None):
        super().__init__(parent)
        self._plan = plan
        self.setWindowTitle("Fix Camera Address")
        self.setMinimumWidth(480)
        apply_dialog_theme(self)
        layout = install_dialog_chrome(self, "Fix Camera Address")
        layout.setSpacing(10)

        camera = " ".join(p for p in (candidate.manufacturer, plan.model or candidate.model) if p)
        intro = QLabel(
            f"{camera or 'This camera'} ({plan.family}) is on {plan.current_address}, but this "
            f"recorder is on {plan.recorder_network}. NeuroWatch can give it an address on this "
            "recorder's network so it can be added."
        )
        intro.setWordWrap(True)
        layout.addWidget(intro)

        facts = QFormLayout()
        facts.setLabelAlignment(Qt.AlignmentFlag.AlignLeft)
        self.mac_label = QLabel(plan.mac)
        self.mac_label.setTextInteractionFlags(Qt.TextInteractionFlag.TextSelectableByMouse)
        facts.addRow("MAC address:", self.mac_label)
        facts.addRow("Address now:", QLabel(plan.current_address))
        layout.addLayout(facts)

        mode_row = QHBoxLayout()
        self.static_radio = QRadioButton("Fixed address")
        self.static_radio.setChecked(True)
        self.dhcp_radio = QRadioButton("Address from DHCP")
        self.dhcp_radio.setToolTip(
            "The camera asks this network's DHCP server (usually the router) for an address"
        )
        self.dhcp_radio.setVisible(plan.offers_dhcp)
        modes = QButtonGroup(self)
        modes.addButton(self.static_radio)
        modes.addButton(self.dhcp_radio)
        mode_row.addWidget(self.static_radio)
        mode_row.addWidget(self.dhcp_radio)
        mode_row.addStretch(1)
        layout.addLayout(mode_row)

        self._static_form = QWidget()
        form = QFormLayout(self._static_form)
        form.setContentsMargins(0, 0, 0, 0)
        self.address_edit = QLineEdit(plan.proposed_address)
        self.address_edit.setAccessibleName("New camera address")
        self.address_edit.setToolTip(
            "A free address on this recorder's network; NeuroWatch suggests one that no device "
            "answering on the network uses"
        )
        form.addRow("New address:", self.address_edit)
        self.mask_edit = QLineEdit(plan.subnet_mask)
        self.mask_edit.setAccessibleName("Subnet mask")
        form.addRow("Subnet mask:", self.mask_edit)
        self.gateway_edit = QLineEdit(plan.gateway)
        self.gateway_edit.setAccessibleName("Gateway")
        form.addRow("Gateway:", self.gateway_edit)
        layout.addWidget(self._static_form)

        login = QFormLayout()
        self.user_edit = QLineEdit("admin")
        self.user_edit.setAccessibleName("Camera admin username")
        self.user_edit.setVisible(plan.asks_username)
        if plan.asks_username:
            login.addRow("Admin username:", self.user_edit)
        self.password_edit = QLineEdit()
        self.password_edit.setEchoMode(QLineEdit.EchoMode.Password)
        self.password_edit.setAccessibleName("Camera admin password")
        self.password_edit.setPlaceholderText("The camera's admin password")
        login.addRow("Admin password:", self.password_edit)
        layout.addLayout(login)
        align_labels(form, login)

        attempts = (
            f" NeuroWatch stops after {plan.max_attempts} refused password"
            f"{'s' if plan.max_attempts != 1 else ''} in ten minutes (camera checks count too), "
            "so the camera does not lock its account."
            if plan.max_attempts
            else ""
        )
        self.how_label = QLabel(f"{plan.how}{attempts}".strip())
        self.how_label.setWordWrap(True)
        set_label_role(self.how_label, "hint")
        layout.addWidget(self.how_label)

        self.error = QLabel()
        self.error.setWordWrap(True)
        set_status_tone(self.error, "error")
        self.error.hide()
        layout.addWidget(self.error)

        self._buttons = QDialogButtonBox(
            QDialogButtonBox.StandardButton.Ok | QDialogButtonBox.StandardButton.Cancel
        )
        self.change_button = self._buttons.button(QDialogButtonBox.StandardButton.Ok)
        self.change_button.setText("Change Address")
        self._buttons.accepted.connect(self.accept)
        self._buttons.rejected.connect(self.reject)
        style_button_box(self._buttons)
        layout.addWidget(self._buttons)

        for edit in (
            self.address_edit,
            self.mask_edit,
            self.gateway_edit,
            self.user_edit,
            self.password_edit,
        ):
            edit.textChanged.connect(self._check)
        self.static_radio.toggled.connect(self._check)
        self.password_edit.setFocus(Qt.FocusReason.OtherFocusReason)
        self._check()

    @property
    def mode(self) -> str:
        return "dhcp" if self.dhcp_radio.isChecked() and self._plan.offers_dhcp else "static"

    def problem(self) -> str | None:
        """Why the change cannot be sent yet, or None."""
        if self.mode == "static":
            problem = check_ip_fix(
                self.address_edit.text(), self.mask_edit.text(), self.gateway_edit.text()
            )
            if problem:
                return problem
        if self._plan.asks_username and not self.user_edit.text().strip():
            return "Enter the camera's admin username."
        if not self.password_edit.text():
            return "Enter the camera's admin password."
        return None

    def _check(self) -> bool:
        self._static_form.setVisible(self.mode == "static")
        problem = self.problem()
        # An empty password just started: nothing to say yet.
        self.error.setText(problem or "")
        self.error.setVisible(bool(problem) and problem != "Enter the camera's admin password.")
        self.change_button.setEnabled(problem is None)
        if problem is None:
            target = (
                "an address from DHCP" if self.mode == "dhcp" else self.address_edit.text().strip()
            )
            self.change_button.setToolTip(f"Send the change: MAC {self._plan.mac} → {target}")
        return problem is None

    def accept(self) -> None:
        if self._check():
            super().accept()

    def request(self) -> dict[str, str]:
        """The ``camera.discovery.ip_fix`` parameters, without the password
        (the worker adds it, encoded)."""
        params = {
            "candidate_id": self._plan.candidate_id,
            "confirm_mac": self._plan.mac,
            "mode": self.mode,
            "username": self.user_edit.text().strip() or "admin",
        }
        if self.mode == "static":
            params["address"] = self.address_edit.text().strip()
            params["subnet_mask"] = self.mask_edit.text().strip()
            params["gateway"] = self.gateway_edit.text().strip()
        return params

    def password(self) -> str:
        return self.password_edit.text()
