from __future__ import annotations

from datetime import datetime

import pytest

ACTIONS = ["sign_in_ok", "sign_in_failed", "camera_removed", "audit_exported"]


def entry(n: int, ts_ms: int = 1_765_275_300_000, **fields):
    return {
        "id": n,
        "ts_ms": ts_ms,
        "actor": "ann",
        "source": "192.0.2.10",
        "action": "camera_removed",
        "target": f"Camera {n}",
        "details": f'{{"camera_id":"cam-{n}"}}',
        "result": "ok",
        **fields,
    }


@pytest.fixture
def recorder(monkeypatch):
    """A fake recorder: answers ``audit.*`` and remembers each request."""
    from neurowatch.dialogs import audit_dialog

    class Recorder:
        def __init__(self) -> None:
            self.calls: list[tuple[str, dict, float | None]] = []
            self.pages: list[list[dict]] = []
            self.reply: object = None

        def answer(self, method: str, params: dict, timeout: float | None):
            self.calls.append((method, params, timeout))
            if isinstance(self.reply, Exception):
                raise self.reply
            if method == "audit.export":
                return {"csv": "id,time_utc\r\n1,=x\r\n", "rows": 1}
            page = self.pages.pop(0) if self.pages else []
            return {
                "entries": page,
                "actions": ACTIONS,
                "retention_days": 90,
                "max_entries": 100000,
            }

    fake = Recorder()

    class Client:
        def __init__(self, endpoint=None) -> None:
            pass

        def call(self, method, params=None, *, timeout=None):
            return fake.answer(method, params or {}, timeout)

    monkeypatch.setattr(audit_dialog, "SyncIpcClient", Client)
    return fake


def test_audit_dialog_shows_entries_in_local_time_and_sends_filters(qtbot, recorder):
    from neurowatch.dialogs.audit_dialog import AuditLogDialog

    ts = 1_765_275_300_000
    recorder.pages = [
        [
            entry(2, ts, action="sign_in_failed", actor="unknown", source="", result="failed"),
            entry(1, ts - 60_000),
        ]
    ]
    dialog = AuditLogDialog(None)
    qtbot.addWidget(dialog)
    qtbot.waitUntil(lambda: dialog.table.rowCount() == 2)
    method, params, _ = recorder.calls[0]
    assert method == "audit.list"
    assert params["limit"] == 200 and params["to_ms"] > params["from_ms"]
    assert params["to_ms"] - params["from_ms"] >= 7 * 24 * 3600 * 1000, "the last week"
    assert "actor" not in params and "action" not in params and "text" not in params

    row = [dialog.table.item(0, column).text() for column in range(dialog.table.columnCount())]
    local = datetime.fromtimestamp(ts / 1000).strftime("%Y-%m-%d %H:%M:%S")
    assert row == [
        local,
        "unknown",
        "",
        "Sign-in failed",
        "Camera 2",
        '{"camera_id":"cam-2"}',
        "Failed",
    ]
    assert (
        dialog.table.item(1, 1).text() == "ann" and dialog.table.item(1, 2).text() == "192.0.2.10"
    )
    assert dialog.table.item(1, 6).text() == "OK"
    assert dialog.table.item(0, 5).toolTip() == '{"camera_id":"cam-2"}'
    assert [dialog.action.itemText(i) for i in range(dialog.action.count())] == [
        "All actions",
        "Signed in",
        "Sign-in failed",
        "Camera removed",
        "Audit log exported",
    ]
    assert dialog.table.editTriggers() == dialog.table.EditTrigger.NoEditTriggers

    dialog.user.setText(" ann ")
    dialog.action.setCurrentIndex(dialog.action.findData("camera_removed"))
    dialog.text.setText("gate")
    recorder.pages = [[entry(1)]]
    dialog.search.click()
    qtbot.waitUntil(lambda: dialog.table.rowCount() == 1)
    _, params, _ = recorder.calls[1]
    assert (params["actor"], params["action"], params["text"]) == ("ann", "camera_removed", "gate")
    assert "before_id" not in params


