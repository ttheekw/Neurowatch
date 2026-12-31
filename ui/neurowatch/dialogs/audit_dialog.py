"""Audit Log: who signed in and what they changed on this recorder.

Admins only (the ≡ menu offers it to them, and the recorder refuses anyone
else). Entries are read a page at a time on worker threads, newest first,
and can be exported as CSV. Times are shown and picked in the recorder's time
zone (``recorder_time``); the CSV keeps UTC.
"""

from __future__ import annotations

import datetime
import json
from collections.abc import Callable
from pathlib import Path
from typing import Any

from PySide6.QtCore import QSize, Signal
from PySide6.QtWidgets import (
    QAbstractItemView,
    QComboBox,
    QDialog,
    QFileDialog,
    QHBoxLayout,
    QHeaderView,
    QLabel,
    QLineEdit,
    QPushButton,
    QTableWidget,
    QTableWidgetItem,
    QWidget,
)

from neurowatch.dialogs.message import show_message
from neurowatch.ipc.sync_client import SyncIpcClient
from neurowatch.theme import (
    apply_dialog_theme,
    set_button_variant,
    set_status_tone,
)
from neurowatch.utils import recorder_time
from neurowatch.utils.threads import Worker, retire
from neurowatch.widgets.window_chrome import install_dialog_chrome, resize_window

#: Entries read per page.
PAGE = 200
#: An export can hold every kept entry: allow it time.
EXPORT_TIMEOUT = 60.0
#: How far back the log is shown when it opens.
DEFAULT_DAYS = 7
OPENING_SIZE = QSize(1080, 640)
WIDEST_COLUMN = 240
COLUMNS = ("Time", "User", "Source", "Action", "Target", "Details", "Result")

ACTION_LABELS = {
    "sign_in_ok": "Signed in",
    "sign_in_failed": "Sign-in failed",
    "sign_out": "Signed out",
    "password_changed": "Password changed",
    "user_created": "User added",
    "user_changed": "User changed",
    "user_deleted": "User removed",
    "sign_in_requirement_changed": "Sign-in requirement changed",
    "setting_changed": "Setting changed",
    "camera_added": "Camera added",
    "camera_changed": "Camera changed",
    "camera_removed": "Camera removed",
    "recording_exported": "Clip exported",
    "event_deleted": "Event deleted",
    "disk_space_freed": "Disk space freed",
    "audit_exported": "Audit log exported",
    "device_added": "Device approved",
    "device_revoked": "Device removed",
    "device_role_changed": "Device role changed",
    "device_list_reset": "Device list reset",
    "device_list_rolled_back": "Device list rolled back",
    "device_policy_changed": "Assistant policy changed",
    "device_renewed": "Assistant renewed",
    "assistant_request": "Assistant request",
    "directory_settings_changed": "Directory settings changed",
    "directory_session_revoked": "Directory session ended",
    "oidc_settings_changed": "Single sign-on settings changed",
    "oidc_session_revoked": "Single sign-on session ended",
    "saml_settings_changed": "SAML settings changed",
    "saml_session_ended": "SAML session ended",
}


def action_label(code: str) -> str:
    """A readable name for an action code (a newer recorder's, as words)."""
    return ACTION_LABELS.get(code) or code.replace("_", " ").capitalize()


def actor_label(entry: dict[str, Any]) -> str:
    """Who an entry names. A limited AI assistant (``mcp:<device id>``) is
    named by its label from the entry's details and where it asked from."""
    actor = str(entry.get("actor", ""))
    if not actor.startswith("mcp:"):
        return actor
    label = ""
    details = entry.get("details")
    try:
        parsed = json.loads(details) if isinstance(details, str) and details else details
    except ValueError:
        parsed = None
    if isinstance(parsed, dict) and isinstance(parsed.get("assistant"), str):
        label = parsed["assistant"].strip()
    name = f"AI assistant ({label})" if label else "AI assistant"
    if str(entry.get("source", "")) == "cloud":
        return f"{name} via NeuroWatch Cloud"
    return f"{name} on this computer"


def local_time(ts_ms: int) -> str:
    """A UTC time in milliseconds, in the recorder's time zone."""
    return recorder_time.format_ms(int(ts_ms), "%Y-%m-%d %H:%M:%S", "")


def entries_text(count: int) -> str:
    return f"{count:,} {'entry' if count == 1 else 'entries'}"


class _Call(Worker):
    done = Signal(object)

    def __init__(
        self,
        endpoint: str | None,
        method: str,
        params: dict[str, Any],
        timeout: float | None = None,
    ) -> None:
        super().__init__()
        self._endpoint, self._method, self._params = endpoint, method, params
        self._timeout = timeout

    def run(self) -> None:
        try:
            client = SyncIpcClient(endpoint=self._endpoint)
            if self._timeout is None:
                self.done.emit(client.call(self._method, self._params))
            else:
                self.done.emit(client.call(self._method, self._params, timeout=self._timeout))
        except Exception as exc:
            self.done.emit(exc)


