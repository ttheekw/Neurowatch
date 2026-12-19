"""Settings → Cloud → AI assistant on this computer: turning the local
assistant server on and off and choosing what it may ask for."""

from __future__ import annotations

import pytest
from assistant_fakes import FakeRecorder

from neurowatch.cloud.link_panel import CloudLinkPanel
from neurowatch.cloud.local_assistant import AssistantPolicy, AssistantStore


@pytest.fixture
def store(tmp_path) -> AssistantStore:
    return AssistantStore(tmp_path / "local-assistant.json")


def _panel(qtbot, recorder: FakeRecorder, store: AssistantStore) -> CloudLinkPanel:
    panel = CloudLinkPanel(rpc=recorder, assistant_store=store)
    qtbot.addWidget(panel)
    if recorder.linked:
        qtbot.waitUntil(lambda: "cloud.devices.list" in recorder.methods() and not panel._busy)
    else:
        qtbot.waitUntil(lambda: "cloud.status" in recorder.methods() and not panel._busy)
    return panel


def _wait(qtbot, panel: CloudLinkPanel, recorder: FakeRecorder, method: str) -> None:
    qtbot.waitUntil(lambda: method in recorder.methods())
    qtbot.waitUntil(lambda: not panel.assistant_panel.busy)
    qtbot.waitUntil(lambda: recorder.methods()[-1] == "cloud.devices.list" and not panel._busy)


def test_it_is_off_by_default_and_shown_only_while_linked(app, qtbot, store):
    panel = _panel(qtbot, FakeRecorder(linked=False), store)
    assert panel.assistant_panel.isHidden()

    recorder = FakeRecorder()
    panel = _panel(qtbot, recorder, store)
    assistant = panel.assistant_panel
    assert not assistant.isHidden()
    assert assistant.state_label.text() == "Off"
    assert not assistant.on_button.isHidden() and assistant.on_button.isEnabled()
    assert assistant.off_button.isHidden()
    assert assistant.renew_button.isHidden() and assistant.apply_button.isHidden()
    assert assistant.access_combo.currentData() == "view"
    assert not assistant.pictures_check.isChecked()
    assert "add_assistant" not in " ".join(recorder.methods())


def test_turning_it_on_approves_the_assistant_with_the_chosen_policy(app, qtbot, store):
    recorder = FakeRecorder()
    panel = _panel(qtbot, recorder, store)
    assistant = panel.assistant_panel
    assistant.access_combo.setCurrentIndex(assistant.access_combo.findData("manage"))
    assistant.pictures_check.setChecked(True)
    assistant.on_button.click()
    _wait(qtbot, panel, recorder, "cloud.devices.add_assistant")

    (device,) = recorder.devices.values()
    assert device["policy"] == AssistantPolicy.preset("manage", pictures=True).to_wire()
    assert store.load().enabled
    assert assistant.state_label.text() == "On"
    assert "neurowatch mcp" in assistant.detail_label.text()
    assert "approved until" in assistant.detail_label.text()
    assert assistant.on_button.isHidden()
    assert not assistant.off_button.isHidden()
    assert not assistant.renew_button.isHidden()
    assert not assistant.apply_button.isEnabled(), "nothing changed yet"
    # It is listed with the approved devices.
    names = [panel.devices_table.item(r, 0).text() for r in range(panel.devices_table.rowCount())]
    assert device["label"] in names


def test_changing_what_it_may_ask_for_and_renewing(app, qtbot, store):
    recorder = FakeRecorder()
    panel = _panel(qtbot, recorder, store)
    assistant = panel.assistant_panel
    assistant.on_button.click()
    _wait(qtbot, panel, recorder, "cloud.devices.add_assistant")
    first = store.load().device_id

    assistant.pictures_check.setChecked(True)
    assert assistant.apply_button.isEnabled()
    assistant.apply_button.click()
    _wait(qtbot, panel, recorder, "cloud.devices.set_policy")
    assert recorder.devices[first]["policy"]["allow_pictures"] is True
    assert not assistant.apply_button.isEnabled()

    assistant.renew_button.click()
    qtbot.waitUntil(lambda: store.load().device_id != first)
    _wait(qtbot, panel, recorder, "cloud.devices.revoke")
    assert list(recorder.devices) == [store.load().device_id]
    assert assistant.state_label.text() == "On"


def test_turning_it_off_asks_first_and_removes_the_device(app, qtbot, store, monkeypatch):
    from neurowatch.cloud import assistant_panel

    recorder = FakeRecorder()
    panel = _panel(qtbot, recorder, store)
    assistant = panel.assistant_panel
    assistant.on_button.click()
    _wait(qtbot, panel, recorder, "cloud.devices.add_assistant")

    answer = {"yes": False}
    questions: list[str] = []

    def fake_ask(_parent, _title, text, **kwargs):
        questions.append(text)
        assert kwargs.get("destructive") is True
        return answer["yes"]

    monkeypatch.setattr(assistant_panel, "ask", fake_ask)
    assistant.off_button.click()
    assert questions and "cloud.devices.revoke" not in recorder.methods()
    answer["yes"] = True
    assistant.off_button.click()
    _wait(qtbot, panel, recorder, "cloud.devices.revoke")
    assert recorder.devices == {}
    assert not store.load().enabled
    assert assistant.state_label.text() == "Off"
    assert assistant.off_button.isHidden()


def test_a_device_removed_elsewhere_is_shown_and_can_be_turned_on_again(app, qtbot, store):
    recorder = FakeRecorder()
    panel = _panel(qtbot, recorder, store)
    assistant = panel.assistant_panel
    assistant.on_button.click()
    _wait(qtbot, panel, recorder, "cloud.devices.add_assistant")
    recorder.devices.clear()
    panel.refresh_devices()
    qtbot.waitUntil(lambda: assistant.state_label.text() != "On")
    assert "does not accept" in assistant.state_label.text()
    assert "not on the recorder's device list" in assistant.detail_label.text()
    assert assistant.on_button.text() == "Turn on again"
    assistant.on_button.click()
    qtbot.waitUntil(lambda: len(recorder.devices) == 1)
    qtbot.waitUntil(lambda: assistant.state_label.text() == "On")


def test_a_failure_is_shown_and_nothing_is_turned_on(app, qtbot, store):
    recorder = FakeRecorder()
    panel = _panel(qtbot, recorder, store)
    assistant = panel.assistant_panel
    recorder.offline = True
    assistant.on_button.click()
    qtbot.waitUntil(lambda: bool(assistant.error_label.text()))
    assert "Cannot reach the recorder" in assistant.error_label.text()
    assert not store.load().enabled
    qtbot.waitUntil(lambda: not panel._busy and not assistant.busy)
