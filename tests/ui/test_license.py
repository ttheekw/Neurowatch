"""Settings → License: the machine ID, the tier, and activating, importing or
removing a license; the tiered pricing wording across the UI."""

from __future__ import annotations

import re
import threading
from pathlib import Path

from PySide6.QtGui import QGuiApplication
from PySide6.QtWidgets import QWidget

import neurowatch.widgets.license_panel as panel_mod
from neurowatch.ipc.sync_client import IpcError
from neurowatch.models.license import (
    FREE_CAMERA_LIMIT,
    PAID_TIERS,
    PRICING_SUMMARY,
    PRICING_URL,
    REMOVE_CONFIRMATION,
    TIERS,
    TRIAL_ENDED_BANNER,
    LicenseStatus,
    activation_params,
    clean_token,
    tier_label,
)
from neurowatch.widgets.license_panel import LicensePanel, read_license_file

MACHINE = "ABCD-EFGH-JKMN-PQRS"
FREE = {
    "status": "free",
    "tier": None,
    "max_cameras": 16,
    "camera_count": 4,
    "grandfathered": False,
    "machine_id": MACHINE,
    "license_id": None,
    "activation_id": None,
    "mode": None,
    "warning": None,
    "pricing_url": PRICING_URL,
    "paid_tiers": [32, 64, 96, 128, 256],
}
ACTIVE_32 = {
    **FREE,
    "status": "active",
    "tier": 32,
    "max_cameras": 32,
    "license_id": "lic-1",
    "activation_id": "act-1",
    "mode": "online",
    "serial": 1,
}
#: A signed 30-day trial of the 64-camera tier, 12 days left.
TRIAL_ACTIVE = {
    **FREE,
    "status": "active",
    "edition": "licensed",
    "tier": 64,
    "max_cameras": 64,
    "license_id": "lic-trial-1",
    "activation_id": "act-trial-1",
    "mode": "online",
    "serial": 1,
    "kind": "trial",
    "expires_at": "2027-01-23T00:00:00Z",
    "days_remaining": 12,
    "is_expired": False,
}
#: The same trial once it has ended, with 20 cameras still running.
TRIAL_ENDED = {
    **TRIAL_ACTIVE,
    "status": "expired",
    "edition": "free",
    "tier": None,
    "max_cameras": 16,
    "camera_count": 20,
    "grandfathered": True,
    "days_remaining": 0,
    "is_expired": True,
    "warning": "20 cameras are configured, more than this tier's 16. They all keep running; "
    "new cameras can be added after upgrading or removing some.",
}


class _FakeRecorder:
    def __init__(self, status: dict | None = None) -> None:
        self.status = dict(status or FREE)
        self.calls: list[tuple[str, dict, float]] = []
        self.threads: set[int] = set()
        self.fail: dict[str, Exception] = {}

    def __call__(self, method: str, params: dict, timeout: float) -> dict:
        self.calls.append((method, params, timeout))
        self.threads.add(threading.get_ident())
        if method in self.fail:
            raise self.fail[method]
        if method == "license.activate_online":
            self.status = {**ACTIVE_32}
        elif method == "license.import_token":
            self.status = {**ACTIVE_32, "mode": "offline"}
        elif method == "license.remove":
            self.status = {**FREE, "camera_count": self.status["camera_count"]}
        return dict(self.status)


def _panel(qtbot, recorder: _FakeRecorder) -> LicensePanel:
    panel = LicensePanel(rpc=recorder)
    qtbot.addWidget(panel)
    qtbot.waitUntil(lambda: panel.status is not None or "Could not" in panel.tier_label.text())
    return panel


# -- model --------------------------------------------------------------------


def test_the_tiers_and_prices() -> None:
    assert FREE_CAMERA_LIMIT == 16
    assert TIERS == ((32, 99), (64, 299), (96, 499), (128, 699), (256, 999))
    assert PAID_TIERS == (32, 64, 96, 128, 256)
    assert "Free forever for up to 16 cameras" in PRICING_SUMMARY
    assert "32 cameras $99" in PRICING_SUMMARY and "256 cameras $999" in PRICING_SUMMARY
    assert "contact sales" in PRICING_SUMMARY
    assert tier_label(None) == "Free — 16 cameras"
    assert tier_label(64) == "64 Cameras"
    assert tier_label(17) == "Free — 16 cameras"
    assert "never stops" in REMOVE_CONFIRMATION


