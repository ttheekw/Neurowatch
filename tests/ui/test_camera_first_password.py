"""A new camera without a password: what the Add Camera search offers.

The recorder sets the password (``camera.first_password.*``); these tests
cover who is offered it, that nothing is sent before the operator said the
password is saved, what each ending says, and how the search goes on. A fake
client stands in for the recorder.
"""

from __future__ import annotations

import base64

import pytest
from PySide6.QtCore import Qt
from PySide6.QtWidgets import QDialog, QLabel

from neurowatch.dialogs import camera_dialog, first_password_dialog
from neurowatch.dialogs.first_password_dialog import LABEL_CODE, SET, FirstPasswordDialog
from neurowatch.ipc.sync_client import BackendOfflineError, IpcError
from neurowatch.models.camera_first_password import (
    FirstPasswordStatus,
    advice_for,
    can_ask,
    family_of,
    needs_first_password,
    password_problem,
    suggest_password,
    web_page_url,
)
from neurowatch.models.discovery import Candidate
from neurowatch.theme import apply_dialog_theme

ENDPOINT = "unix:/tmp/neurowatch-test.sock"
PASSWORD = "Garden-7tree"
MAC = "bc:ba:c2:00:00:41"

NEW_HIKVISION = {
    "candidate_id": "new",
    "address": "192.168.1.64",
    "state": "unavailable",
    "manufacturer": "Hikvision",
    "model": "DS-2CD1043G0-I",
    "found_by": ["sadp"],
    "mac": MAC,
    "activated": False,
}
READY = {**NEW_HIKVISION, "candidate_id": "new2", "state": "credentials_needed", "activated": True}
NEW_EZVIZ = {**NEW_HIKVISION, "candidate_id": "ez", "model": "CS-H8c-R200-1K3WKFL"}
NEW_DAHUA = {
    "candidate_id": "dh",
    "address": "192.168.1.108",
    "state": "unavailable",
    "manufacturer": "Dahua",
    "model": "IPC-HFW1230S",
    "found_by": ["dahua"],
    "mac": "3c:ef:8c:00:00:01",
    "initialized": False,
}
OTHER = {
    "candidate_id": "other",
    "address": "192.168.1.70",
    "state": "credentials_needed",
    "manufacturer": "Axis",
    "found_by": ["onvif"],
    "mac": "ac:cc:8e:00:00:01",
}

PLAN = "camera.first_password.plan"
START = "camera.first_password.start"
STATUS = "camera.first_password.status"
CANCEL = "camera.first_password.cancel"
YES = {"can_set": True, "username": "admin", "min_length": 8, "max_length": 16}


def _job(state: str, *, sent: bool = True, message: str = "") -> dict:
    return {"job_id": "j", "state": state, "sent": sent, "message": message}


def _candidate(raw: dict) -> Candidate:
    return Candidate.from_dict(raw)


class FakeRecorder:
    def __init__(self) -> None:
        self.answers: dict[str, list[object]] = {
            PLAN: [YES],
            START: [_job("running", sent=False)],
            STATUS: [_job("succeeded")],
            CANCEL: [{"cancelled": True}],
        }
        self.calls: list[tuple[str, dict]] = []

    def __call__(self, endpoint: str | None = None) -> FakeRecorder:
        assert endpoint == ENDPOINT
        return self

    def call(self, method: str, params: dict | None = None, timeout: float | None = None) -> object:
        self.calls.append((method, dict(params or {})))
        queue = self.answers[method]
        answer = queue.pop(0) if len(queue) > 1 else queue[0]
        if isinstance(answer, Exception):
            raise answer
        return answer

    def methods(self) -> list[str]:
        return [method for method, _ in self.calls]


@pytest.fixture
def recorder(monkeypatch: pytest.MonkeyPatch) -> FakeRecorder:
    fake = FakeRecorder()
    monkeypatch.setattr(first_password_dialog, "SyncIpcClient", fake)
    monkeypatch.setattr(first_password_dialog._SetWorker, "POLL_MS", 5)
    return fake


