"""Several recording drives: the list in Settings, adding one from the picker,
saving, and the headless commands."""

from __future__ import annotations

from typing import Any

import pytest
from PySide6.QtWidgets import QLabel, QPushButton

from neurowatch import headless, main
from neurowatch.dialogs import settings_dialog
from neurowatch.dialogs.drive_picker import DrivePickerDialog
from neurowatch.dialogs.settings_dialog import SettingsDialog
from neurowatch.ipc.sync_client import IpcError
from neurowatch.models.storage import (
    Drive,
    PoolDrive,
    StorageScan,
    extra_drives,
    supports_drives,
)

ONE = Drive("/", "/dev/sda1", "ext4", 1_000_000_000_000, 400_000_000_000, True, True)
TWO = Drive("/mnt/two", "/dev/sdb1", "ext4", 1_000_000_000_000, 900_000_000_000, True, False)
THREE = Drive("/mnt/three", "/dev/sdc1", "ext4", 2_000_000_000_000, 10**12, True, False)
SCAN = StorageScan(
    drives=(ONE, TWO, THREE),
    storage_path="/home/nw/rec",
    pool=(
        PoolDrive("/home/nw/rec", primary=True, cameras=("a",)),
        PoolDrive("/mnt/two/nw-storage", state="missing", reason="it is not mounted"),
    ),
)
CONFIG = {
    "recording": {"storage_path": "/home/nw/rec", "extra_storage_paths": ["/mnt/two/nw-storage"]}
}


@pytest.fixture
def dialog(qtbot, monkeypatch) -> SettingsDialog:
    monkeypatch.setattr(SettingsDialog, "_scan_drives", lambda self: None)
    monkeypatch.setattr(SettingsDialog, "_read_archive_status", lambda self: None)
    dlg = SettingsDialog(CONFIG, ipc_endpoint="unix:/run/nw-test.sock")
    qtbot.addWidget(dlg)
    dlg._on_drives(SCAN)
    return dlg


def _rows(dlg: SettingsDialog) -> list[list[str]]:
    rows = []
    for index in range(dlg._drives_rows.count()):
        widget = dlg._drives_rows.itemAt(index).widget()
        rows.append([label.text() for label in widget.findChildren(QLabel)])
    return rows


def test_the_setting_is_known_only_when_the_recorder_reports_it() -> None:
    assert supports_drives(CONFIG) and supports_drives({"recording": {"extra_storage_paths": []}})
    assert not supports_drives({"recording": {"storage_path": "/rec"}})
    assert not supports_drives(None)
    assert extra_drives(CONFIG) == ["/mnt/two/nw-storage"]
    assert extra_drives({"recording": {}}) == []


def test_a_drive_says_how_it_is_doing() -> None:
    gb = 1_000_000_000
    space = {"total_bytes": 1000 * gb, "available_bytes": 250 * gb}
    recording = PoolDrive.from_json({"path": "/a", "cameras": ["x", "y"], **space})
    assert recording.describe() == "2 cameras recording here · 250 GB free of 1 TB"
    assert PoolDrive.from_json({"path": "/a", "cameras": [], **space}).describe() == (
        "Ready · 250 GB free of 1 TB"
    )
    assert PoolDrive.from_json({"path": "/a", "state": "full", **space}).describe() == (
        "Full · 250 GB free of 1 TB"
    )
    # Not measured yet: the recorder sends null.
    fresh = PoolDrive.from_json({"path": "/a", "total_bytes": None, "reason": None})
    assert fresh.describe() == "Ready"
    assert PoolDrive("/a", state="missing", reason="gone").describe() == "Cannot be used: gone"


def test_settings_lists_the_drives_with_their_state(dialog) -> None:
    assert _rows(dialog) == [["/mnt/two/nw-storage", "Cannot be used: it is not mounted"]]
    assert dialog.get_config()["recording"]["extra_storage_paths"] == ["/mnt/two/nw-storage"]


def test_a_drive_is_added_and_removed_when_saved(dialog, monkeypatch) -> None:
    offered: list[Any] = []

    class _Picker:
        def __init__(self, *_args: Any, adding_to: list[str]) -> None:
            offered.append(adding_to)

        def exec(self) -> object:
            return DrivePickerDialog.DialogCode.Accepted

        def chosen_drive(self) -> Drive:
            return THREE

    monkeypatch.setattr(settings_dialog, "DrivePickerDialog", _Picker)
    dialog._add_drive()
    dialog._add_drive()  # the same again changes nothing
    assert offered[0] == ["/home/nw/rec", "/mnt/two/nw-storage"]
    assert _rows(dialog)[1] == ["/mnt/three/nw-storage", "Added when you save"]
    assert dialog.get_config()["recording"]["extra_storage_paths"] == [
        "/mnt/two/nw-storage",
        "/mnt/three/nw-storage",
    ]

    first = dialog._drives_rows.itemAt(0).widget()
    first.findChild(QPushButton).click()
    assert dialog.get_config()["recording"]["extra_storage_paths"] == ["/mnt/three/nw-storage"]

    # Choosing an added drive as the storage path does not list it twice.
    dialog._rec_storage.setText("/mnt/three/nw-storage")
    assert dialog.get_config()["recording"]["extra_storage_paths"] == []


