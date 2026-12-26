"""Cameras on another subnet: the "Wrong subnet" badge, and Fix IP.

The backend finds cameras on other subnets with their makers' discovery
protocols and changes the address of the ones it can; these tests cover how
the desktop shows them, the confirmation it asks for, the background change
and the search that follows. A fake client stands in for the backend.
"""

from __future__ import annotations

import base64

import pytest
from PySide6.QtCore import Qt
from PySide6.QtGui import QColor

from neurowatch.dialogs import camera_dialog
from neurowatch.dialogs.ip_fix_dialog import IpFixDialog
from neurowatch.ipc.sync_client import IpcError
from neurowatch.models.discovery import (
    IP_FIX_FAMILIES,
    OFF_SUBNET_FAMILIES,
    SUPPORTED_BRANDS_TEXT,
    Candidate,
    IpFixPlan,
    IpFixStatus,
    check_ip_fix,
    same_mac,
)
from neurowatch.theme import active_colors

ENDPOINT = "unix:/tmp/neurowatch-test.sock"
RECORDER = "192.168.1.20/24"
LOCAL_ONLY = "Changing a camera's address works only on this recorder's own desktop."

INSIDE = {
    "candidate_id": "in",
    "address": "192.168.1.64",
    "state": "credentials_needed",
    "manufacturer": "HIKVISION",
    "model": "DS-2CD2143G2-I",
    "found_by": ["onvif"],
}
HIKVISION = {
    "candidate_id": "hik",
    "address": "192.0.0.64",
    "state": "unavailable",
    "manufacturer": "Hikvision",
    "model": "DS-2CD1043G0-I",
    "found_by": ["sadp"],
    "mac": "bc:ba:c2:00:00:40",
    "activated": True,
    "subnet_mask": "255.255.255.0",
    "dhcp_enabled": False,
    "wrong_subnet": True,
    "recorder_network": RECORDER,
    "ip_fix_support": "supported",
    "note": "Wrong subnet: camera is on 192.0.0.64, this recorder is on 192.168.1.20/24.",
}
INACTIVE = {
    **HIKVISION,
    "candidate_id": "new",
    "address": "169.254.10.20",
    "mac": "bc:ba:c2:00:00:41",
    "activated": False,
    "ip_fix_support": "needs_activation",
}
DAHUA = {
    "candidate_id": "dh",
    "address": "192.168.1.108",
    "state": "unavailable",
    "manufacturer": "Amcrest (Dahua)",
    "found_by": ["dahua"],
    "mac": "3c:ef:8c:00:00:01",
    "initialized": True,
    "wrong_subnet": True,
    "recorder_network": "10.0.0.5/24",
    "ip_fix_support": "discovery_only",
}
XIONGMAI = {
    "candidate_id": "xm",
    "address": "192.168.0.10",
    "state": "unavailable",
    "manufacturer": "Xiongmai",
    "found_by": ["xiongmai"],
    "mac": "00:12:31:00:00:0a",
    "wrong_subnet": True,
    "recorder_network": RECORDER,
    "ip_fix_support": "supported",
}
PLAN = {
    "candidate_id": "hik",
    "family": "Hikvision / Annke / EZVIZ",
    "model": "DS-2CD1043G0-I",
    "mac": "bc:ba:c2:00:00:40",
    "current_address": "192.0.0.64",
    "recorder_network": RECORDER,
    "proposed_address": "192.168.1.21",
    "subnet_mask": "255.255.255.0",
    "gateway": "192.168.1.1",
    "modes": ["static", "dhcp"],
    "max_attempts": 2,
    "how": "Sent over SADP (UDP 37020) on this network.",
}
XM_PLAN = {
    **PLAN,
    "candidate_id": "xm",
    "family": "Xiongmai / XMeye / iCSee",
    "model": None,
    "mac": "00:12:31:00:00:0a",
    "current_address": "192.168.0.10",
    "modes": ["static"],
    "how": "Sent over UDP 34569 with the hashed password.",
}


def _candidate(raw: dict) -> Candidate:
    return Candidate.from_dict(raw)