def _open(qtbot, raw: dict = NEW_HIKVISION) -> FirstPasswordDialog:
    dialog = FirstPasswordDialog(_candidate(raw), ENDPOINT)
    qtbot.addWidget(dialog)
    qtbot.waitUntil(lambda: dialog._plan_worker is None, timeout=3000)
    return dialog


def _fill(dialog: FirstPasswordDialog, password: str = PASSWORD) -> None:
    dialog.password_edit.setText(password)
    dialog.repeat_edit.setText(password)
    dialog.saved_box.setChecked(True)


def _ended(qtbot, dialog: FirstPasswordDialog) -> None:
    qtbot.waitUntil(lambda: dialog._set_worker is None, timeout=3000)


# -- Which cameras, and what they are told --------------------------------


def test_only_a_camera_that_says_it_has_no_password_is_offered_one() -> None:
    assert needs_first_password(_candidate(NEW_HIKVISION))
    assert needs_first_password(_candidate(NEW_DAHUA))
    for raw in (READY, OTHER, {**NEW_DAHUA, "initialized": True}):
        assert not needs_first_password(_candidate(raw))
    assert not needs_first_password(None)
    assert family_of(_candidate(NEW_HIKVISION)) == "hikvision"
    assert family_of(_candidate(NEW_DAHUA)) is None
    assert family_of(_candidate(NEW_EZVIZ)) == "hikvision"  # over SADP
    away = {"wrong_subnet": True}
    assert can_ask(_candidate(NEW_EZVIZ)) and can_ask(_candidate({**NEW_HIKVISION, **away}))
    assert not can_ask(_candidate(NEW_DAHUA))  # its steps are shown instead
    assert not can_ask(_candidate({**NEW_HIKVISION, "mac": None}))


def test_the_advice_fits_the_camera() -> None:
    hikvision = advice_for(_candidate(NEW_HIKVISION))
    assert hikvision.web_page and not hikvision.label_code
    assert any("SADP" in step for step in hikvision.steps)
    dahua = advice_for(_candidate(NEW_DAHUA))
    assert any("ConfigTool" in step for step in dahua.steps)
    ezviz = advice_for(_candidate(NEW_EZVIZ))
    assert ezviz.label_code and not ezviz.web_page  # it has no page
    assert "label" in ezviz.steps[0] and "admin" in ezviz.steps[0]
    away = advice_for(_candidate({**NEW_HIKVISION, "wrong_subnet": True}))
    assert not away.web_page and "another network" in away.steps[0]


def test_only_a_plain_address_becomes_a_page() -> None:
    assert web_page_url("192.168.1.64") == "http://192.168.1.64/"
    for bad in ("", "camera.local", "192.168.1.64/x", "1.2.3.4@evil.example"):
        assert web_page_url(bad) is None


def test_passwords_follow_the_cameras_rules() -> None:
    assert password_problem(PASSWORD) is None
    for bad in ("Ab1-", "alllowercase", "Garden 7tree", "Gärten-7baum", "myAdmin-77"):
        assert password_problem(bad), bad
    assert password_problem("Garden-7tree-long")
    made = {suggest_password() for _ in range(200)}
    assert len(made) == 200
    for password in made:
        assert password_problem(password) is None


def test_an_unknown_state_is_never_taken_for_a_failure_after_sending() -> None:
    assert FirstPasswordStatus.from_dict(_job("new state")).state == "unsure"
    assert FirstPasswordStatus.from_dict(_job("new state", sent=False)).state == "failed"


# -- The dialog -----------------------------------------------------------


