"""Settings → License: the machine ID, the tier, and activating, importing or
removing a license; the tiered pricing wording across the UI."""

from __future__ import annotations

import re
import threading
from collections.abc import Callable, Iterator
from pathlib import Path
from typing import Any, ClassVar

import pytest
from PySide6.QtCore import QEvent
from PySide6.QtGui import QAction, QGuiApplication
from PySide6.QtWidgets import QApplication, QMenu, QWidget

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
        elif method == "license.check":
            self.status = {**self.status, "tier": 64, "max_cameras": 64, "updated": True}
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
    assert trial.activated_text.startswith("Trial license activated: 64 Cameras, ends 23 Jan 2027.")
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


TRIAL_STOPPING = {
    **TRIAL_ENDED,
    "warning": None,
    "trial_stop": {
        "stops_at": "2027-02-06T00:00:00Z",
        "cameras": [{"id": "a", "name": "Gate"}, {"id": "b", "name": "Yard"}],
    },
}


def test_an_ended_trial_names_the_cameras_that_stop_and_when(app, qtbot, monkeypatch) -> None:
    panel = _panel(qtbot, _FakeRecorder(TRIAL_STOPPING))
    text = panel.banner.text()
    assert "2 cameras stop recording on 6 Feb 2027 unless you add a license: Gate, Yard" in text
    assert "keep viewing and recording" not in text
    assert panel.check_button.isHidden(), "an ended trial has nothing newer"
    asked: list[str] = []
    monkeypatch.setattr(panel_mod, "ask", lambda _p, _t, text, **_k: asked.append(text) or True)
    panel.remove_button.click()
    qtbot.waitUntil(lambda: "License removed" in panel.message_label.text())
    assert "does not cancel the end of the trial" in asked[0]
    assert "for now" in panel.message_label.text()


def test_starting_a_trial_says_what_happens_after_it() -> None:
    assert "14 more days, then stop" in LicenseStatus.from_json(TRIAL_ACTIVE).activated_text
    assert "stop" not in LicenseStatus.from_json(ACTIVE_32).activated_text


def test_check_for_changes_shows_an_upgraded_license(app, qtbot) -> None:
    recorder = _FakeRecorder(ACTIVE_32)
    panel = _panel(qtbot, recorder)
    panel.check_button.click()
    qtbot.waitUntil(lambda: panel.message_label.text() == "License updated: 64 Cameras.")
    assert recorder.calls[-1][0] == "license.check"
    assert _panel(qtbot, _FakeRecorder(FREE)).check_button.isHidden()


def test_cameras_stopping_reload_the_camera_list_once(make_window) -> None:
    window = make_window(SYSTEM_FREE)
    window._config_reload_timer.stop()
    window._on_system_status(dict(SYSTEM_FREE))
    assert not window._config_reload_timer.isActive()
    held = {**SYSTEM_FREE, "cameras_over_limit": [{"id": "h1", "name": "Gate"}]}
    window._on_system_status(held)
    assert window._config_reload_timer.isActive()
    window._config_reload_timer.stop()
    window._on_system_status(held)
    assert not window._config_reload_timer.isActive(), "only a change reloads"


def test_playback_lists_held_cameras_but_not_to_a_user_limited_to_some(make_window) -> None:
    from neurowatch.ipc import auth

    held = {**SYSTEM_FREE, "cameras_over_limit": [{"id": "h1", "name": "Gate"}]}
    window = make_window(held)
    assert window._cameras == []
    assert [(c.id, c.name) for c in window._playback_view._cameras] == [("h1", "Gate (stopped)")]
    auth.set_session("s", {"username": "u", "role": "viewer", "cameras": ["x"]})
    assert window._playback_cameras() == []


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


# -- ≡ → License ---------------------------------------------------------------