class FakeBackend:
    def __init__(self, answers: dict[str, list[object]]) -> None:
        self.answers = answers
        self.calls: list[tuple[str, dict]] = []

    def client(self, endpoint: str | None = None) -> FakeBackend.Client:
        return FakeBackend.Client(self)

    class Client:
        def __init__(self, backend: FakeBackend) -> None:
            self.backend = backend

        def call(self, method: str, params: dict | None = None) -> object:
            self.backend.calls.append((method, dict(params or {})))
            queue = self.backend.answers.get(method, [])
            answer = queue.pop(0) if len(queue) > 1 else queue[0]
            if isinstance(answer, Exception):
                raise answer
            return answer


@pytest.fixture
def backend(monkeypatch: pytest.MonkeyPatch) -> FakeBackend:
    fake = FakeBackend({})
    monkeypatch.setattr(camera_dialog, "SyncIpcClient", fake.client)
    monkeypatch.setattr(camera_dialog._IpFixWorker, "msleep", lambda self, ms: None)
    return fake


def _dialog(qtbot: object, *candidates: dict) -> camera_dialog.AddEditCameraDialog:
    dlg = camera_dialog.AddEditCameraDialog(ipc_endpoint=ENDPOINT)
    qtbot.addWidget(dlg)  # type: ignore[attr-defined]
    if candidates:
        dlg._on_scan_done(
            {
                "scan_id": "s",
                "status": "complete",
                "scope": "192.168.1.0/24",
                "candidates": list(candidates),
            }
        )
    return dlg


def _row_of(dlg: camera_dialog.AddEditCameraDialog, candidate_id: str) -> int:
    return next(row for row, c in dlg._rows() if c.candidate_id == candidate_id)


def _select(dlg: camera_dialog.AddEditCameraDialog, candidate_id: str) -> None:
    dlg._results_table.selectRow(_row_of(dlg, candidate_id))


# ---------------------------------------------------------------------------
# The model (no Qt)
# ---------------------------------------------------------------------------


def test_a_wrong_subnet_device_says_where_it_is_and_cannot_be_added() -> None:
    hik = _candidate(HIKVISION)
    assert hik.wrong_subnet and hik.recorder_network == RECORDER
    assert hik.status_text == "Wrong subnet"
    assert hik.wrong_subnet_text == (
        "Wrong subnet: camera is on 192.0.0.64, this recorder is on 192.168.1.20/24"
    )
    assert not hik.can_add and not hik.can_set_up
    assert hik.can_fix_ip
    assert (hik.subnet_mask, hik.dhcp_enabled) == ("255.255.255.0", False)
    details = hik.details
    assert "Wrong subnet: camera is on 192.0.0.64" in details
    assert "MAC bc:ba:c2:00:00:40" in details
    assert "Subnet mask 255.255.255.0" in details
    assert "Fixed address" in details
    assert "Found by Hikvision SADP" in details

    # Without the recorder's network, the badge still says where the camera is.
    bare = _candidate({**HIKVISION, "recorder_network": None})
    assert bare.wrong_subnet_text == "Wrong subnet: camera is on 192.0.0.64"


def test_the_wrong_subnet_badge_comes_first_with_what_else_blocks_it() -> None:
    assert _candidate(INACTIVE).status_text == "Wrong subnet · Not activated"
    uninitialised = _candidate({**DAHUA, "initialized": False})
    assert uninitialised.status_text == "Wrong subnet · Not initialised"
    # On the network, an uninitialised Dahua-family device says so on its own.
    inside = _candidate({**DAHUA, "wrong_subnet": False, "initialized": False})
    assert inside.status_text == "Not initialised"
    assert inside.ip_fix_hint is None and not inside.can_fix_ip


def test_fix_ip_is_offered_only_where_the_recorder_can_change_the_address() -> None:
    assert _candidate(HIKVISION).can_fix_ip
    assert _candidate(XIONGMAI).can_fix_ip
    inactive = _candidate(INACTIVE)
    assert not inactive.can_fix_ip
    assert "activate it first" in (inactive.ip_fix_hint or "")
    dahua = _candidate(DAHUA)
    assert not dahua.can_fix_ip
    assert "Dahua-family cameras are found only" in (dahua.ip_fix_hint or "")
    onvif = _candidate({**INSIDE, "wrong_subnet": True, "recorder_network": RECORDER})
    assert not onvif.can_fix_ip
    assert "maker's tool or web page" in (onvif.ip_fix_hint or "")
    assert "Fix IP moves it" in (_candidate(HIKVISION).ip_fix_hint or "")
    # A camera on the network needs no fix, whatever the backend says.
    assert not _candidate({**HIKVISION, "wrong_subnet": False}).can_fix_ip


