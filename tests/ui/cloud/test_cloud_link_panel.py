from __future__ import annotations

import pytest
from PySide6.QtCore import Qt
from PySide6.QtGui import QGuiApplication

from neurowatch.cloud.link_panel import CloudLinkPanel

CODE = (
    "6ba7b811-9dad-11d1-80b4-00c04fd430c8."
    "6ba7b810-9dad-11d1-80b4-00c04fd430c8."
    "KFPtAkVSlNOLCOT1Rdp634jsz4foAMaBcKzXXZBPZi0"
)


FINGERPRINT = "ABCDE-FGHJK-MNPQR-STVWX"


class _FakeBackend:
    def __init__(self, status: dict | None = None) -> None:
        self.result: dict = dict(
            status or {"phase": "unlinked", "cloud_endpoint": "http://127.0.0.1:8000"}
        )
        self.calls: list[tuple[str, dict, float]] = []

    def __call__(self, method: str, params: dict, timeout: float) -> dict:
        self.calls.append((method, params, timeout))
        if method.startswith("cloud.devices."):
            return {"fingerprint": FINGERPRINT, "problem": None, "devices": [], "pairing": None}
        if method in ("cloud.begin", "cloud.confirm"):
            self.result["phase"] = "linked"
        return dict(self.result)

    def link_calls(self) -> list[tuple[str, dict, float]]:
        """The calls of linking itself (a linked panel also reads its devices
        and what the web portal may do)."""
        return [
            call for call in self.calls if not call[0].startswith(("cloud.devices.", "config."))
        ]


def test_link_button_links_in_one_step_and_says_success(app, qtbot):
    backend = _FakeBackend()
    dialog = CloudLinkPanel(rpc=backend)
    qtbot.addWidget(dialog)
    qtbot.waitUntil(lambda: dialog.link_button.isEnabled())

    dialog.code_edit.setText(CODE)
    dialog.name_edit.setText("Front office")
    dialog.link_button.click()
    qtbot.waitUntil(lambda: dialog.unlink_button.isEnabled())
    method, params, _ = backend.link_calls()[-1]
    assert (method, params) == (
        "cloud.begin",
        {"enrollment_code": CODE, "display_label": "Front office"},
    )
    assert [call[0] for call in backend.calls].count("cloud.confirm") == 0
    assert dialog.status_label.text().startswith("Success")
    assert not dialog.link_button.isEnabled()
    assert dialog.cloud_label.text() == "", "the cloud's address is not shown"


def test_link_button_finishes_a_link_that_stopped_after_the_claim(app, qtbot):
    backend = _FakeBackend({"phase": "awaiting_local_confirmation", "cloud_configured": True})
    dialog = CloudLinkPanel(rpc=backend)
    qtbot.addWidget(dialog)
    qtbot.waitUntil(lambda: dialog.link_button.isEnabled())
    assert not dialog.code_edit.isEnabled()

    dialog.link_button.click()
    qtbot.waitUntil(lambda: dialog.unlink_button.isEnabled())
    assert backend.link_calls()[-1][:2] == ("cloud.confirm", {})
    assert dialog.status_label.text().startswith("Success")


def test_invalid_link_code_is_reported_without_calling_the_backend(app, qtbot):
    backend = _FakeBackend()
    dialog = CloudLinkPanel(rpc=backend)
    qtbot.addWidget(dialog)
    qtbot.waitUntil(lambda: dialog.link_button.isEnabled())
    calls_before = len(backend.calls)

    dialog.code_edit.setText("not a code")
    dialog.name_edit.setText("Front office")
    dialog.link_button.click()

    assert len(backend.calls) == calls_before
    assert dialog.error_label.text()


def test_dialog_explains_an_unconfigured_cloud_instead_of_offering_to_link(app, qtbot):
    backend = _FakeBackend({"phase": "unlinked", "cloud_configured": False, "cloud_endpoint": None})
    dialog = CloudLinkPanel(rpc=backend)
    qtbot.addWidget(dialog)

    qtbot.waitUntil(lambda: "not set up" in dialog.status_label.text())

    assert not dialog.link_button.isEnabled()
    assert not dialog.code_edit.isEnabled()
    assert "not configured" in dialog.cloud_label.text().lower()
    for text in (dialog.status_label.text(), dialog.cloud_label.text(), dialog.error_label.text()):
        assert "NW_CLOUD" not in text