def test_the_status_is_read_defensively() -> None:
    status = LicenseStatus.from_json(ACTIVE_32)
    assert status.licensed and status.tier_text == "32 Cameras"
    assert status.cameras_text == "4 of 32 cameras"
    assert status.mode_text == "Online"
    assert LicenseStatus.from_json(None) == LicenseStatus()
    odd = LicenseStatus.from_json(
        {"status": "weird", "max_cameras": "lots", "pricing_url": "http://evil.example"}
    )
    assert odd.status == "free" and odd.max_cameras == 16
    assert odd.pricing_url == PRICING_URL
    assert LicenseStatus().tier_text == "Free — 16 cameras"


def test_a_signed_trial_is_read_with_its_end_and_days_left() -> None:
    trial = LicenseStatus.from_json(TRIAL_ACTIVE)
    assert trial.is_trial and trial.trial_active and not trial.trial_ended
    assert trial.licensed and trial.tier_text == "64 Cameras"
    assert trial.badge_text == "Trial"
    assert trial.expiry_date_text == "23 Jan 2027"
    assert trial.expiry_text == "23 Jan 2027 (12 days left)"
    assert trial.status_text == "Trial active, 12 days left"
    assert trial.activated_text == "Trial license activated: 64 Cameras, ends 23 Jan 2027."
    assert trial.banner == ""
    assert LicenseStatus.from_json({**TRIAL_ACTIVE, "days_remaining": 1}).days_left_text == (
        "1 day left"
    )

    paid = LicenseStatus.from_json({**ACTIVE_32, "kind": "paid", "expires_at": None})
    assert not paid.is_trial and paid.badge_text == "" and paid.expiry_text == "—"
    assert paid.status_text == "Active"
    assert paid.activated_text == "License activated: 32 Cameras."
    # An older recorder sends no kind: a paid license.
    assert LicenseStatus.from_json(ACTIVE_32).kind == ""
    assert LicenseStatus.from_json(ACTIVE_32).badge_text == ""

    odd = LicenseStatus.from_json(
        {**TRIAL_ACTIVE, "kind": "forever", "days_remaining": -3, "is_expired": "yes"}
    )
    assert odd.kind == "" and odd.days_remaining is None and odd.is_expired is False
    assert LicenseStatus.from_json({**TRIAL_ACTIVE, "expires_at": "soon"}).expiry_date_text == (
        "soon"
    )


def test_an_ended_trial_is_read_as_the_free_tier_with_a_reassuring_banner() -> None:
    ended = LicenseStatus.from_json(TRIAL_ENDED)
    assert ended.status == "expired"
    assert ended.trial_ended and not ended.trial_active and not ended.licensed
    assert ended.tier_text == "Free — 16 cameras"
    assert ended.cameras_text == "20 of 16 cameras"
    assert ended.badge_text == "Trial ended"
    assert ended.expiry_text == "Ended 23 Jan 2027"
    assert ended.status_text.startswith("Trial ended")
    assert ended.banner.startswith(TRIAL_ENDED_BANNER)
    assert "Existing cameras keep viewing and recording" in ended.banner
    assert "Free tier (16 cameras)" in ended.banner
    assert "license key for your camera tier" in ended.banner
    assert "They all keep running" in ended.banner, "the recorder's own note follows"


def test_tokens_and_keys_are_cleaned() -> None:
    assert clean_token("  NW1-abc\n def.\r\nghi  ") == "NW1-abcdef.ghi"
    assert activation_params(" KEY ") == {"key": "KEY"}
    assert activation_params("K", "https://portal.example") == {
        "key": "K",
        "portal_url": "https://portal.example",
    }