def test_nothing_is_sent_before_the_password_is_said_to_be_saved(qtbot, recorder) -> None:
    dialog = _open(qtbot)
    assert not dialog._form.isHidden() and dialog._advice.isHidden()
    assert MAC in dialog.mac_label.text()
    assert not dialog.set_button.isEnabled()
    dialog.password_edit.setText(PASSWORD)
    dialog.repeat_edit.setText("Garden-7treee")
    assert "not the same" in dialog.status.text()
    assert not dialog.saved_box.isEnabled()
    dialog.repeat_edit.setText(PASSWORD)
    assert dialog.saved_box.isEnabled() and not dialog.set_button.isEnabled()
    dialog._set_password()
    dialog.saved_box.setChecked(True)
    assert dialog.set_button.isEnabled()
    # A changed password has to be saved again.
    dialog.password_edit.setText(PASSWORD + "s")
    dialog.repeat_edit.setText(PASSWORD + "s")
    assert not dialog.saved_box.isChecked() and not dialog.set_button.isEnabled()
    assert recorder.methods() == [PLAN]


def test_enter_does_not_send_or_close(qtbot, recorder) -> None:
    dialog = _open(qtbot)
    dialog.show()
    dialog.password_edit.setText(PASSWORD)
    dialog.repeat_edit.setText(PASSWORD)
    qtbot.keyClick(dialog.repeat_edit, Qt.Key.Key_Return)
    assert dialog.isVisible() and recorder.methods() == [PLAN]


def test_the_password_is_set_and_handed_back(qtbot, recorder) -> None:
    recorder.answers[STATUS] = [_job("running"), _job("succeeded")]
    dialog = _open(qtbot)
    _fill(dialog)
    dialog.set_button.click()
    _ended(qtbot, dialog)
    assert dialog.outcome == SET
    assert dialog.result() == QDialog.DialogCode.Accepted
    assert dialog.password() == PASSWORD
    sent = [params for method, params in recorder.calls if method == START]
    assert sent == [
        {
            "family": "hikvision",
            "address": "192.168.1.64",
            "mac": MAC,
            "saved": True,
            "password_b64": base64.b64encode(PASSWORD.encode()).decode(),
        }
    ]
    others = [params for method, params in recorder.calls if method != START]
    assert not any("password_b64" in params for params in others)


def test_a_suggested_password_can_be_read_and_copied(qtbot, recorder) -> None:
    from PySide6.QtGui import QGuiApplication

    dialog = _open(qtbot)
    dialog.suggest_button.click()
    assert dialog.show_box.isChecked() and dialog.problem() is None
    assert not dialog.saved_box.isChecked()
    dialog.copy_button.click()
    assert QGuiApplication.clipboard().text() == dialog.password_edit.text()


def test_a_refusal_is_shown_and_another_password_can_be_tried(qtbot, recorder) -> None:
    recorder.answers[STATUS] = [_job("failed", message="The camera refused this password.")]
    dialog = _open(qtbot)
    _fill(dialog)
    dialog.set_button.click()
    _ended(qtbot, dialog)
    assert "refused" in dialog.status.text()
    assert dialog.password_edit.isEnabled() and dialog.set_button.isEnabled()
    assert dialog.outcome is None and dialog.password() == ""


@pytest.mark.parametrize("lost", [True, False])
def test_an_unknown_end_never_offers_a_second_password(qtbot, recorder, lost: bool) -> None:
    recorder.answers[STATUS] = (
        [BackendOfflineError("gone")]
        if lost
        else [_job("unsure", message="Keep the password you saved.")]
    )
    dialog = _open(qtbot)
    _fill(dialog)
    dialog.set_button.click()
    _ended(qtbot, dialog)
    assert "password you saved" in dialog.status.text()
    assert dialog.set_button.isHidden() and not dialog.password_edit.isEnabled()
    assert dialog.close_button.isEnabled() and dialog.outcome is None


def test_it_stops_before_sending_and_stays_open_after(qtbot, recorder) -> None:
    waiting = _job("running", sent=False)
    recorder.answers[STATUS] = [waiting, _job("cancelled", sent=False)]
    dialog = _open(qtbot)
    dialog.show()
    _fill(dialog)
    dialog.set_button.click()
    dialog.reject()
    assert dialog.isVisible()
    _ended(qtbot, dialog)
    assert CANCEL in recorder.methods()
    assert not dialog.isVisible() and dialog.outcome is None

    recorder.answers[STATUS] = [_job("running")]
    dialog = _open(qtbot)
    dialog.show()
    _fill(dialog)
    dialog.set_button.click()
    qtbot.waitUntil(lambda: dialog._sent, timeout=3000)
    dialog.reject()
    assert dialog.isVisible() and not dialog.close_button.isEnabled()
    recorder.answers[STATUS] = [_job("succeeded")]
    _ended(qtbot, dialog)
    assert dialog.outcome == SET