def test_how_a_device_was_found_names_each_makers_discovery() -> None:
    assert "Found by Dahua DHDiscover" in _candidate(DAHUA).details
    assert "Found by Xiongmai discovery" in _candidate(XIONGMAI).details
    both = _candidate({**HIKVISION, "found_by": ["sadp", "onvif", "dahua"]})
    assert "Found by Hikvision SADP, ONVIF, Dahua DHDiscover" in both.details


def test_older_answers_without_the_new_fields_still_read() -> None:
    old = _candidate(
        {"candidate_id": "o", "address": "192.168.1.9", "state": "ready", "wrong_subnet": "yes"}
    )
    assert not old.wrong_subnet and old.ip_fix_support is None
    assert old.initialized is None and old.dhcp_enabled is None
    assert old.status_text == "Ready" and old.can_add


def test_supported_brands_are_named_with_more_to_come() -> None:
    for family in OFF_SUBNET_FAMILIES:
        assert family in SUPPORTED_BRANDS_TEXT
    assert set(IP_FIX_FAMILIES) <= set(OFF_SUBNET_FAMILIES)
    assert "Dahua / Amcrest / Lorex IP / Imou" not in IP_FIX_FAMILIES
    assert "ONVIF" in SUPPORTED_BRANDS_TEXT
    assert "Dahua-family cameras are found but their address is not changed" in (
        SUPPORTED_BRANDS_TEXT
    )
    assert "More brands will be added over time." in SUPPORTED_BRANDS_TEXT


def test_a_fix_plan_reads_its_modes_and_whether_it_asks_a_user_name() -> None:
    plan = IpFixPlan.from_dict(PLAN)
    assert plan.offers_dhcp and not plan.asks_username
    assert (plan.proposed_address, plan.gateway, plan.max_attempts) == (
        "192.168.1.21",
        "192.168.1.1",
        2,
    )
    xm = IpFixPlan.from_dict(XM_PLAN)
    assert not xm.offers_dhcp and xm.asks_username and xm.model is None
    odd = IpFixPlan.from_dict({**PLAN, "modes": ["bootp", 3], "max_attempts": True})
    assert odd.modes == ("static",) and odd.max_attempts == 0


def test_a_fix_status_tolerates_unknown_states_and_has_a_tone() -> None:
    done = IpFixStatus.from_dict(
        {"fix_id": "f", "state": "succeeded", "mac": "m", "new_address": "192.168.1.21"}
    )
    assert (done.tone, done.running, done.new_address) == ("success", False, "192.168.1.21")
    assert IpFixStatus.from_dict({"fix_id": "f", "state": "running"}).running
    assert IpFixStatus.from_dict({"fix_id": "f", "state": "refused"}).tone == "error"
    assert IpFixStatus.from_dict({"fix_id": "f", "state": "cancelled"}).tone == "muted"
    assert IpFixStatus.from_dict({"fix_id": "f", "state": "exploded"}).state == "failed"


def test_mac_addresses_match_however_they_are_written() -> None:
    assert same_mac("BC-BA-C2-00-00-40", "bc:ba:c2:00:00:40")
    assert same_mac("bcbac2000040", "bc:ba:c2:00:00:40")
    assert not same_mac("bc:ba:c2:00:00:41", "bc:ba:c2:00:00:40")
    assert not same_mac(None, "bc:ba:c2:00:00:40")
    assert not same_mac("bc:ba", "bc:ba")


@pytest.mark.parametrize(
    ("address", "mask", "gateway", "problem"),
    [
        ("192.168.1.21", "255.255.255.0", "192.168.1.1", None),
        ("10.1.2.3", "255.0.0.0", "10.0.0.1", None),
        ("camera", "255.255.255.0", "192.168.1.1", "new address"),
        ("192.168.1.21", "255.255.0.255", "192.168.1.1", "subnet mask"),
        ("192.168.1.21", "255.255.255.255", "192.168.1.1", "between"),
        ("192.168.1.0", "255.255.255.0", "192.168.1.1", "not a device address"),
        ("192.168.1.255", "255.255.255.0", "192.168.1.1", "not a device address"),
        ("192.168.1.21", "255.255.255.0", "", "gateway"),
        ("192.168.1.21", "255.255.255.0", "192.168.2.1", "is not on"),
        ("192.168.1.21", "255.255.255.0", "192.168.1.21", "own address"),
    ],
)
def test_a_typed_static_address_is_checked_before_it_is_sent(
    address: str, mask: str, gateway: str, problem: str | None
) -> None:
    found = check_ip_fix(address, mask, gateway)
    if problem is None:
        assert found is None
    else:
        assert found is not None and problem in found