def test_a_license_file_is_read_or_refused_with_a_reason(tmp_path: Path) -> None:
    good = tmp_path / "a.nwlic"
    good.write_text("NW1-abc.\ndef\n")
    assert read_license_file(good) == "NW1-abc.def"
    for name, content in [("empty.nwlic", b"  \n"), ("binary.nwlic", b"\xff\xfe\x00")]:
        bad = tmp_path / name
        bad.write_bytes(content)
        try:
            read_license_file(bad)
        except ValueError:
            pass
        else:  # pragma: no cover
            raise AssertionError(name)
    big = tmp_path / "big.nwlic"
    big.write_bytes(b"A" * (panel_mod.MAX_LICENSE_FILE_BYTES + 10))
    try:
        read_license_file(big)
    except ValueError as exc:
        assert "too large" in str(exc)
    try:
        read_license_file(tmp_path / "missing.nwlic")
    except ValueError as exc:
        assert "could not be read" in str(exc)


# -- panel --------------------------------------------------------------------


def test_the_panel_shows_the_free_tier_and_copies_the_machine_id(app, qtbot) -> None:
    recorder = _FakeRecorder()
    panel = _panel(qtbot, recorder)
    assert panel.tier_label.text() == "Free — 16 cameras"
    assert panel.cameras_label.text() == "4 of 16 cameras"
    assert panel.machine_id_label.text() == MACHINE
    assert panel.banner.isHidden()
    assert not panel.remove_button.isEnabled(), "nothing to remove on Free"
    assert not panel.activate_online_button.isEnabled(), "no key yet"
    panel.copy_button.click()
    assert QGuiApplication.clipboard().text() == MACHINE
    # The recorder is asked off the UI thread.
    assert threading.get_ident() not in recorder.threads


def test_activating_online_calls_the_recorder_in_the_background(app, qtbot) -> None:
    recorder = _FakeRecorder()
    panel = _panel(qtbot, recorder)
    changed: list[LicenseStatus] = []
    panel.status_changed.connect(changed.append)
    panel.key_edit.setText("  KEY-123 ")
    assert panel.activate_online_button.isEnabled()
    panel.activate_online_button.click()
    qtbot.waitUntil(lambda: panel.tier_label.text() == "32 Cameras")
    method, params, timeout = recorder.calls[-1]
    assert method == "license.activate_online"
    assert params == {"key": "KEY-123"}
    assert timeout > 15, "longer than the recorder's own 15 s wait on the portal"
    assert panel.mode_label.text() == "Online"
    assert panel.license_id_label.text() == "lic-1"
    assert panel.key_edit.text() == ""
    assert "activated" in panel.message_label.text()
    assert changed and changed[-1].tier == 32
    assert panel.remove_button.isEnabled()
    assert threading.get_ident() not in recorder.threads


def test_a_failed_activation_is_shown_and_nothing_breaks(app, qtbot) -> None:
    recorder = _FakeRecorder()
    recorder.fail["license.activate_online"] = IpcError(
        -32011, "The license portal did not answer in time.", None
    )
    panel = _panel(qtbot, recorder)
    panel.key_edit.setText("KEY")
    panel.activate_online_button.click()
    qtbot.waitUntil(lambda: "in time" in panel.message_label.text())
    assert panel.tier_label.text() == "Free — 16 cameras"
    assert panel.activate_online_button.isEnabled(), "can try again"

    recorder.fail["license.import_token"] = ConnectionRefusedError()
    panel.token_edit.setPlainText("NW1-x.y")
    panel.activate_offline_button.click()
    qtbot.waitUntil(lambda: "Could not reach the recorder" in panel.message_label.text())


def test_activating_offline_from_a_pasted_or_imported_license(
    app, qtbot, monkeypatch, tmp_path
) -> None:
    recorder = _FakeRecorder()
    panel = _panel(qtbot, recorder)
    license_file = tmp_path / "recorder.nwlic"
    license_file.write_text("NW1-payload.\nsignature\n")
    monkeypatch.setattr(
        panel_mod.QFileDialog,
        "getOpenFileName",
        lambda *_a, **_k: (str(license_file), ""),
    )
    panel.import_button.click()
    assert panel.token_edit.toPlainText() == "NW1-payload.signature"
    panel.activate_offline_button.click()
    qtbot.waitUntil(lambda: panel.mode_label.text() == "Offline")
    assert recorder.calls[-1][:2] == ("license.import_token", {"token": "NW1-payload.signature"})
    assert panel.token_edit.toPlainText() == ""