def test_dialog_asks_for_a_new_enrollment_code_when_the_old_one_expired(app, qtbot):
    backend = _FakeBackend(
        {
            "phase": "awaiting_local_confirmation",
            "pending_expired": True,
            "error": "enrollment_expired",
            "cloud_configured": True,
            "cloud_endpoint": "https://cloud.example.com",
        }
    )
    dialog = CloudLinkPanel(rpc=backend)
    qtbot.addWidget(dialog)

    qtbot.waitUntil(lambda: "new enrollment code" in dialog.status_label.text())

    assert dialog.link_button.isEnabled()
    assert dialog.code_edit.isEnabled()
    assert "example.com" not in dialog.cloud_label.text()


def test_the_panel_uses_the_theme_and_names_where_to_find_the_code(app, qtbot):
    dialog = CloudLinkPanel(rpc=_FakeBackend())
    qtbot.addWidget(dialog)
    assert dialog.link_button.property("variant") == "primary"
    assert dialog.unlink_button.property("variant") == "danger"
    # Where to find the code, in the portal's own words.
    texts = " ".join(label.text() for label in dialog.findChildren(type(dialog.status_label)))
    assert "Recorders → Create enrollment code" in texts


def test_the_panel_shows_the_clock_warning_only_when_there_is_one(app, qtbot):
    warning = "This computer's clock is 5 h 30 min ahead of NeuroWatch Cloud."
    backend = _FakeBackend(
        {
            "phase": "linked",
            "cloud_configured": True,
            "last_check_in": "2026-10-25T12:06:00Z",
            "clock_warning": warning,
        }
    )
    dialog = CloudLinkPanel(rpc=backend)
    qtbot.addWidget(dialog)
    qtbot.waitUntil(lambda: dialog.clock_label.text() == warning)
    assert not dialog.clock_label.isHidden()
    assert "2026-10-25T12:06:00Z" not in dialog.status_label.text()

    plain = CloudLinkPanel(rpc=_FakeBackend({"phase": "linked", "cloud_configured": True}))
    qtbot.addWidget(plain)
    qtbot.waitUntil(lambda: plain.unlink_button.isEnabled())
    assert plain.clock_label.isHidden()


class _ClockRefusingBackend(_FakeBackend):
    """Refuses the link as a computer with a wrong clock sees it; the status
    read afterwards carries the warning."""

    def __call__(self, method: str, params: dict, timeout: float) -> dict:
        self.calls.append((method, params, timeout))
        if method == "cloud.begin":
            self.result["clock_warning"] = "This computer's clock is 3 h ahead."
            raise RuntimeError(
                "invalid params: unsafe or invalid cloud configuration: the enrollment code "
                "has expired (codes last five minutes)"
            )
        return dict(self.result)


def test_a_failed_link_keeps_its_error_and_then_shows_the_clock_warning(app, qtbot):
    backend = _ClockRefusingBackend({"phase": "unlinked", "cloud_configured": True})
    dialog = CloudLinkPanel(rpc=backend)
    qtbot.addWidget(dialog)
    qtbot.waitUntil(lambda: dialog.link_button.isEnabled())

    dialog.code_edit.setText(CODE)
    dialog.name_edit.setText("Front office")
    dialog.link_button.click()

    qtbot.waitUntil(lambda: dialog.clock_label.text() == "This computer's clock is 3 h ahead.")
    assert [call[0] for call in backend.calls][-2:] == ["cloud.begin", "cloud.status"]
    assert "time zone" in dialog.error_label.text()


# ── Approved browsers and phones ──────────────────────────────────────────

SVG = (
    '<svg xmlns="http://www.w3.org/2000/svg" width="20" height="20">'
    '<rect width="20" height="20" fill="#ffffff"/><rect width="10" height="10" fill="#000000"/>'
    "</svg>"
)
LINKED_STATUS = {
    "phase": "linked",
    "cloud_configured": True,
    "fingerprint": FINGERPRINT,
    "devices": {"count": 2, "owners": 1, "problem": None},
}