#: ``system.status`` as the 2 s poll reads it, for each license state.
SYSTEM_FREE = {
    "status": "running",
    "edition": "free",
    "camera_limit": 16,
    "license_status": "free",
    "license_tier": None,
    "license_warning": None,
    "license_kind": None,
    "license_days_remaining": None,
    "license_is_expired": False,
}
SYSTEM_PAID_64 = {
    **SYSTEM_FREE,
    "edition": "licensed",
    "camera_limit": 64,
    "license_status": "active",
    "license_tier": 64,
    "license_kind": "paid",
}
SYSTEM_TRIAL_64 = {**SYSTEM_PAID_64, "license_kind": "trial", "license_days_remaining": 12}
SYSTEM_TRIAL_ENDED = {
    **SYSTEM_FREE,
    "license_status": "expired",
    "license_kind": "trial",
    "license_days_remaining": 0,
    "license_is_expired": True,
}
SYSTEM_INVALID = {
    **SYSTEM_FREE,
    "license_status": "invalid",
    "license_warning": "The license signature is not valid.",
}
MENU_LINES = [
    (SYSTEM_FREE, "Free (16 cameras)"),
    (SYSTEM_PAID_64, "64-Camera · Active"),
    (SYSTEM_TRIAL_64, "64-Camera Trial · 12 days left"),
    ({**SYSTEM_TRIAL_64, "license_days_remaining": 1}, "64-Camera Trial · 1 day left"),
    (SYSTEM_TRIAL_ENDED, "Trial Expired · Free 16-camera limit for new adds"),
    (SYSTEM_INVALID, "License File Invalid · Free 16-camera limit"),
]
MENU_IDS = ["free", "paid", "trial", "trial-1-day", "trial-ended", "invalid"]
#: A graphics card without its driver: the poll shows a status-bar notice.
_DRIVER_MISSING = {
    "kind": "software",
    "label": "Software (avdec)",
    "hardware": False,
    "available": True,
    "reason": "Intel graphics without its VA-API driver.",
    "reason_code": "VAAPI_DRIVER_MISSING",
    "gpu": {"vendor": "Intel", "kernel_driver": "i915", "render_node": "/dev/dri/renderD128"},
}


def test_the_menu_line_for_each_license_state() -> None:
    from neurowatch.models.edition import Edition
    from neurowatch.models.license import LICENSE_MENU_UNKNOWN, license_menu_text

    for status, line in MENU_LINES:
        assert Edition.from_status(status).menu_text == line
    assert license_menu_text("active", 256) == "256-Camera · Active"
    assert license_menu_text("active", 32, "trial", None) == "32-Camera Trial · Active"
    assert license_menu_text("active", 32, "trial", 0) == "32-Camera Trial · Ends today"
    assert license_menu_text("active", 64, "trial", 30) == "64-Camera Trial · 30 days left"
    # A trial whose end has passed reads as ended, whatever the status says.
    assert license_menu_text("active", 64, "trial", 0, True).startswith("Trial Expired")
    # The same words from Settings → License's own status.
    assert LicenseStatus.from_json(TRIAL_ACTIVE).menu_text == "64-Camera Trial · 12 days left"
    assert LicenseStatus.from_json(TRIAL_ENDED).menu_text.startswith("Trial Expired")
    assert LicenseStatus.from_json(ACTIVE_32).menu_text == "32-Camera · Active"
    assert LicenseStatus.from_json(FREE).menu_text == "Free (16 cameras)"
    # An older recorder (no kind or days) or odd values: still a sensible line.
    assert Edition.from_status({"license_status": "active", "license_tier": 64}).menu_text == (
        "64-Camera · Active"
    )
    odd = {"license_status": 5, "license_tier": "64", "license_days_remaining": -3}
    assert Edition.from_status(odd).menu_text == "Free (16 cameras)"
    assert Edition.from_status(None).menu_text == "Free (16 cameras)"
    assert Edition.from_status({**SYSTEM_TRIAL_64, "license_days_remaining": True}).menu_text == (
        "64-Camera Trial · Active"
    )
    assert LICENSE_MENU_UNKNOWN == "License status unavailable"