@pytest.mark.parametrize(
    "answer",
    [
        {"can_set": False, "message": "NeuroWatch cannot set the first password of this make yet."},
        IpcError(-32003, "Only on this recorder's desktop."),
        BackendOfflineError("offline"),
    ],
)
def test_a_camera_neurowatch_cannot_set_gets_the_steps(qtbot, recorder, answer) -> None:
    recorder.answers[PLAN] = [answer]
    dialog = _open(qtbot)
    assert dialog._form.isHidden() and not dialog._advice.isHidden()
    assert dialog.set_button.isHidden() and not dialog.page_button.isHidden()
    assert dialog.status.text()


def test_an_ezviz_gets_a_password_or_goes_on_with_its_label_code(qtbot, recorder) -> None:
    dialog = _open(qtbot, NEW_EZVIZ)
    assert not dialog._form.isHidden() and dialog.code_button.isHidden()
    recorder.answers[PLAN] = [{"can_set": False, "message": "It did not answer."}]
    dialog = _open(qtbot, NEW_EZVIZ)
    assert not dialog.code_button.isHidden() and dialog.page_button.isHidden()
    dialog.code_button.click()
    assert dialog.outcome == LABEL_CODE


def test_closing_while_the_camera_is_asked_is_safe(qtbot, recorder) -> None:
    dialog = FirstPasswordDialog(_candidate(NEW_HIKVISION), ENDPOINT)
    qtbot.addWidget(dialog)
    dialog.show()
    dialog.reject()
    assert dialog._plan_worker is None and not dialog.isVisible()


@pytest.mark.parametrize("theme", ["dark", "light"])
@pytest.mark.parametrize("raw", [NEW_HIKVISION, NEW_EZVIZ])
def test_long_names_stay_inside_and_are_not_formatted(qtbot, recorder, theme, raw) -> None:
    dialog = _open(qtbot, {**raw, "name": "<b>Very long camera name</b> " * 12})
    apply_dialog_theme(dialog, theme)
    dialog.show()
    assert dialog.width() < 900
    assert "<b>" in dialog.intro.text()
    assert dialog.intro.textFormat() == Qt.TextFormat.PlainText
    for label in dialog.findChildren(QLabel):
        if label.isVisible() and label.wordWrap():
            assert label.height() >= label.heightForWidth(label.width()), label.text()


# -- In the Add Camera window ---------------------------------------------


def _scan(*candidates: dict) -> dict:
    return {
        "scan_id": "s",
        "status": "complete",
        "scope": "192.168.1.0/24",
        "candidates": list(candidates),
    }


def _window(qtbot, *candidates: dict) -> camera_dialog.AddEditCameraDialog:
    window = camera_dialog.AddEditCameraDialog(ipc_endpoint=ENDPOINT)
    qtbot.addWidget(window)
    window._on_scan_done(_scan(*candidates))
    return window


def _select(window: camera_dialog.AddEditCameraDialog, candidate_id: str) -> None:
    row = next(row for row, c in window._rows() if c.candidate_id == candidate_id)
    window._results_table.selectRow(row)


def _answer(monkeypatch: pytest.MonkeyPatch, outcome: str | None) -> list[str]:
    """The dialog, answered at once."""
    opened: list[str] = []

    class Answered:
        def __init__(self, candidate: Candidate, endpoint: str | None, parent: object) -> None:
            opened.append(candidate.candidate_id)
            assert endpoint == ENDPOINT
            self.outcome = outcome

        def password(self) -> str:
            return PASSWORD

    monkeypatch.setattr(camera_dialog, "FirstPasswordDialog", Answered)
    monkeypatch.setattr(camera_dialog, "run_dialog", lambda dialog: 1)
    return opened


