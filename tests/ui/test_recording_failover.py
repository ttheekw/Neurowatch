"""The failover recording folder: its setting in Settings, its status line and
the headless command."""

from __future__ import annotations

import io
import time

from neurowatch import headless
from neurowatch.dialogs.settings_dialog import SettingsDialog
from neurowatch.models.recording_failover import (
    FailoverStatus,
    failover_path,
    supports_failover,
)


def test_the_setting_is_known_only_when_the_recorder_reports_it() -> None:
    assert not supports_failover({"recording": {"storage_path": "/rec"}})
    assert not supports_failover(None)
    assert supports_failover({"recording": {"failover_path": ""}})
    assert failover_path({"recording": {"failover_path": " /mnt/spare "}}) == "/mnt/spare"
    assert failover_path({"recording": {"failover_path": None}}) == ""
    assert failover_path({"recording": {}}) == ""


def test_status_reads_as_sentences() -> None:
    assert FailoverStatus.from_json(None) == FailoverStatus()
    assert "No failover folder" in FailoverStatus.from_json({"configured": False}).summary()
    ready = FailoverStatus.from_json({"configured": True, "path": "/spare", "ready": True})
    assert not ready.active
    assert ready.summary() == "Ready. Recording goes to the failover folder only if needed."
    missing = FailoverStatus.from_json(
        {"configured": True, "path": "/spare", "ready": False, "reason": "/spare is not mounted"}
    )
    assert missing.summary() == "The failover folder is not available: /spare is not mounted."
    since = int(time.mktime((2026, 12, 11, 9, 5, 0, 0, 0, -1)) * 1000)
    active = FailoverStatus.from_json(
        {
            "configured": True,
            "path": "/spare",
            "ready": True,
            "locations": [
                {
                    "path": "/rec",
                    "reason": "a test file cannot be written there",
                    "since_ms": since,
                    "cameras": ["a", 3, "b"],
                },
                "junk",
            ],
        }
    )
    assert active.active and active.locations[0].cameras == ("a", "b")
    assert active.summary() == (
        "Recording to the failover folder since 09:05: /rec cannot be used"
        " (a test file cannot be written there)."
    )


def test_the_dialog_edits_the_folder_and_shows_its_status(qtbot, monkeypatch) -> None:
    monkeypatch.setattr(SettingsDialog, "_scan_drives", lambda self: None)
    monkeypatch.setattr(SettingsDialog, "_read_archive_status", lambda self: None)
    reads: list[str] = []
    monkeypatch.setattr(SettingsDialog, "_read_failover_status", lambda self: reads.append("f"))
    dlg = SettingsDialog(
        {"recording": {"storage_path": "/rec", "failover_path": "/spare"}},
        ipc_endpoint="unix:/run/nw-test.sock",
    )
    qtbot.addWidget(dlg)
    assert reads == ["f"]
    assert dlg._failover_path.isEnabled() and dlg._failover_path.text() == "/spare"
    assert dlg.get_config()["recording"]["failover_path"] == "/spare"
    dlg._failover_path.setText("  ")
    assert dlg.get_config()["recording"]["failover_path"] == "", "empty turns it off"

    assert dlg._failover_status.isHidden()
    dlg._on_failover_status(
        FailoverStatus(configured=True, path="/spare", ready=False, reason="not mounted")
    )
    assert not dlg._failover_status.isHidden()
    assert dlg._failover_status.property("tone") == "error"
    assert "not available" in dlg._failover_status.text()
    dlg._on_failover_status(RuntimeError("Method not found"))
    assert dlg._failover_status.isHidden()


def test_an_older_recorder_gets_no_failover_setting(qtbot, monkeypatch) -> None:
    monkeypatch.setattr(SettingsDialog, "_scan_drives", lambda self: None)
    monkeypatch.setattr(SettingsDialog, "_read_archive_status", lambda self: None)
    dlg = SettingsDialog(
        {"recording": {"storage_path": "/rec"}}, ipc_endpoint="unix:/run/nw-test.sock"
    )
    qtbot.addWidget(dlg)
    assert not dlg._failover_path.isEnabled()
    assert dlg._failover_worker is None, "nothing asked of a recorder without it"
    assert "failover_path" not in dlg.get_config()["recording"]


class _Backend:
    def __init__(self, answers: dict) -> None:
        self.answers = answers
        self.calls: list[tuple[str, dict]] = []

    def __call__(self, method: str, params: dict, timeout: float) -> object:
        self.calls.append((method, params))
        answer = self.answers[method]
        if isinstance(answer, Exception):
            raise answer
        return answer


def test_headless_failover_shows_sets_and_turns_off(monkeypatch, tmp_path) -> None:
    status = {"configured": True, "path": str(tmp_path), "ready": True}
    backend = _Backend({"config.set": {}, "recording.failover_status": status})
    said: list[str] = []
    assert headless.failover_command(backend, None, said.append) == 0
    # The recorder's time zone is read to print its times (``since 14:03``).
    assert backend.calls == [("recording.failover_status", {}), ("system.status", {})]
    assert said == [
        f"Failover folder: {tmp_path}",
        "Ready. Recording goes to the failover folder only if needed.",
    ]

    backend.calls.clear()
    said.clear()
    assert headless.failover_command(backend, str(tmp_path), said.append) == 0
    assert backend.calls[0] == ("config.set", {"recording": {"failover_path": str(tmp_path)}})
    assert said[0] == f"Failover folder: {tmp_path}"

    backend.calls.clear()
    assert headless.failover_command(backend, "off", said.append) == 0
    assert backend.calls[0] == ("config.set", {"recording": {"failover_path": ""}})


def test_headless_failover_says_why_a_folder_was_refused() -> None:
    from neurowatch.ipc.sync_client import IpcError

    refused = IpcError(-32603, "the failover folder must be outside the recording folder /rec")
    backend = _Backend({"config.set": refused, "recording.failover_status": {}})
    said: list[str] = []
    assert headless.failover_command(backend, "/rec/spare", said.append) == 1
    assert said == [
        "Cannot use that failover folder: the failover folder must be outside the"
        " recording folder /rec"
    ]


def test_headless_parses_the_failover_command(monkeypatch) -> None:
    seen: list[str | None] = []
    monkeypatch.setattr(headless, "client_rpc", lambda endpoint: None)
    monkeypatch.setattr(headless, "failover_command", lambda rpc, path, say: seen.append(path) or 0)
    assert headless.main(["storage", "failover"], out=io.StringIO()) == 0
    assert headless.main(["storage", "failover", "off"], out=io.StringIO()) == 0
    assert seen == [None, "off"]