def test_removing_asks_first_and_says_cameras_keep_running(app, qtbot, monkeypatch) -> None:
    recorder = _FakeRecorder(ACTIVE_32)
    panel = _panel(qtbot, recorder)
    asked: list[str] = []
    answers = iter([False, True])
    monkeypatch.setattr(
        panel_mod, "ask", lambda _p, _t, text, **_k: asked.append(text) or next(answers)
    )
    panel.remove_button.click()
    assert recorder.calls[-1][0] == "license.status", "declined: nothing sent"
    panel.remove_button.click()
    qtbot.waitUntil(lambda: panel.tier_label.text() == "Free — 16 cameras")
    assert recorder.calls[-1][0] == "license.remove"
    assert asked == [REMOVE_CONFIRMATION, REMOVE_CONFIRMATION]
    assert "keeps running" in panel.message_label.text()


def test_a_license_problem_or_grandfathered_cameras_show_a_banner(app, qtbot) -> None:
    recorder = _FakeRecorder(
        {
            **FREE,
            "status": "invalid",
            "camera_count": 20,
            "grandfathered": True,
            "warning": "The license signature is not valid. Cameras already added keep running.",
        }
    )
    panel = _panel(qtbot, recorder)
    assert not panel.banner.isHidden()
    assert "keep running" in panel.banner.text()
    assert panel.cameras_label.text() == "20 of 16 cameras"
    assert panel.remove_button.isEnabled(), "a bad license file can be removed"


def test_an_active_signed_trial_shows_a_trial_badge_its_end_and_days_left(app, qtbot) -> None:
    recorder = _FakeRecorder(TRIAL_ACTIVE)
    panel = _panel(qtbot, recorder)
    assert panel.tier_label.text() == "64 Cameras"
    assert not panel.trial_badge.isHidden()
    assert panel.trial_badge.text() == "Trial"
    assert panel.expires_label.text() == "23 Jan 2027 (12 days left)"
    assert panel.status_label.text() == "Trial active, 12 days left"
    assert panel.license_id_label.text() == "lic-trial-1"
    assert panel.banner.isHidden(), "an active trial needs no banner"
    assert panel.remove_button.isEnabled()
    assert threading.get_ident() not in recorder.threads


def test_activating_a_trial_key_says_when_it_ends(app, qtbot) -> None:
    recorder = _FakeRecorder()
    panel = _panel(qtbot, recorder)
    assert panel.trial_badge.isHidden() and panel.expires_label.text() == "—"

    def activate(method: str, params: dict, timeout: float) -> dict:
        recorder.calls.append((method, params, timeout))
        recorder.threads.add(threading.get_ident())
        return dict(TRIAL_ACTIVE if method == "license.activate_online" else recorder.status)

    panel._rpc = activate
    panel.key_edit.setText("TRIAL-KEY")
    panel.activate_online_button.click()
    qtbot.waitUntil(lambda: panel.trial_badge.text() == "Trial")
    assert "ends 23 Jan 2027" in panel.message_label.text()
    assert panel.expires_label.text() == "23 Jan 2027 (12 days left)"
    assert threading.get_ident() not in recorder.threads