# ---------------------------------------------------------------------------
# The search list
# ---------------------------------------------------------------------------


def test_wrong_subnet_devices_show_a_badge_their_mac_and_cannot_be_ticked(qtbot: object) -> None:
    dlg = _dialog(qtbot, HIKVISION, DAHUA, INSIDE)
    assert dlg._results_table.columnCount() == 4
    assert dlg._results_table.horizontalHeaderItem(3).text() == "MAC"
    # The camera that can be added comes first.
    assert next(c.candidate_id for _, c in dlg._rows()) == "in"
    row = _row_of(dlg, "hik")
    status = dlg._results_table.item(row, 2)
    assert status.text() == "Wrong subnet"
    assert status.foreground().color() == QColor(active_colors().warning)
    assert dlg._results_table.item(row, 3).text() == "bc:ba:c2:00:00:40"
    assert dlg._results_table.item(row, 1).toolTip().startswith("Wrong subnet: camera is on")
    title = dlg._results_table.item(row, 0)
    assert not title.flags() & Qt.ItemFlag.ItemIsUserCheckable
    assert {c.candidate_id for c in dlg._ticked_candidates()} == {"in"}
    assert "2 are on the wrong subnet" in dlg._search_status.text()
    # The tab says which cameras it finds on other subnets and fixes.
    assert dlg._brands_label.text() == SUPPORTED_BRANDS_TEXT


def test_selecting_a_device_says_whether_fix_ip_can_move_it(qtbot: object) -> None:
    dlg = _dialog(qtbot, HIKVISION, DAHUA, INACTIVE, XIONGMAI, INSIDE)
    assert dlg._fix_btn.isVisibleTo(dlg)
    assert not dlg._fix_btn.isEnabled()

    _select(dlg, "hik")
    assert dlg._fix_btn.isEnabled()
    assert not dlg._use_btn.isEnabled()
    assert dlg._fix_status.isVisibleTo(dlg)
    assert "Fix IP moves it" in dlg._fix_status.text()
    assert dlg._fix_status.property("tone") == "info"

    _select(dlg, "dh")
    assert not dlg._fix_btn.isEnabled()
    assert "Dahua-family cameras are found only" in dlg._fix_status.text()
    assert "Dahua-family" in dlg._fix_btn.toolTip()
    assert dlg._fix_status.property("tone") == "warning"

    _select(dlg, "new")
    assert not dlg._fix_btn.isEnabled()
    assert "activate it first" in dlg._fix_status.text()

    _select(dlg, "xm")
    assert dlg._fix_btn.isEnabled()

    # A camera on the network: no hint, and nothing to fix.
    _select(dlg, "in")
    assert not dlg._fix_btn.isEnabled()
    assert not dlg._fix_status.isVisibleTo(dlg)


def test_fix_ip_is_not_offered_to_someone_who_is_not_an_admin(
    qtbot: object, monkeypatch: pytest.MonkeyPatch
) -> None:
    monkeypatch.setattr(camera_dialog, "may", lambda role: role != "admin")
    dlg = _dialog(qtbot, HIKVISION)
    assert not dlg._fix_btn.isVisibleTo(dlg)


# ---------------------------------------------------------------------------
# The confirmation
# ---------------------------------------------------------------------------