class _MenuRecorder:
    """The window's recorder: ``system.status`` answers ``status``."""

    _endpoint = "unix:/nonexistent/test-license-menu.sock"
    status: ClassVar[dict[str, Any]] = dict(SYSTEM_FREE)
    calls: ClassVar[list[str]] = []

    def __init__(self, endpoint: str | None = None) -> None:
        pass

    def is_online(self) -> bool:
        return True

    def call(self, method: str, params: object = None, timeout: float | None = None) -> Any:
        _MenuRecorder.calls.append(method)
        if method == "system.status":
            return dict(_MenuRecorder.status)
        if method == "config.get":
            return {
                "version": 3,
                "wall": {"rows": 2, "cols": 2, "auto_fit": True, "page_interval_sec": 0},
                "ui": {"theme": "dark", "fullscreen": False},
            }
        if method in ("camera.list", "camera.status_all"):
            return [] if method == "camera.list" else {}
        if method == "license.status":
            return dict(TRIAL_ACTIVE)
        return {"ok": True}


@pytest.fixture
def make_window(monkeypatch, qtbot) -> Iterator[Callable[[dict[str, Any]], Any]]:
    from neurowatch.dialogs.settings_dialog import SettingsDialog
    from neurowatch.ipc import auth
    from neurowatch.main import MainWindow

    monkeypatch.setattr("neurowatch.main.SyncIpcClient", _MenuRecorder)
    monkeypatch.setattr(panel_mod, "SyncIpcClient", _MenuRecorder)
    monkeypatch.setattr("neurowatch.ipc.frame_reader.SHM_PREFIX", "/nonexistent/nw-test-")
    monkeypatch.setattr(SettingsDialog, "_scan_drives", lambda self: None)
    monkeypatch.setattr(SettingsDialog, "_read_archive_status", lambda self: None)
    auth.set_session(None)
    made: list[MainWindow] = []

    def make(status: dict[str, Any]) -> MainWindow:
        _MenuRecorder.status = dict(status)
        window = MainWindow()
        qtbot.addWidget(window)
        # The tests hand the window its polls; its own poll would race them.
        window._poll_worker.requestInterruption()
        window._poll_worker.wait()
        made.append(window)
        return window

    yield make
    auth.set_session(None)
    for window in made:
        window._update_checker.stop()
        window.close()
        window.deleteLater()
    QApplication.sendPostedEvents(None, QEvent.Type.DeferredDelete)


def _license_menu(bar) -> tuple[QMenu, list[QAction]]:
    """The ≡ menu and its License submenu's entries (separators left out)."""
    menu = bar._build_file_menu()
    assert any(a.text() == "License" for a in menu.actions())
    sub = menu.findChild(QMenu, "licenseMenu")
    assert isinstance(sub, QMenu)
    return menu, [a for a in sub.actions() if not a.isSeparator()]


@pytest.mark.parametrize(("status", "line"), MENU_LINES, ids=MENU_IDS)
def test_the_menu_shows_the_license_status_read_at_startup(make_window, status, line) -> None:
    window = make_window(status)
    _menu, actions = _license_menu(window._title_bar)
    assert [a.text() for a in actions] == [line, "Manage License…"]
    assert not actions[0].isEnabled(), "the status is information, not a command"
    assert actions[1].isEnabled()


def test_each_poll_keeps_the_menu_line_current(make_window) -> None:
    window = make_window(SYSTEM_TRIAL_64)
    assert window._title_bar.license_status() == "64-Camera Trial · 12 days left"
    window._on_system_status({**SYSTEM_TRIAL_64, "license_days_remaining": 1})
    assert window._title_bar.license_status() == "64-Camera Trial · 1 day left"
    window._on_system_status(None)  # unreachable for a moment: unchanged
    assert window._title_bar.license_status() == "64-Camera Trial · 1 day left"
    window._on_system_status(SYSTEM_TRIAL_ENDED)  # the trial ends while running
    _menu, actions = _license_menu(window._title_bar)
    assert actions[0].text() == "Trial Expired · Free 16-camera limit for new adds"
    assert window._edition.license_status == "expired"
    assert window._edition_notice is not None
    assert window._edition_notice.text() == "Trial ended: see Settings → License"