def _device(device_id: str, **fields) -> dict:
    return {
        "device_id": device_id,
        "pub": "AAAA",
        "kind": "browser",
        "role": "viewer",
        "user_id": "user-1",
        "label": "",
        "added_at": 1_766_150_000,
        "added_by": {"origin": "local", "device_id": None, "user_id": None},
        "expires_at": None,
        "expired": False,
        **fields,
    }


class _DevicesBackend(_FakeBackend):
    """A linked recorder with an approved device list."""

    def __init__(self, devices: list[dict] | None = None, problem: str | None = None) -> None:
        super().__init__(dict(LINKED_STATUS))
        self.devices = list(devices or [])
        self.problem = problem
        self.pairing: dict | None = None
        self.fail: dict[str, Exception] = {}

    def __call__(self, method: str, params: dict, timeout: float) -> dict:
        self.calls.append((method, params, timeout))
        if method in self.fail:
            raise self.fail[method]
        if method == "cloud.devices.list":
            return {
                "fingerprint": FINGERPRINT,
                "list": "LIST",
                "seq": len(self.devices),
                "problem": self.problem,
                "devices": [dict(d) for d in self.devices],
                "pairing": self.pairing,
            }
        if method == "cloud.devices.pair_code":
            role = params.get("role") or "viewer"
            kind = params.get("kind") or "browser"
            self.pairing = {"role": role, "kind": kind, "failures": 0}
            return {
                "code": "ABCD-EFGH-JKMN-PQRS",
                "qr_url": "https://neurowatch.app/pair#v=2&n=node&k=key&s=secret",
                "qr_svg": SVG,
                "qr_terminal": "██\n██",
                "role": role,
                "kind": kind,
                "expires_in_secs": 600,
                "fingerprint": FINGERPRINT,
            }
        if method == "cloud.devices.pair_cancel":
            self.pairing = None
            return {"cancelled": True}
        if method == "cloud.devices.revoke":
            self.devices = [d for d in self.devices if d["device_id"] != params["device_id"]]
            return {"result": "applied", "device_id": params["device_id"]}
        if method == "cloud.devices.set_role":
            for device in self.devices:
                if device["device_id"] == params["device_id"]:
                    device["role"] = params["role"]
            return {"result": "applied", "device_id": params["device_id"], "role": params["role"]}
        if method == "cloud.devices.reset":
            self.devices, self.problem, self.pairing = [], None, None
            return {"seq": 0}
        return dict(self.result)

    def methods(self) -> list[str]:
        return [call[0] for call in self.calls]


def _panel(qtbot, backend: _DevicesBackend) -> CloudLinkPanel:
    panel = CloudLinkPanel(rpc=backend)
    qtbot.addWidget(panel)
    qtbot.waitUntil(lambda: "cloud.devices.list" in backend.methods() and not panel._busy)
    return panel


def _select(panel: CloudLinkPanel, device_id: str) -> None:
    table = panel.devices_table
    for row in range(table.rowCount()):
        if table.item(row, 0).data(Qt.ItemDataRole.UserRole) == device_id:
            table.selectRow(row)
            return
    raise AssertionError(f"{device_id} is not listed")


def _wait_idle(qtbot, panel: CloudLinkPanel, backend: _DevicesBackend, method: str) -> None:
    qtbot.waitUntil(lambda: method in backend.methods())
    qtbot.waitUntil(lambda: not panel._busy and backend.methods()[-1] == "cloud.devices.list")
    qtbot.waitUntil(lambda: not panel._busy)