def test_the_confirmation_names_the_camera_and_sends_nothing_without_a_password(
    qtbot: object,
) -> None:
    dlg = IpFixDialog(IpFixPlan.from_dict(PLAN), _candidate(HIKVISION))
    qtbot.addWidget(dlg)  # type: ignore[attr-defined]
    assert dlg.mac_label.text() == "bc:ba:c2:00:00:40"
    assert dlg.address_edit.text() == "192.168.1.21"
    assert (dlg.mask_edit.text(), dlg.gateway_edit.text()) == ("255.255.255.0", "192.168.1.1")
    assert dlg.dhcp_radio.isVisibleTo(dlg)  # Hikvision cameras take DHCP
    assert not dlg.user_edit.isVisibleTo(dlg)
    assert "SADP (UDP 37020)" in dlg.how_label.text()
    assert "stops after 2 refused passwords" in dlg.how_label.text()
    assert dlg.change_button.text() == "Change Address"
    assert not dlg.change_button.isEnabled()
    assert not dlg.error.isVisibleTo(dlg)  # an empty password is not an error yet

    dlg.password_edit.setText("pä55")
    assert dlg.change_button.isEnabled()
    assert dlg.request() == {
        "candidate_id": "hik",
        "confirm_mac": "bc:ba:c2:00:00:40",
        "mode": "static",
        "username": "admin",
        "address": "192.168.1.21",
        "subnet_mask": "255.255.255.0",
        "gateway": "192.168.1.1",
    }
    assert "pä55" not in str(dlg.request())
    assert dlg.password() == "pä55"

    dlg.address_edit.setText("192.168.2.30")
    assert not dlg.change_button.isEnabled()
    assert dlg.error.isVisibleTo(dlg)
    assert "is not on" in dlg.error.text()

    dlg.dhcp_radio.setChecked(True)
    assert dlg.change_button.isEnabled()  # DHCP needs no address
    assert dlg.request() == {
        "candidate_id": "hik",
        "confirm_mac": "bc:ba:c2:00:00:40",
        "mode": "dhcp",
        "username": "admin",
    }


def test_a_xiongmai_camera_is_given_a_fixed_address_with_its_admin_user(qtbot: object) -> None:
    dlg = IpFixDialog(IpFixPlan.from_dict(XM_PLAN), _candidate(XIONGMAI))
    qtbot.addWidget(dlg)  # type: ignore[attr-defined]
    assert not dlg.dhcp_radio.isVisibleTo(dlg)
    assert dlg.user_edit.isVisibleTo(dlg)
    dlg.password_edit.setText("secret")
    dlg.user_edit.setText("")
    assert not dlg.change_button.isEnabled()
    assert "username" in (dlg.problem() or "")
    dlg.user_edit.setText("operator")
    dlg.dhcp_radio.setChecked(True)  # hidden: cannot be chosen
    assert dlg.mode == "static"
    assert dlg.request()["username"] == "operator"
    assert dlg.request()["address"] == "192.168.1.21"


# ---------------------------------------------------------------------------
# The background change
# ---------------------------------------------------------------------------


def test_the_change_runs_off_the_ui_and_sends_the_password_only_once(
    backend: FakeBackend,
) -> None:
    running = {"fix_id": "f1", "state": "running", "mac": PLAN["mac"], "mode": "static"}
    done = {
        **running,
        "state": "succeeded",
        "new_address": "192.168.1.21",
        "message": "Done: the camera took the address 192.168.1.21.",
    }
    backend.answers = {
        "camera.discovery.ip_fix": [running],
        "camera.discovery.ip_fix_status": [running, done],
    }
    params = {"candidate_id": "hik", "confirm_mac": PLAN["mac"], "mode": "static"}
    worker = camera_dialog._IpFixWorker(ENDPOINT, params, "pä55")
    received: list[object] = []
    worker.done.connect(received.append)
    worker.run()
    assert received == [done]
    assert [c[0] for c in backend.calls] == [
        "camera.discovery.ip_fix",
        "camera.discovery.ip_fix_status",
        "camera.discovery.ip_fix_status",
    ]
    start = backend.calls[0][1]
    assert base64.b64decode(start["password_b64"]).decode() == "pä55"
    assert all("password_b64" not in call[1] for call in backend.calls[1:])


def test_stopping_the_change_tells_the_recorder_once(backend: FakeBackend) -> None:
    running = {"fix_id": "f1", "state": "running", "mac": PLAN["mac"], "mode": "static"}
    cancelled = {**running, "state": "cancelled", "message": "Stopped."}
    backend.answers = {
        "camera.discovery.ip_fix": [running],
        "camera.discovery.ip_fix_cancel": [{"cancelled": True}],
        "camera.discovery.ip_fix_status": [running, cancelled],
    }
    worker = camera_dialog._IpFixWorker(ENDPOINT, {"candidate_id": "hik"}, "x")
    worker.stop()
    received: list[object] = []
    worker.done.connect(received.append)
    worker.run()
    assert received == [cancelled]
    assert [c[0] for c in backend.calls].count("camera.discovery.ip_fix_cancel") == 1
    assert ("camera.discovery.ip_fix_cancel", {"fix_id": "f1"}) in backend.calls