def test_audit_dialog_pages_older_entries(qtbot, recorder):
    from neurowatch.dialogs.audit_dialog import PAGE, AuditLogDialog

    recorder.pages = [
        [entry(n) for n in range(500, 500 - PAGE, -1)],
        [entry(n) for n in range(300, 290, -1)],
    ]
    dialog = AuditLogDialog(None)
    qtbot.addWidget(dialog)
    qtbot.waitUntil(lambda: dialog.table.rowCount() == PAGE)
    assert dialog.older.isEnabled(), "a full page: there may be more"
    dialog.older.click()
    qtbot.waitUntil(lambda: dialog.table.rowCount() == PAGE + 10)
    _, params, _ = recorder.calls[1]
    assert params["before_id"] == 301
    assert dialog.table.item(PAGE, 4).text() == "Camera 300"
    assert not dialog.older.isEnabled(), "the last page"


def test_audit_export_writes_the_csv_to_the_chosen_file(qtbot, recorder, monkeypatch, tmp_path):
    from neurowatch.dialogs import audit_dialog

    target = tmp_path / "audit.csv"
    asked: list[tuple[str, str, str]] = []

    def save_dialog(parent, title, suggested, filters):
        asked.append((title, suggested, filters))
        return str(target), filters

    shown: list[tuple[str, str]] = []
    monkeypatch.setattr(audit_dialog.QFileDialog, "getSaveFileName", save_dialog)
    monkeypatch.setattr(
        audit_dialog, "show_message", lambda parent, title, text, **kw: shown.append((title, text))
    )
    recorder.pages = [[entry(1)]]
    dialog = audit_dialog.AuditLogDialog(None)
    qtbot.addWidget(dialog)
    qtbot.waitUntil(lambda: dialog.table.rowCount() == 1)
    dialog.user.setText("ann")
    dialog.export.click()
    qtbot.waitUntil(lambda: bool(shown))

    title, suggested, filters = asked[0]
    assert title == "Export Audit Log" and filters == "CSV files (*.csv)"
    assert suggested.startswith("neurowatch-audit-") and suggested.endswith(".csv")
    method, params, timeout = recorder.calls[-1]
    assert method == "audit.export" and params["actor"] == "ann" and timeout == 60
    assert "limit" not in params
    assert target.read_bytes() == b"id,time_utc\r\n1,=x\r\n", "written as sent, line ends kept"
    assert shown == [("Audit log exported", f"1 entries saved to {target}.")]
    assert dialog.export.isEnabled()


def test_cancelling_the_save_dialog_exports_nothing(qtbot, recorder, monkeypatch):
    from neurowatch.dialogs import audit_dialog

    monkeypatch.setattr(audit_dialog.QFileDialog, "getSaveFileName", lambda *a: ("", ""))
    dialog = audit_dialog.AuditLogDialog(None)
    qtbot.addWidget(dialog)
    qtbot.waitUntil(lambda: len(recorder.calls) == 1)
    dialog.export.click()
    assert [method for method, _, _ in recorder.calls] == ["audit.list"]


def test_a_refusal_from_the_recorder_is_shown(qtbot, recorder):
    from neurowatch.dialogs.audit_dialog import AuditLogDialog
    from neurowatch.ipc.sync_client import IpcError

    recorder.reply = IpcError(-32003, "Your account (viewer) may not do this")
    dialog = AuditLogDialog(None)
    qtbot.addWidget(dialog)
    qtbot.waitUntil(lambda: "may not" in dialog.status.text())
    assert (
        dialog.status.text()
        == "Could not read the audit log: Your account (viewer) may not do this"
    )
    assert dialog.table.rowCount() == 0