def test_a_linked_panel_shows_the_fingerprint_and_the_approved_devices(app, qtbot):
    backend = _DevicesBackend(
        [
            _device("dev-owner", role="owner", label="Office laptop", user_id="ann"),
            _device(
                "dev-phone",
                kind="phone",
                role="viewer",
                user_id="bob",
                expires_at=1_766_000_000,
                expired=True,
            ),
            _device("dev-recovery", kind="recovery", role=None, user_id="ann"),
        ]
    )
    panel = _panel(qtbot, backend)

    assert not panel.devices_card.isHidden()
    assert panel.fingerprint_label.text() == FINGERPRINT
    assert not panel.fingerprint_row.isHidden()
    assert (
        panel.fingerprint_label.textInteractionFlags()
        & Qt.TextInteractionFlag.TextSelectableByMouse
    )
    panel.copy_fingerprint_button.click()
    assert QGuiApplication.clipboard().text() == FINGERPRINT

    table = panel.devices_table
    assert table.rowCount() == 3
    rows = {
        table.item(row, 0).data(Qt.ItemDataRole.UserRole): [
            table.item(row, column).text() for column in range(table.columnCount())
        ]
        for row in range(table.rowCount())
    }
    owner = rows["dev-owner"]
    assert owner[:4] == ["Office laptop", "Browser", "Owner", "ann"]
    assert owner[4] == "Active, never expires"
    assert owner[5].startswith("added 2025-12-") and owner[5].endswith(" at the recorder")
    phone = rows["dev-phone"]
    assert phone[:4] == ["Phone", "Phone", "Viewer", "bob"], "an unnamed device is named by kind"
    assert phone[4].startswith("Expired 2025-12-")
    assert rows["dev-recovery"][1:3] == ["Recovery key", "—"]
    assert panel.devices_empty_label.isHidden()
    assert panel.recovery_frame.isHidden()


def test_an_unlinked_panel_neither_shows_nor_reads_devices(app, qtbot):
    backend = _FakeBackend({"phase": "unlinked", "cloud_configured": True})
    panel = CloudLinkPanel(rpc=backend)
    qtbot.addWidget(panel)
    qtbot.waitUntil(lambda: panel.link_button.isEnabled())

    assert panel.devices_card.isHidden()
    assert panel.fingerprint_row.isHidden(), "no fingerprint reported"
    assert [call[0] for call in backend.calls] == ["cloud.status"]


def test_unlinking_hides_the_devices(app, qtbot, monkeypatch):
    from neurowatch.cloud import link_panel

    backend = _DevicesBackend([_device("dev-1", role="owner")])
    panel = _panel(qtbot, backend)
    monkeypatch.setattr(link_panel, "ask", lambda *_a, **_k: True)

    def unlink(method, params, timeout):
        if method == "cloud.unlink":
            backend.result["phase"] = "unlinked"
        return _DevicesBackend.__call__(backend, method, params, timeout)

    panel._rpc = unlink
    panel.unlink_button.click()
    qtbot.waitUntil(lambda: panel.devices_card.isHidden())
    assert panel.devices_table.rowCount() == 0
    assert panel.fingerprint_label.text() == FINGERPRINT, "the recorder keeps its fingerprint"


def test_the_pairing_role_defaults_to_owner_until_there_is_one(app, qtbot):
    empty = _panel(qtbot, _DevicesBackend())
    assert empty.pair_role.currentData() == "owner"
    assert empty.pair_kind.currentData() == "browser"
    assert not empty.devices_empty_label.isHidden()

    with_owner = _panel(qtbot, _DevicesBackend([_device("dev-1", role="owner")]))
    assert with_owner.pair_role.currentData() == "viewer"

    # An expired owner does not count; nor does a recovery key.
    expired = _panel(
        qtbot,
        _DevicesBackend([_device("dev-1", role="owner", expired=True, expires_at=1)]),
    )
    assert expired.pair_role.currentData() == "owner"