def test_an_older_recorder_gets_no_drive_list(qtbot, monkeypatch) -> None:
    monkeypatch.setattr(SettingsDialog, "_scan_drives", lambda self: None)
    dlg = SettingsDialog({"recording": {"storage_path": "/rec"}})
    qtbot.addWidget(dlg)
    assert dlg._add_drive_btn.parentWidget().isHidden()
    assert "extra_storage_paths" not in dlg.get_config()["recording"]


def test_the_picker_marks_drives_already_recorded_to(qtbot) -> None:
    picker = DrivePickerDialog(SCAN, "", adding_to=["/home/nw/rec", "/mnt/two/nw-storage"])
    qtbot.addWidget(picker)
    buttons = {row.drive: (row.button.text(), row.button.isEnabled()) for row in picker.rows()}
    assert buttons == {
        ONE: ("Added", False),  # another folder on the same drive adds no space
        TWO: ("Added", False),
        THREE: ("Add this drive", True),
    }


class _Client:
    def __init__(self, refuse_drives: bool = False, refuse_all: bool = False) -> None:
        self.sent: list[dict] = []
        self._refuse_drives = refuse_drives
        self._refuse_all = refuse_all

    def call(self, method: str, params: Any = None) -> Any:
        if method == "config.set":
            self.sent.append({**params["recording"]})
            if self._refuse_all or (
                self._refuse_drives and "extra_storage_paths" in params["recording"]
            ):
                raise IpcError(-32603, "cannot use the recording drive: read-only")
            return {"ok": True}
        return {"refreshed": True}


def _save(monkeypatch, client: _Client) -> tuple[list[str], list[object]]:
    monkeypatch.setattr(main, "SyncIpcClient", lambda endpoint=None: client)
    worker = main._SettingsSaveWorker("unix:/tmp/nw.sock", CONFIG, None)
    failures: list[str] = []
    results: list[object] = []
    worker.drive_failed.connect(failures.append)
    worker.result.connect(results.append)
    worker.run()
    return failures, results


def test_a_refused_drive_does_not_lose_the_other_settings(monkeypatch) -> None:
    client = _Client()
    assert _save(monkeypatch, client) == ([], [{"refreshed": True}])
    assert len(client.sent) == 1

    client = _Client(refuse_drives=True)
    failures, results = _save(monkeypatch, client)
    assert failures == ["cannot use the recording drive: read-only"]
    assert results == [{"refreshed": True}]
    assert client.sent[1] == {"storage_path": "/home/nw/rec"}

    # Refused for another reason: that reason, and no word about a drive.
    failures, results = _save(monkeypatch, _Client(refuse_all=True))
    assert failures == [] and isinstance(results[0], IpcError)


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


def test_headless_adds_lists_and_removes_drives(tmp_path) -> None:
    said: list[str] = []
    folder = str(tmp_path)
    backend = _Backend({"storage.add_folder": {"path": folder}, "storage.remove": {}})
    assert headless.add_drive(backend, folder, said.append) == 0
    assert headless.remove_drive(backend, folder, said.append) == 0
    assert backend.calls == [
        ("storage.add_folder", {"path": folder}),
        ("storage.remove", {"path": folder}),
    ]
    assert said[0].startswith(f"Recording to {folder} too")
    assert "still play" in said[2]

    said.clear()
    listed = {
        "drives": [],
        "storage_path": "/rec",
        "pool": [
            {"path": "/rec", "primary": True, "state": "recording", "cameras": ["a"]},
            {"path": "/two", "state": "missing", "reason": "not mounted"},
        ],
    }
    assert headless.print_drives(_Backend({"storage.list": listed}), said.append) == 0
    assert said[:3] == [
        "Recording to these folders, filled evenly:",
        "  /rec · 1 camera recording here",
        "  /two · Cannot be used: not mounted",
    ]


def test_headless_says_why_a_drive_was_refused() -> None:
    said: list[str] = []
    only = IpcError(-32602, "the only recording drive cannot be removed")
    assert headless.remove_drive(_Backend({"storage.remove": only}), "/rec", said.append) == 1
    assert "the only recording drive cannot be removed" in said[0]
    old = IpcError(-32601, "Method not found")
    assert headless.add_drive(_Backend({"storage.add_folder": old}), "/two", said.append) == 1
    assert "older than this command" in said[1]


def test_headless_parses_the_drive_commands() -> None:
    parse = headless._parser().parse_args
    for action in ("add", "remove"):
        args = parse(["storage", action, "/mnt/two"])
        assert (args.storage_command, args.path) == (action, "/mnt/two")