def test_a_refused_start_comes_back_as_the_error(backend: FakeBackend) -> None:
    refused = IpcError(-32003, LOCAL_ONLY)
    backend.answers = {"camera.discovery.ip_fix": [refused]}
    worker = camera_dialog._IpFixWorker(ENDPOINT, {"candidate_id": "hik"}, "x")
    received: list[object] = []
    worker.done.connect(received.append)
    worker.run()
    assert received == [refused]


# ---------------------------------------------------------------------------
# The whole flow in the dialog
# ---------------------------------------------------------------------------


class _Started:
    def __init__(self) -> None:
        self.calls: list[tuple[IpFixPlan, dict, str]] = []

    def __call__(self, plan: IpFixPlan, params: dict, password: str) -> None:
        self.calls.append((plan, params, password))


def test_a_confirmed_fix_is_started_and_a_declined_one_sends_nothing(
    qtbot: object, monkeypatch: pytest.MonkeyPatch
) -> None:
    dlg = _dialog(qtbot, HIKVISION)
    started = _Started()
    monkeypatch.setattr(dlg, "_start_ip_fix", started)
    candidate = _candidate(HIKVISION)

    monkeypatch.setattr(dlg, "_ask_ip_fix", lambda plan, c: None)
    dlg._on_fix_plan(candidate, PLAN)
    assert started.calls == []
    assert dlg._fix_status.text() == "Nothing was sent to the camera."

    asked: list[IpFixPlan] = []

    def confirm(plan: IpFixPlan, c: Candidate) -> tuple[dict, str]:
        asked.append(plan)
        return {"candidate_id": "hik", "confirm_mac": plan.mac, "mode": "dhcp"}, "secret"

    monkeypatch.setattr(dlg, "_ask_ip_fix", confirm)
    dlg._on_fix_plan(candidate, PLAN)
    assert asked[0].mac == "bc:ba:c2:00:00:40"
    assert started.calls[0][1]["mode"] == "dhcp"
    assert started.calls[0][2] == "secret"


def test_a_fix_refused_by_the_recorder_is_shown_and_nothing_is_asked(
    qtbot: object, monkeypatch: pytest.MonkeyPatch
) -> None:
    dlg = _dialog(qtbot, HIKVISION)
    monkeypatch.setattr(dlg, "_ask_ip_fix", lambda plan, c: pytest.fail("asked"))
    dlg._on_fix_plan(_candidate(HIKVISION), IpcError(-32003, LOCAL_ONLY))
    assert dlg._fix_status.text() == LOCAL_ONLY
    assert dlg._fix_status.property("tone") == "error"


def test_a_running_fix_can_be_stopped_from_its_button(qtbot: object) -> None:
    dlg = _dialog(qtbot, HIKVISION)

    class Running:
        stopped = False

        def stop(self) -> None:
            self.stopped = True

    running = Running()
    dlg._fix_worker = running  # type: ignore[assignment]
    dlg._sync_fix_button()
    assert dlg._fix_btn.text() == "Stop Fix" and dlg._fix_btn.isEnabled()
    dlg._on_fix_ip()
    assert running.stopped
    assert dlg._fix_status.text() == "Stopping…"
    dlg._on_fix_done(
        {"fix_id": "f", "state": "cancelled", "mac": PLAN["mac"], "message": "Stopped."}
    )
    assert dlg._fix_worker is None
    assert dlg._fix_btn.text() == "Fix IP…"
    assert dlg._fix_status.text() == "Stopped."
    assert dlg._fixed_mac is None


def test_a_wrong_password_is_reported_without_searching_again(
    qtbot: object, monkeypatch: pytest.MonkeyPatch
) -> None:
    dlg = _dialog(qtbot, HIKVISION)
    monkeypatch.setattr(dlg, "_start_scan", lambda scope: pytest.fail("searched"))
    message = "The camera did not accept that password; NeuroWatch stops there."
    dlg._on_fix_done({"fix_id": "f", "state": "refused", "mac": PLAN["mac"], "message": message})
    assert dlg._fix_status.text() == message
    assert dlg._fix_status.property("tone") == "error"
    assert dlg._fixed_mac is None