def test_a_pairing_code_shows_its_qr_code_code_and_details_and_can_be_cancelled(app, qtbot):
    backend = _DevicesBackend([_device("dev-1", role="owner")])
    panel = _panel(qtbot, backend)
    assert panel.pairing_frame.isHidden()

    panel.pair_role.setCurrentIndex(panel.pair_role.findData("admin"))
    panel.pair_role.activated.emit(panel.pair_role.currentIndex())
    panel.pair_kind.setCurrentIndex(panel.pair_kind.findData("phone"))
    panel.pair_button.click()
    qtbot.waitUntil(lambda: not panel.pairing_frame.isHidden())

    assert backend.calls[-1][:2] == ("cloud.devices.pair_code", {"role": "admin", "kind": "phone"})
    assert panel.pair_code_label.text() == "ABCD-EFGH-JKMN-PQRS"
    assert len(panel.pair_code_label.text().replace("-", "")) == 16
    assert (
        panel.pair_code_label.textInteractionFlags() & Qt.TextInteractionFlag.TextSelectableByMouse
    )
    pixmap = panel.qr_label.pixmap()
    assert not pixmap.isNull()
    assert pixmap.toImage().pixelColor(5, 5).black() > 200, "the SVG was drawn"
    details = panel.pair_details_label.text()
    assert "Role: Admin" in details and "Device: Phone" in details
    assert FINGERPRINT in details
    assert "10 minutes" in details
    assert panel._pairing_timer.isActive()

    panel.copy_code_button.click()
    assert QGuiApplication.clipboard().text() == "ABCD-EFGH-JKMN-PQRS"
    panel.copy_link_button.click()
    assert QGuiApplication.clipboard().text().startswith("https://neurowatch.app/pair#")

    # The list says a code is active, so a refresh keeps it shown.
    panel.refresh_button.click()
    qtbot.waitUntil(lambda: not panel._busy)
    assert not panel.pairing_frame.isHidden()
    assert panel.pair_role.currentData() == "admin", "a role the user chose is kept"

    panel.pair_cancel_button.click()
    _wait_idle(qtbot, panel, backend, "cloud.devices.pair_cancel")
    assert panel.pairing_frame.isHidden()
    assert panel.pair_code_label.text() == ""


def test_a_used_or_expired_pairing_code_is_no_longer_shown(app, qtbot):
    backend = _DevicesBackend()
    panel = _panel(qtbot, backend)
    panel.pair_button.click()
    qtbot.waitUntil(lambda: not panel.pairing_frame.isHidden())

    backend.pairing = None  # a browser used it
    panel.refresh_button.click()
    qtbot.waitUntil(lambda: panel.pairing_frame.isHidden())

    panel.pair_button.click()
    qtbot.waitUntil(lambda: not panel.pairing_frame.isHidden())
    backend.pairing = None
    panel._pairing_timer.timeout.emit()  # ten minutes later
    assert panel.pairing_frame.isHidden()
    qtbot.waitUntil(lambda: backend.methods()[-1] == "cloud.devices.list" and not panel._busy)


def test_removing_a_device_asks_first(app, qtbot, monkeypatch):
    from neurowatch.cloud import link_panel

    backend = _DevicesBackend(
        [_device("dev-1", role="owner", user_id="ann"), _device("dev-2", label="Tablet")]
    )
    panel = _panel(qtbot, backend)
    assert not panel.revoke_button.isEnabled(), "nothing selected"
    questions: list[str] = []
    answer = {"yes": False}

    def fake_ask(_parent, _title, text, **kwargs):
        questions.append(text)
        assert kwargs.get("destructive") is True
        return answer["yes"]

    monkeypatch.setattr(link_panel, "ask", fake_ask)
    _select(panel, "dev-2")
    assert panel.revoke_button.isEnabled()
    panel.revoke_button.click()
    assert "Tablet" in questions[-1]
    assert "cloud.devices.revoke" not in backend.methods()

    answer["yes"] = True
    panel.revoke_button.click()
    _wait_idle(qtbot, panel, backend, "cloud.devices.revoke")
    assert ("cloud.devices.revoke", {"device_id": "dev-2"}) in [c[:2] for c in backend.calls]
    assert panel.devices_table.rowCount() == 1


def test_changing_a_devices_role(app, qtbot):
    backend = _DevicesBackend(
        [_device("dev-1", role="owner"), _device("dev-2", role="viewer", user_id="bob")]
    )
    panel = _panel(qtbot, backend)
    assert not panel.set_role_button.isEnabled()

    _select(panel, "dev-2")
    assert panel.device_role.currentData() == "viewer", "starts at the device's role"
    panel.device_role.setCurrentIndex(panel.device_role.findData("admin"))
    panel.set_role_button.click()
    _wait_idle(qtbot, panel, backend, "cloud.devices.set_role")

    assert ("cloud.devices.set_role", {"device_id": "dev-2", "role": "admin"}) in [
        c[:2] for c in backend.calls
    ]
    _select(panel, "dev-2")
    row = panel.devices_table.currentRow()
    assert panel.devices_table.item(row, 2).text() == "Admin"