def test_opening_the_menu_asks_the_recorder_nothing(make_window, monkeypatch) -> None:
    from neurowatch.ipc.sync_client import SyncIpcClient
    from neurowatch.widgets import title_bar as title_bar_mod

    window = make_window(SYSTEM_TRIAL_64)
    calls: list[str] = []

    def refuse(*args, **kwargs):
        calls.append(repr(args[1:2]))
        raise AssertionError("the menu must not call the recorder")

    monkeypatch.setattr(_MenuRecorder, "call", refuse)
    monkeypatch.setattr(SyncIpcClient, "call", refuse)
    monkeypatch.setattr(window._ipc, "call", refuse)
    monkeypatch.setattr("urllib.request.urlopen", refuse)
    shown: list[QMenu] = []

    class _Menu(QMenu):
        def exec(self, *_args, **_kwargs):  # type: ignore[override]
            shown.append(self)  # opened (without waiting for a click)

    monkeypatch.setattr(
        title_bar_mod, "themed_menu", lambda parent=None, title="": _Menu(title, parent)
    )
    window._title_bar._show_file_menu()  # the ≡ button's own path
    assert len(shown) == 1
    sub = shown[0].findChild(QMenu, "licenseMenu")
    assert isinstance(sub, QMenu)
    sub.popup(window.mapToGlobal(window.rect().center()))  # the submenu opens too
    sub.hide()
    assert sub.actions()[0].text() == "64-Camera Trial · 12 days left"
    assert calls == []


def test_manage_license_opens_settings_on_the_license_page(make_window, monkeypatch, qtbot) -> None:
    import neurowatch.main as main_mod
    from neurowatch.dialogs.settings_dialog import SettingsDialog

    window = make_window(SYSTEM_TRIAL_64)
    seen: dict[str, Any] = {}

    def person(dlg: SettingsDialog) -> int:
        seen["page"] = dlg.current_page()
        panel = dlg._license_panel
        seen["panel"] = panel
        seen["visible"] = panel is not None and panel.isVisibleTo(dlg)
        assert isinstance(panel, LicensePanel)
        qtbot.waitUntil(lambda: panel.status is not None)
        seen["tier"] = panel.tier_label.text()
        # Activating a license there updates the menu line at once.
        panel.status_changed.emit(LicenseStatus.from_json(ACTIVE_32))
        return SettingsDialog.DialogCode.Rejected

    monkeypatch.setattr(main_mod, "run_dialog", person)
    _menu, actions = _license_menu(window._title_bar)
    next(a for a in actions if a.text() == "Manage License…").trigger()
    assert seen["page"] == "license"
    assert isinstance(seen["panel"], LicensePanel)
    assert seen["visible"], "the License page shows its panel"
    assert seen["tier"] == "64 Cameras"
    assert window._title_bar.license_status() == "32-Camera · Active"


def test_settings_opens_on_initial_tab(qtbot, monkeypatch) -> None:
    from neurowatch.dialogs.settings_dialog import SettingsDialog

    made: list[str | None] = []

    class FakePanel(QWidget):
        def __init__(self, parent=None, *, endpoint=None, rpc=None) -> None:
            super().__init__(parent)
            made.append(endpoint)

    monkeypatch.setattr(panel_mod, "LicensePanel", FakePanel)
    monkeypatch.setattr(SettingsDialog, "_scan_drives", lambda self: None)
    monkeypatch.setattr(SettingsDialog, "_read_archive_status", lambda self: None)
    dlg = SettingsDialog({}, ipc_endpoint="unix:/tmp/nw.sock", initial_tab="license")
    qtbot.addWidget(dlg)
    assert dlg.current_page() == "license"
    assert made == ["unix:/tmp/nw.sock"], "the panel is made once, as the page opens"
    assert isinstance(dlg._license_panel, FakePanel)
    # initial_tab wins over tab; an unknown initial_tab falls back to tab.
    both = SettingsDialog({}, ipc_endpoint="unix:/tmp/nw.sock", tab="cloud", initial_tab="license")
    qtbot.addWidget(both)
    assert both.current_page() == "license"
    fallback = SettingsDialog({}, tab="debug", initial_tab="nonsense")
    qtbot.addWidget(fallback)
    assert fallback.current_page() == "debug"
    plain = SettingsDialog({})
    qtbot.addWidget(plain)
    assert plain.current_page() == "general"