class _Export(Worker):
    """``audit.export``, then the CSV written to ``path``: the row count, or
    what went wrong."""

    done = Signal(object)

    def __init__(self, endpoint: str | None, params: dict[str, Any], path: str) -> None:
        super().__init__()
        self._endpoint, self._params, self._path = endpoint, params, path

    def run(self) -> None:
        try:
            answer = SyncIpcClient(endpoint=self._endpoint).call(
                "audit.export", self._params, timeout=EXPORT_TIMEOUT
            )
            if not isinstance(answer, dict) or not isinstance(answer.get("csv"), str):
                raise ValueError("the recorder sent no CSV")
            with Path(self._path).open("w", newline="", encoding="utf-8") as out:
                out.write(answer["csv"])
            self.done.emit(int(answer.get("rows", 0)))
        except Exception as exc:
            self.done.emit(exc)


class AuditLogDialog(QDialog):
    def __init__(self, endpoint: str | None, parent: QWidget | None = None) -> None:
        super().__init__(parent)
        self._endpoint = endpoint
        self._workers: set[_Call | _Export] = set()
        self._last_id: int | None = None
        self._actions_loaded = False
        self.setWindowTitle("Audit Log")
        self.setMinimumSize(900, 520)
        apply_dialog_theme(self)
        layout = install_dialog_chrome(self, "Audit log", resizable=True)
        layout.setSpacing(10)

        filters = QHBoxLayout()
        today = recorder_time.today()
        first = today - datetime.timedelta(days=DEFAULT_DAYS)
        self.since = recorder_time.datetime_edit(recorder_time.local_midnight_ms(first))
        self.until = recorder_time.datetime_edit(
            recorder_time.from_wall(today, datetime.time(23, 59, 59))
        )
        for edit, name in ((self.since, "From"), (self.until, "To")):
            edit.setToolTip(recorder_time.shown_in_text())
            edit.setCalendarPopup(True)
            edit.setDisplayFormat("yyyy-MM-dd HH:mm")
            edit.setAccessibleName(name)
            filters.addWidget(QLabel(name))
            filters.addWidget(edit)
        self.user = QLineEdit()
        self.user.setPlaceholderText("User")
        self.user.setAccessibleName("User")
        self.user.setMaxLength(64)
        filters.addWidget(self.user, 1)
        self.action = QComboBox()
        self.action.setAccessibleName("Action")
        self.action.addItem("All actions", "")
        filters.addWidget(self.action)
        self.text = QLineEdit()
        self.text.setPlaceholderText("Text in target or details")
        self.text.setAccessibleName("Text")
        self.text.setMaxLength(200)
        self.text.setMinimumWidth(190)
        filters.addWidget(self.text, 2)
        self.search = QPushButton("Search")
        set_button_variant(self.search, "primary")
        self.search.clicked.connect(self.refresh)
        self.user.returnPressed.connect(self.refresh)
        self.text.returnPressed.connect(self.refresh)
        filters.addWidget(self.search)
        layout.addLayout(filters)

        self.table = QTableWidget(0, len(COLUMNS))
        self.table.setAccessibleName("Audit log entries")
        self.table.setHorizontalHeaderLabels(list(COLUMNS))
        self.table.setEditTriggers(QAbstractItemView.EditTrigger.NoEditTriggers)
        self.table.setSelectionBehavior(QAbstractItemView.SelectionBehavior.SelectRows)
        self.table.verticalHeader().setVisible(False)
        header = self.table.horizontalHeader()
        header.setSectionResizeMode(QHeaderView.ResizeMode.Interactive)
        header.setStretchLastSection(False)
        header.setSectionResizeMode(COLUMNS.index("Details"), QHeaderView.ResizeMode.Stretch)
        self._fit_columns()
        layout.addWidget(self.table, 1)

        self.status = QLabel()
        self.status.setWordWrap(True)
        layout.addWidget(self.status)

        row = QHBoxLayout()
        self.older = QPushButton("Show Older")
        self.older.setEnabled(False)
        self.older.clicked.connect(self.show_older)
        row.addWidget(self.older)
        row.addStretch(1)
        self.export = QPushButton("Export CSV…")
        self.export.clicked.connect(self.export_csv)
        row.addWidget(self.export)
        close = QPushButton("Close")
        set_button_variant(close, "secondary")
        close.clicked.connect(self.reject)
        row.addWidget(close)
        layout.addLayout(row)
        resize_window(self, OPENING_SIZE)
        self.refresh()

    def _fit_columns(self) -> None:
        """Every column but Details as wide as what it holds (a long target
        stays within reason: its tooltip has all of it)."""
        for column, name in enumerate(COLUMNS):
            if name == "Details":
                continue
            self.table.resizeColumnToContents(column)
            width = self.table.columnWidth(column) + 8
            self.table.setColumnWidth(column, min(width, WIDEST_COLUMN))

    def filters(self) -> dict[str, Any]:
        """The ``audit.list`` / ``audit.export`` filters chosen."""
        params: dict[str, Any] = {
            "from_ms": recorder_time.ms_from_qdatetime(self.since.dateTime()),
            "to_ms": recorder_time.ms_from_qdatetime(self.until.dateTime()),
        }
        if user := self.user.text().strip():
            params["actor"] = user
        if action := self.action.currentData():
            params["action"] = str(action)
        if text := self.text.text().strip():
            params["text"] = text
        return params

    def _run(self, worker: _Call | _Export, done: Callable[[object], None]) -> None:
        self._workers.add(worker)
        worker.done.connect(done)
        worker.finished.connect(lambda: self._workers.discard(worker))
        worker.start()

    def _note(self, text: str, tone: str = "muted") -> None:
        self.status.setText(text)
        set_status_tone(self.status, tone)

    def refresh(self) -> None:
        """Read the newest entries that match the filters."""
        self._read(append=False)

    def show_older(self) -> None:
        """Add the next page of older entries."""
        self._read(append=True)

    def _read(self, append: bool) -> None:
        params = {**self.filters(), "limit": PAGE}
        if append and self._last_id is not None:
            params["before_id"] = self._last_id
        self.search.setEnabled(False)
        self.older.setEnabled(False)
        self._note("Reading the audit log…")
        self._run(
            _Call(self._endpoint, "audit.list", params),
            lambda result: self._loaded(result, append),
        )

    def _loaded(self, result: object, append: bool) -> None:
        self.search.setEnabled(True)
        if not isinstance(result, dict):
            self._note(f"Could not read the audit log: {result}", "error")
            return
        if not self._actions_loaded:
            self._actions_loaded = True
            for code in result.get("actions") or []:
                self.action.addItem(action_label(str(code)), str(code))
        entries = [e for e in result.get("entries") or [] if isinstance(e, dict)]
        if not append:
            self.table.setRowCount(0)
        for entry in entries:
            self._add_row(entry)
        if entries:
            self._last_id = int(entries[-1].get("id", 0))
        elif not append:
            self._last_id = None
        self._fit_columns()
        self.older.setEnabled(len(entries) >= PAGE)
        shown = self.table.rowCount()
        if shown == 0:
            self._note("No entries match.")
        else:
            days = result.get("retention_days")
            kept = f" Entries are kept {days} days." if days else ""
            self._note(f"{entries_text(shown)} shown, newest first.{kept}")

    def _add_row(self, entry: dict[str, Any]) -> None:
        row = self.table.rowCount()
        self.table.insertRow(row)
        code = str(entry.get("action", ""))
        result = str(entry.get("result", ""))
        cells = (
            local_time(int(entry.get("ts_ms", 0))),
            actor_label(entry),
            str(entry.get("source", "")),
            action_label(code),
            str(entry.get("target", "")),
            str(entry.get("details", "")),
            "OK" if result == "ok" else "Failed",
        )
        for column, text in enumerate(cells):
            item = QTableWidgetItem(text)
            if COLUMNS[column] in ("Target", "Details"):
                item.setToolTip(text)
            elif COLUMNS[column] == "User" and text != str(entry.get("actor", "")):
                item.setToolTip(str(entry.get("actor", "")))
            elif COLUMNS[column] == "Action":
                item.setToolTip(code)
            self.table.setItem(row, column, item)

    def export_csv(self) -> None:
        """Save the entries that match the filters as a CSV file."""
        suggested = f"neurowatch-audit-{recorder_time.today():%Y%m%d}.csv"
        path, _ = QFileDialog.getSaveFileName(
            self, "Export Audit Log", suggested, "CSV files (*.csv)"
        )
        if not path:
            return
        self.export.setEnabled(False)
        self._note("Exporting…")
        self._run(_Export(self._endpoint, self.filters(), path), lambda r: self._exported(r, path))

    def _exported(self, result: object, path: str) -> None:
        self.export.setEnabled(True)
        if isinstance(result, int):
            self._note(f"{entries_text(result)} exported.", "success")
            show_message(self, "Audit log exported", f"{entries_text(result)} saved to {path}.")
        else:
            self._note(f"Not exported: {result}", "error")
            show_message(
                self,
                "Audit log not exported",
                "The audit log was not exported.",
                kind="error",
                detail=str(result),
            )

    def done(self, result: int) -> None:
        # A reply after closing has nowhere to go: the worker finishes alone.
        for worker in list(self._workers):
            try:
                worker.done.disconnect()
            except (RuntimeError, TypeError):
                pass
            retire(worker)
        self._workers.clear()
        super().done(result)