def test_a_recovery_key_or_expired_device_has_no_role_to_change(app, qtbot):
    backend = _DevicesBackend(
        [
            _device("dev-recovery", kind="recovery", role=None),
            _device("dev-old", expired=True, expires_at=1),
        ]
    )
    panel = _panel(qtbot, backend)
    _select(panel, "dev-recovery")
    assert not panel.set_role_button.isEnabled()
    assert panel.revoke_button.isEnabled()
    _select(panel, "dev-old")
    assert not panel.set_role_button.isEnabled()


def test_resetting_the_list_asks_and_warns_that_everything_is_paired_again(app, qtbot, monkeypatch):
    from neurowatch.cloud import link_panel

    backend = _DevicesBackend([_device("dev-1", role="owner")])
    panel = _panel(qtbot, backend)
    questions: list[tuple[str, str]] = []
    monkeypatch.setattr(
        link_panel,
        "ask",
        lambda _p, title, text, **_k: questions.append((title, text)) or False,
    )
    panel.reset_button.click()
    assert "cloud.devices.reset" not in backend.methods()
    assert "paired again" in questions[-1][1]

    monkeypatch.setattr(link_panel, "ask", lambda *_a, **_k: True)
    panel.reset_button.click()
    _wait_idle(qtbot, panel, backend, "cloud.devices.reset")
    assert panel.devices_table.rowCount() == 0
    assert panel.pair_role.currentData() == "owner", "the first device after a reset is an owner"


@pytest.mark.parametrize("problem", ["rolled_back", "damaged", "unavailable"])
def test_a_list_that_needs_a_reset_shows_a_banner_and_pauses_changes(
    app, qtbot, monkeypatch, problem
):
    from neurowatch.cloud import link_panel

    backend = _DevicesBackend([_device("dev-1", role="owner")], problem=problem)
    backend.result["devices"] = {"count": 1, "owners": 1, "problem": problem}
    panel = _panel(qtbot, backend)

    assert not panel.recovery_frame.isHidden()
    banner = panel.recovery_label.text()
    for words in ("settings", "camera management", "event", "plugin", "paused", "reset"):
        assert words in banner, words
    assert panel.recovery_reset_button.isEnabled()
    assert panel.recovery_reset_button.property("variant") == "danger"
    assert not panel.pair_button.isEnabled()
    _select(panel, "dev-1")
    assert not panel.revoke_button.isEnabled()
    assert not panel.set_role_button.isEnabled()

    monkeypatch.setattr(link_panel, "ask", lambda *_a, **_k: True)
    panel.recovery_reset_button.click()
    _wait_idle(qtbot, panel, backend, "cloud.devices.reset")
    assert panel.recovery_frame.isHidden()
    assert panel.pair_button.isEnabled()


def test_a_failed_device_action_is_shown_by_the_devices(app, qtbot):
    backend = _DevicesBackend([_device("dev-1", role="owner")])
    backend.fail["cloud.devices.pair_code"] = RuntimeError(
        "invalid params: the approved device list is rolled back; reset it first"
    )
    panel = _panel(qtbot, backend)
    panel.pair_button.click()

    qtbot.waitUntil(lambda: "Could not create a pairing code" in panel.devices_error_label.text())
    assert "reset it first" in panel.devices_error_label.text()
    assert panel.error_label.text() == "", "the link's own error line is left alone"
    assert panel.pairing_frame.isHidden()
    qtbot.waitUntil(lambda: backend.methods()[-1] == "cloud.devices.list" and not panel._busy)
    assert "reset it first" in panel.devices_error_label.text(), "the refresh keeps it"

    panel.pair_button.click()  # a new attempt clears it, then fails the same way
    qtbot.waitUntil(lambda: backend.methods()[-1] == "cloud.devices.list" and not panel._busy)
    assert "Could not create a pairing code" in panel.devices_error_label.text()


def test_qr_pixmap_is_black_on_white():
    from neurowatch.cloud.link_panel import qr_pixmap

    image = qr_pixmap(SVG, 40).toImage()
    assert image.pixelColor(2, 2).black() > 200
    assert image.pixelColor(38, 38).lightness() > 240
    blank = qr_pixmap("not svg", 20).toImage()
    assert blank.pixelColor(10, 10).lightness() > 240