def test_settings_send_audit_retention_only_to_recorders_that_have_it(qtbot, monkeypatch):
    from neurowatch.dialogs.settings_dialog import SettingsDialog

    monkeypatch.setattr(SettingsDialog, "_scan_drives", lambda self: None)
    monkeypatch.setattr(SettingsDialog, "_read_archive_status", lambda self: None)
    dialog = SettingsDialog({"audit": {"retention_days": 90}})
    qtbot.addWidget(dialog)
    box = dialog._audit_retention_days
    assert box is not None and box.value() == 90
    assert (box.minimum(), box.maximum()) == (1, 3650)
    assert dialog._stack.widget(2).isAncestorOf(box), "on the recording page"
    box.setValue(30)
    assert dialog.get_config()["audit"] == {"retention_days": 30}

    older = SettingsDialog({})
    qtbot.addWidget(older)
    assert older._audit_retention_days is None
    assert "audit" not in older.get_config()


DEVICE_ACTIONS = {
    "device_added": "Device approved",
    "device_revoked": "Device removed",
    "device_role_changed": "Device role changed",
    "device_list_reset": "Device list reset",
    "device_list_rolled_back": "Device list rolled back",
    "device_policy_changed": "Assistant policy changed",
    "device_renewed": "Assistant renewed",
    "assistant_request": "Assistant request",
}


def test_every_device_action_has_a_readable_name() -> None:
    from neurowatch.dialogs.audit_dialog import ACTION_LABELS, action_label

    for code, label in DEVICE_ACTIONS.items():
        assert ACTION_LABELS[code] == label
        assert action_label(code) == label


def test_device_list_changes_are_shown_and_filtered_by_name(qtbot, recorder, monkeypatch):
    from neurowatch.dialogs import audit_dialog
    from neurowatch.dialogs.audit_dialog import AuditLogDialog

    monkeypatch.setitem(globals(), "ACTIONS", list(DEVICE_ACTIONS))  # what the recorder lists
    recorder.pages = [
        [
            entry(n, action=code, target=f"dev-{n}", details="", source="local")
            for n, code in enumerate(DEVICE_ACTIONS, start=1)
        ]
    ]
    dialog = AuditLogDialog(None)
    qtbot.addWidget(dialog)
    qtbot.waitUntil(lambda: dialog.table.rowCount() == len(DEVICE_ACTIONS))

    shown = [dialog.table.item(row, 3).text() for row in range(dialog.table.rowCount())]
    assert shown == list(DEVICE_ACTIONS.values())
    filters = [dialog.action.itemText(i) for i in range(1, dialog.action.count())]
    assert filters == list(DEVICE_ACTIONS.values())
    assert all("_" not in audit_dialog.action_label(code) for code in DEVICE_ACTIONS)


def test_an_ai_assistant_is_named_by_its_label_and_where_it_asked_from(qtbot, recorder):
    from neurowatch.dialogs.audit_dialog import AuditLogDialog, actor_label

    details = '{"assistant":"Kitchen","method":"camera.list"}'
    assert (
        actor_label({"actor": "mcp:DEV1", "source": "cloud", "details": details})
        == "AI assistant (Kitchen) via NeuroWatch Cloud"
    )
    assert (
        actor_label({"actor": "mcp:DEV1", "source": "local", "details": details})
        == "AI assistant (Kitchen) on this computer"
    )
    assert actor_label({"actor": "mcp:DEV1", "source": "cloud", "details": "not json"}) == (
        "AI assistant via NeuroWatch Cloud"
    )
    assert actor_label({"actor": "ann", "source": "cloud", "details": details}) == "ann"

    recorder.pages = [
        [
            entry(
                1,
                actor="mcp:DEV1",
                source="cloud",
                action="assistant_request",
                target="camera.list",
                details=details,
            )
        ]
    ]
    dialog = AuditLogDialog(None)
    qtbot.addWidget(dialog)
    qtbot.waitUntil(lambda: dialog.table.rowCount() == 1)
    user = dialog.table.item(0, 1)
    assert user.text() == "AI assistant (Kitchen) via NeuroWatch Cloud"
    assert user.toolTip() == "mcp:DEV1"
    assert dialog.table.item(0, 3).text() == "Assistant request"