def test_after_a_fix_the_search_runs_again_and_offers_the_moved_camera(
    qtbot: object, monkeypatch: pytest.MonkeyPatch
) -> None:
    dlg = _dialog(qtbot, HIKVISION, INSIDE)
    dlg.show()
    dlg._fix_plan = IpFixPlan.from_dict(PLAN)
    scopes: list[dict] = []
    monkeypatch.setattr(dlg, "_start_scan", scopes.append)
    monkeypatch.setattr(dlg, "RESCAN_DELAY_MS", 0)
    dlg._on_fix_done(
        {
            "fix_id": "f",
            "state": "succeeded",
            "mac": "bc:ba:c2:00:00:40",
            "mode": "static",
            "new_address": "192.168.1.21",
            "message": "Done: the camera took the address 192.168.1.21.",
        }
    )
    assert "Searching again" in dlg._fix_status.text()
    qtbot.waitUntil(lambda: bool(scopes))  # type: ignore[attr-defined]
    assert scopes == [{"scope": "current"}]

    moved = {
        **HIKVISION,
        "candidate_id": "hik2",
        "address": "192.168.1.21",
        "state": "credentials_needed",
        "mac": "BC-BA-C2-00-00-40",
        "wrong_subnet": False,
        "recorder_network": None,
        "ip_fix_support": None,
    }
    dlg._on_scan_done(
        {"scan_id": "s2", "status": "complete", "scope": "192.168.1.0/24", "candidates": [moved]}
    )
    assert dlg._selected_candidate() is not None
    assert dlg._selected_candidate().candidate_id == "hik2"  # type: ignore[union-attr]
    assert {c.candidate_id for c in dlg._ticked_candidates()} == {"hik2"}
    assert "is now at 192.168.1.21" in dlg._fix_status.text()
    assert dlg._fix_status.property("tone") == "success"
    assert dlg._ok_btn.text() == "Add 1 Camera"
    assert dlg._fixed_mac is None


def test_a_moved_camera_that_has_not_answered_yet_is_explained(qtbot: object) -> None:
    dlg = _dialog(qtbot)
    dlg._fixed_mac = "bc:ba:c2:00:00:40"
    dlg._on_scan_done(
        {"scan_id": "s2", "status": "complete", "scope": "192.168.1.0/24", "candidates": []}
    )
    assert "has not answered on this network yet" in dlg._fix_status.text()
    assert dlg._fix_status.property("tone") == "warning"
    assert dlg._fixed_mac is None


def test_a_typed_range_is_searched_again_on_the_recorders_network(qtbot: object) -> None:
    dlg = _dialog(qtbot)
    dlg._net_combo.setCurrentIndex(dlg._net_combo.count() - 1)  # Another range…
    dlg._fix_plan = IpFixPlan.from_dict(PLAN)
    assert dlg._rescan_scope() == {"scope": "cidr", "cidr": RECORDER}
    # A network too big for one search: the recorder's own network instead.
    dlg._fix_plan = IpFixPlan.from_dict({**PLAN, "recorder_network": "10.0.0.5/16"})
    assert dlg._rescan_scope() == {"scope": "current"}
    dlg._net_combo.setCurrentIndex(0)
    assert dlg._rescan_scope() == {"scope": "current"}


def test_closing_the_dialog_stops_a_running_fix(qtbot: object) -> None:
    dlg = _dialog(qtbot, HIKVISION)

    class Running:
        stopped = False

        def __init__(self) -> None:
            from PySide6.QtCore import QObject, Signal

            class Signals(QObject):
                progress = Signal(object)
                done = Signal(object)

            self._signals = Signals()
            self.progress = self._signals.progress
            self.done = self._signals.done

        def stop(self) -> None:
            self.stopped = True

        def isRunning(self) -> bool:  # noqa: N802 - Qt's name
            return False

    running = Running()
    running.progress.connect(dlg._on_fix_progress)
    running.done.connect(dlg._on_fix_done)
    dlg._fix_worker = running  # type: ignore[assignment]
    dlg._fixed_mac = "bc:ba:c2:00:00:40"
    dlg.reject()
    assert running.stopped
    assert dlg._fix_worker is None and dlg._fixed_mac is None
    # A late answer from the stopped change no longer reaches the dialog.
    running.done.emit({"fix_id": "f", "state": "succeeded", "mac": PLAN["mac"]})
    assert dlg._fixed_mac is None