def test_an_ended_trial_shows_a_non_blocking_upgrade_banner(app, qtbot, monkeypatch) -> None:
    opened: list[str] = []
    monkeypatch.setattr(
        panel_mod.QDesktopServices, "openUrl", lambda url: opened.append(url.toString())
    )
    recorder = _FakeRecorder(TRIAL_ENDED)
    panel = _panel(qtbot, recorder)
    assert not panel.banner.isHidden()
    assert panel.banner.property("tone") == "warning", "a notice, not an error"
    text = panel.banner.text()
    assert "trial has ended" in text
    assert "Existing cameras keep viewing and recording" in text
    assert "Free tier (16 cameras)" in text
    assert "license key for your camera tier" in text
    assert panel.tier_label.text() == "Free — 16 cameras"
    assert panel.cameras_label.text() == "20 of 16 cameras"
    assert panel.trial_badge.text() == "Trial ended" and not panel.trial_badge.isHidden()
    assert panel.expires_label.text() == "Ended 23 Jan 2027"
    # Nothing is blocked: every action stays available, and upgrading is one click.
    assert panel.import_button.isEnabled()
    assert panel.remove_button.isEnabled()
    panel.key_edit.setText("PAID-KEY")
    assert panel.activate_online_button.isEnabled()
    panel.buy_button.click()
    assert opened == [PRICING_URL]
    assert threading.get_ident() not in recorder.threads

    # A paid license entered afterwards clears the banner and the badge.
    panel.activate_online_button.click()
    qtbot.waitUntil(lambda: panel.tier_label.text() == "32 Cameras")
    assert panel.banner.isHidden()
    assert panel.trial_badge.isHidden()
    assert panel.expires_label.text() == "—"


def test_a_recorder_that_cannot_be_reached_leaves_the_panel_usable(app, qtbot) -> None:
    recorder = _FakeRecorder()
    recorder.fail["license.status"] = ConnectionRefusedError()
    panel = _panel(qtbot, recorder)
    assert "Could not read the license" in panel.tier_label.text()
    assert panel.import_button.isEnabled()


def test_the_buy_button_opens_the_pricing_page(app, qtbot, monkeypatch) -> None:
    opened: list[str] = []
    monkeypatch.setattr(
        panel_mod.QDesktopServices, "openUrl", lambda url: opened.append(url.toString())
    )
    panel = _panel(qtbot, _FakeRecorder())
    panel.buy_button.click()
    assert opened == ["https://neurowatch.app/pricing"]


# -- Settings dialog ----------------------------------------------------------


def test_the_license_tab_is_made_only_when_shown(qtbot, monkeypatch) -> None:
    from neurowatch.dialogs import settings_dialog
    from neurowatch.dialogs.settings_dialog import TABS, SettingsDialog

    made: list[str | None] = []

    class FakePanel(QWidget):
        def __init__(self, parent=None, *, endpoint=None, rpc=None) -> None:
            super().__init__(parent)
            made.append(endpoint)

    monkeypatch.setattr(panel_mod, "LicensePanel", FakePanel)
    monkeypatch.setattr(SettingsDialog, "_scan_drives", lambda self: None)
    monkeypatch.setattr(SettingsDialog, "_read_archive_status", lambda self: None)
    assert TABS["license"] == "License"
    dlg = SettingsDialog({}, ipc_endpoint="unix:/tmp/nw.sock")
    qtbot.addWidget(dlg)
    assert made == [], "opening Settings asks nothing about the license"
    dlg._nav.setCurrentRow(list(TABS).index("license"))
    assert made == ["unix:/tmp/nw.sock"]
    dlg._nav.setCurrentRow(0)
    dlg._nav.setCurrentRow(list(TABS).index("license"))
    assert made == ["unix:/tmp/nw.sock"], "made once"

    # A panel that fails to build leaves Settings working.
    def broken(*_a, **_k):
        raise RuntimeError("boom")

    monkeypatch.setattr(panel_mod, "LicensePanel", broken)
    other = SettingsDialog({}, ipc_endpoint="unix:/tmp/nw.sock", tab="license")
    qtbot.addWidget(other)
    assert other.current_page() == "license"
    assert settings_dialog.TABS["license"] == "License"


# -- wording ------------------------------------------------------------------

_OLD_PRICING = re.compile(r"\$0\b|\$50\b|USD 0\b|USD 50\b|NeuroWatch Unlimited")


def test_no_old_unlimited_pricing_wording_is_left_in_the_ui() -> None:
    root = Path(__file__).resolve().parents[2] / "ui" / "neurowatch"
    offenders = [
        f"{path.relative_to(root)}:{number}"
        for path in root.rglob("*.py")
        for number, line in enumerate(path.read_text(encoding="utf-8").splitlines(), 1)
        if _OLD_PRICING.search(line)
    ]
    assert offenders == []