def test_viewers_see_the_license_line_but_only_admins_manage_it(qtbot) -> None:
    from neurowatch.ipc import auth
    from neurowatch.widgets.title_bar import TitleBar

    bar = TitleBar()
    qtbot.addWidget(bar)
    bar.set_license_status("64-Camera · Active")
    requested: list[bool] = []
    bar.license_requested.connect(lambda: requested.append(True))
    try:
        for role in ("viewer", "operator"):
            auth.set_session("t", {"username": "guard", "role": role, "cameras": []})
            menu, actions = _license_menu(bar)
            assert [a.text() for a in actions] == ["64-Camera · Active"], role
            assert not actions[0].isEnabled()
            labels = [a.text() for a in menu.actions() if not a.isSeparator()]
            assert "Settings" not in labels
            assert labels.index("License") + 1 == labels.index("Diagnostics")
        auth.set_session("t", {"username": "root", "role": "admin", "cameras": []})
        menu, actions = _license_menu(bar)
        assert [a.text() for a in actions] == ["64-Camera · Active", "Manage License…"]
        labels = [a.text() for a in menu.actions() if not a.isSeparator()]
        assert labels.index("License") == labels.index("Audit Log…") + 1
        assert labels.index("Diagnostics") == labels.index("License") + 1
        actions[1].trigger()
        assert requested == [True]
    finally:
        auth.set_session(None)


def test_a_broken_status_source_never_breaks_the_menu(make_window, monkeypatch, qtbot) -> None:
    from neurowatch.models.edition import Edition
    from neurowatch.models.license import LICENSE_MENU_UNKNOWN
    from neurowatch.widgets.title_bar import TitleBar

    # Before anything is read, and after nonsense: the neutral line.
    bar = TitleBar()
    qtbot.addWidget(bar)
    _menu, actions = _license_menu(bar)
    assert actions[0].text() == LICENSE_MENU_UNKNOWN
    for junk in (None, "", "   ", 5):
        bar.set_license_status(junk)  # type: ignore[arg-type]
        assert bar.license_status() == LICENSE_MENU_UNKNOWN

    # Building the submenu fails: the rest of the menu is there as always.
    def broken(*_a, **_k):
        raise RuntimeError("boom")

    with monkeypatch.context() as patch:
        patch.setattr(QMenu, "addMenu", broken)
        labels = [a.text() for a in bar._build_file_menu().actions() if not a.isSeparator()]
    assert "License" not in labels
    assert {"Settings", "Diagnostics", "About NeuroWatch"} <= set(labels)

    # Putting the status into words fails: the poll's other work carries on.
    window = make_window(SYSTEM_PAID_64)
    assert window._title_bar.license_status() == "64-Camera · Active"
    with monkeypatch.context() as patch:
        patch.setattr(Edition, "menu_text", property(lambda self: 1 / 0))
        window._on_system_status({**SYSTEM_TRIAL_64, "video_acceleration": _DRIVER_MISSING})
        assert window._title_bar.license_status() == LICENSE_MENU_UNKNOWN
        assert window._edition.license_kind == "trial", "the edition is still refreshed"
        assert not window._decoder_notice.isHidden(), "the rest of the poll still applies"
        _menu, actions = _license_menu(window._title_bar)
        assert actions[0].text() == LICENSE_MENU_UNKNOWN
    # Odd poll values: still a sensible line, nothing raised.
    window._on_system_status({"license_status": [], "license_tier": {}, "camera_limit": "x"})
    assert window._title_bar.license_status() == "Free (16 cameras)"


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