def test_the_button_is_there_only_for_a_camera_without_a_password(qtbot, monkeypatch) -> None:
    window = _window(qtbot, NEW_HIKVISION, NEW_DAHUA, OTHER)
    assert window._first_password_btn.isHidden()
    for candidate_id, there in (("new", True), ("other", False), ("dh", True)):
        _select(window, candidate_id)
        assert window._first_password_btn.isHidden() is not there, candidate_id
    monkeypatch.setattr(camera_dialog, "may", lambda role: role != "admin")
    _select(window, "new")
    assert window._first_password_btn.isHidden()


def test_a_new_scan_takes_the_button_away(qtbot, monkeypatch) -> None:
    window = _window(qtbot, NEW_HIKVISION)
    _select(window, "new")
    opened = _answer(monkeypatch, None)
    monkeypatch.setattr(camera_dialog._ScanWorker, "start", lambda self: None)
    window._start_scan({"scope": "current"})
    window._on_first_password()
    assert window._first_password_btn.isHidden() and opened == []
    window._scan_worker = None


def test_after_it_only_that_camera_is_ticked_with_its_password(qtbot, monkeypatch) -> None:
    window = _window(qtbot, NEW_HIKVISION, OTHER)
    _select(window, "new")
    _answer(monkeypatch, SET)
    scans: list[dict] = []
    monkeypatch.setattr(window, "_start_scan", scans.append)
    monkeypatch.setattr(window, "RESCAN_DELAY_MS", 0)
    window.show()
    window._first_password_btn.click()
    qtbot.waitUntil(lambda: bool(scans), timeout=2000)
    assert scans == [{"scope": "current"}]
    assert (window._bulk_user.text(), window._bulk_pass.text()) == ("admin", PASSWORD)

    # Not back yet: the other camera must not get this password.
    window._on_scan_done(_scan(OTHER))
    assert window._ticked_candidates() == []
    assert "not answered yet" in window._fix_status.text()
    window._on_scan_done(_scan(OTHER, READY))
    assert [c.candidate_id for c in window._ticked_candidates()] == ["new2"]
    assert "Click Add" in window._fix_status.text()
    # Later searches are as ever.
    assert window._new_password_mac is None


def test_a_camera_on_another_network_goes_on_with_fix_ip(qtbot, monkeypatch) -> None:
    window = _window(qtbot, OTHER)
    window._new_password_mac = MAC
    away = {
        "wrong_subnet": True,
        "state": "unavailable",
        "address": "192.168.8.64",
        "ip_fix_support": "supported",
    }
    window._on_scan_done(_scan(OTHER, {**READY, **away}))
    assert window._ticked_candidates() == []
    assert "press Fix IP" in window._fix_status.text()
    assert window._fix_btn.isEnabled() and window._new_password_mac is None


def test_the_label_code_leads_to_the_camera_tab(qtbot, monkeypatch) -> None:
    window = _window(qtbot, NEW_EZVIZ)
    _select(window, "ez")
    _answer(monkeypatch, LABEL_CODE)
    window._first_password_btn.click()
    assert window._tabs.currentWidget() is window._camera_tab
    assert (window._s_host.text(), window._user.text()) == ("192.168.1.64", "admin")
    assert window._pass.text() == ""
    assert "label" in window._discover_status.text()


def test_closing_the_dialog_changes_nothing(qtbot, monkeypatch) -> None:
    window = _window(qtbot, NEW_HIKVISION, OTHER)
    ticked = [c.candidate_id for c in window._ticked_candidates()]
    _select(window, "new")
    opened = _answer(monkeypatch, None)
    window._first_password_btn.click()
    assert opened == ["new"]
    assert window._new_password_mac is None and window._bulk_pass.text() == ""
    assert [c.candidate_id for c in window._ticked_candidates()] == ticked
