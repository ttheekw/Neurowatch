"""Settings → Cloud: whether the web portal may add this computer's USB cameras."""

from __future__ import annotations

from neurowatch.cloud.link_panel import CloudLinkPanel
from neurowatch.cloud.web_permissions import WebPermissionsPanel
from neurowatch.dialogs.settings_dialog import SettingsDialog


class _Recorder:
    def __init__(self, web_portal: dict | None, refuses: bool = False) -> None:
        self.web_portal = web_portal
        self.refuses = refuses
        self.saved: list[dict] = []

    def __call__(self, method: str, params: dict, timeout: float) -> dict:
        if method == "config.set":
            self.saved.append(params)
            if self.refuses:
                raise RuntimeError("not allowed")
            self.web_portal = dict(params["web_portal"])
            return {"ok": True}
        if method == "config.get":
            return {} if self.web_portal is None else {"web_portal": dict(self.web_portal)}
        return {"phase": "unlinked"}


def _panel(qtbot, recorder: _Recorder) -> WebPermissionsPanel:
    panel = WebPermissionsPanel(recorder)
    qtbot.addWidget(panel)
    panel.refresh()
    qtbot.waitUntil(lambda: not panel._busy)
    return panel


def test_it_is_off_until_chosen_and_saved_at_once(app, qtbot):
    recorder = _Recorder({"add_usb_cameras": False})
    panel = _panel(qtbot, recorder)
    assert not panel.isHidden()
    assert not panel.usb_check.isChecked()
    assert recorder.saved == [], "showing it saves nothing"

    panel.usb_check.click()
    qtbot.waitUntil(lambda: not panel._busy)
    assert recorder.saved == [{"web_portal": {"add_usb_cameras": True}}]
    assert panel.usb_check.isChecked() and panel.usb_check.isEnabled()


def test_a_choice_that_was_not_saved_is_not_shown_as_saved(app, qtbot):
    recorder = _Recorder({"add_usb_cameras": True}, refuses=True)
    panel = _panel(qtbot, recorder)
    panel.usb_check.click()
    qtbot.waitUntil(lambda: not panel._busy)
    assert panel.usb_check.isChecked(), "still on, as the recorder has it"
    assert "could not be saved" in panel.error_label.text()
    assert len(recorder.saved) == 1


def test_an_older_recorder_and_an_unlinked_one_show_nothing(app, qtbot):
    assert _panel(qtbot, _Recorder(None)).isHidden()

    unlinked = CloudLinkPanel(rpc=_Recorder({"add_usb_cameras": True}))
    qtbot.addWidget(unlinked)
    qtbot.waitUntil(lambda: not unlinked._busy)
    assert unlinked.permissions_panel.isHidden()


def test_saving_the_settings_window_keeps_the_choice(app, qtbot, monkeypatch):
    """The window sends its copy of the settings on Save, from before the box
    was ticked: that switched the choice off again."""
    monkeypatch.setattr(SettingsDialog, "_scan_drives", lambda self: None)
    monkeypatch.setattr(SettingsDialog, "_read_archive_status", lambda self: None)
    dialog = SettingsDialog({"web_portal": {"add_usb_cameras": False}, "site_name": "Office"})
    qtbot.addWidget(dialog)
    sent = dialog.get_config()
    assert "web_portal" not in sent
    assert sent["site_name"] == "Office"
