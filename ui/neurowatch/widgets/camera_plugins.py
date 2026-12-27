"""The plugins of one camera, on the camera dialog's Plugins & Events tab: what each
one is doing, its settings, and the connected plugins the camera could use.

Everything runs beside the camera's own settings: a change is saved at once
with ``plugins.set`` and never touches what the dialog itself saves."""

from __future__ import annotations

import logging
from dataclasses import dataclass

from PySide6.QtCore import Qt
from PySide6.QtWidgets import (
    QDialog,
    QHBoxLayout,
    QLabel,
    QPushButton,
    QVBoxLayout,
    QWidget,
)

from neurowatch.dialogs.plugin_dialogs import (
    BindingDialog,
    Job,
    PluginsRpc,
    Snapshot,
    client_rpc,
    load,
)
from neurowatch.ipc.sync_client import IpcError
from neurowatch.models.plugins import (
    Manifest,
    PluginBinding,
    PluginsConfig,
    PluginServer,
    binding_text,
    server_text,
)
from neurowatch.theme import set_button_variant, set_label_role, set_status_tone
from neurowatch.utils.dialogs import run_dialog
from neurowatch.utils.threads import retire

logger = logging.getLogger(__name__)

#: The recorder's answer to someone who may not do this (``access.rs``).
NOT_ALLOWED = -32003

NEW_CAMERA_TEXT = "Save the camera first, then choose its plugins here."
NO_PLUGINS_TEXT = (
    "No plugins yet. Add NeuroWatch Detect (people, vehicles, animals) or Motion on the "
    "Plugins page."
)

NONE_CONNECTED_TEXT = "No plugin uses this camera, and none is connected now. See the Plugins page."


@dataclass(frozen=True)
class PluginRow:
    """One plugin as the tab shows it. ``binding``: None while the camera does
    not use it."""

    server: PluginServer
    name: str
    text: str
    tone: str
    manifest: Manifest | None
    binding: PluginBinding | None

    @property
    def bound(self) -> bool:
        return self.binding is not None


def camera_rows(snapshot: Snapshot, camera_id: str) -> list[PluginRow]:
    """The camera's plugins, then the connected ones it could use. A hosted
    plugin's cameras are chosen in NeuroWatch Cloud: it is never offered."""
    used: list[PluginRow] = []
    offered: list[PluginRow] = []
    for server in snapshot.config.shown_servers():
        status = snapshot.status.get(server.id)
        manifest = status.manifest if status is not None else None
        name = server.shown_name(manifest.name if manifest is not None else None)
        connected = status is not None and status.state == "connected"
        binding = snapshot.config.binding(server.id, camera_id)
        if binding is not None:
            if not server.enabled:
                text, tone = "The plugin is switched off on the Plugins page", "muted"
            elif not connected and not binding.withdrawn and binding.enabled:
                text, tone = server_text(server, status)
            else:
                view = status.bindings.get(camera_id) if status is not None else None
                text, tone = binding_text(binding, view, connected)
            used.append(PluginRow(server, name, text, tone, manifest, binding))
        elif connected and server.enabled and server.managed is None and manifest is not None:
            offered.append(
                PluginRow(server, name, "Not used on this camera", "muted", manifest, None)
            )
    return used + offered


def saved_with(rpc: PluginsRpc, binding: PluginBinding) -> Snapshot:
    """Save ``binding`` into the settings as they are now: `plugins.set` takes
    all of them, so what someone else changed since the tab was read stays."""
    config = PluginsConfig.from_dict(rpc("plugins.get", {}))
    if all(server.id != binding.server for server in config.servers):
        raise RuntimeError("the plugin was removed from NeuroWatch meanwhile")
    rpc("plugins.set", config.with_binding(binding).to_dict())
    return load(rpc)


class _Row(QWidget):
    def __init__(self, row: PluginRow) -> None:
        super().__init__()
        layout = QHBoxLayout(self)
        layout.setContentsMargins(0, 4, 0, 4)
        layout.setSpacing(12)
        words = QVBoxLayout()
        words.setSpacing(2)
        name = QLabel(row.name)
        self.status = QLabel()
        for label in (name, self.status):
            # A plugin writes these: always shown as written, never as HTML.
            label.setTextFormat(Qt.TextFormat.PlainText)
            label.setWordWrap(True)
            words.addWidget(label)
        set_label_role(name, "emphasis")
        layout.addLayout(words, 1)
        self.button = QPushButton("Settings…" if row.bound else "Use on This Camera…")
        self.button.setAccessibleName(
            f"{row.name}: settings for this camera"
            if row.bound
            else f"Use {row.name} on this camera"
        )
        set_button_variant(self.button, "secondary")
        # Enter in the camera's own fields must never press it.
        self.button.setAutoDefault(False)
        layout.addWidget(self.button, 0, Qt.AlignmentFlag.AlignVCenter)
        self.show_status(row)

    def show_status(self, row: PluginRow) -> None:
        if self.status.text() != row.text:
            self.status.setText(row.text)
        if self.status.property("tone") != row.tone:
            set_status_tone(self.status, row.tone)
        withdrawn = row.binding is not None and row.binding.withdrawn
        self.button.setEnabled(row.manifest is not None and not withdrawn)
        self.button.setToolTip(
            "" if row.manifest is not None else "Available once the plugin is connected"
        )


class CameraPlugins(QWidget):
    """The rows. ``refresh`` reads them (one request at a time), ``stop`` lets
    go of what is running when the dialog closes."""

    def __init__(
        self,
        camera_id: str | None,
        endpoint: str | None,
        *,
        rpc: PluginsRpc | None = None,
        parent: QWidget | None = None,
    ) -> None:
        super().__init__(parent)
        self._camera_id = camera_id
        self._endpoint = endpoint
        self._rpc = rpc or client_rpc(endpoint)
        self._job: Job | None = None
        self._saving = False
        self._stopped = False
        self._snapshot: Snapshot | None = None
        self._shown: list[tuple[str, str, bool]] = []
        self.rows: dict[str, _Row] = {}
        layout = QVBoxLayout(self)
        layout.setContentsMargins(0, 0, 0, 0)
        layout.setSpacing(6)
        self._list = QVBoxLayout()
        self._list.setSpacing(2)
        layout.addLayout(self._list)
        self.note = QLabel()
        self.note.setTextFormat(Qt.TextFormat.PlainText)
        self.note.setWordWrap(True)
        layout.addWidget(self.note)
        self._say(NEW_CAMERA_TEXT if not camera_id else "Reading plugins…")

    # ---- Reading

    def refresh(self) -> None:
        if not self._camera_id or self._stopped or self._job is not None:
            return
        self._start(Job(self._rpc, load))

    def _start(self, job: Job) -> None:
        job.done.connect(self._on_done)
        job.finished.connect(job.deleteLater)
        self._job = job
        job.start()

    def _on_done(self, result: object) -> None:
        self._job = None
        saving, self._saving = self._saving, False
        if self._stopped:
            return
        self._enable(True)
        if isinstance(result, Snapshot):
            self._show(result)
        elif saving:
            self._say(f"Not saved: {result}", "error")
        elif isinstance(result, IpcError) and result.code == NOT_ALLOWED:
            # Only administrators may read plugins; say nothing then.
            self._clear()
            self._say("")
        elif self._snapshot is None:
            self._say("The plugins could not be read. Trying again…", "warning")

    def _show(self, snapshot: Snapshot) -> None:
        self._snapshot = snapshot
        rows = camera_rows(snapshot, self._camera_id or "")
        shape = [(row.server.id, row.name, row.bound) for row in rows]
        if shape != self._shown:
            # Only then: a rebuilt button would lose the keyboard's focus.
            self._clear()
            self._shown = shape
            for row in rows:
                widget = _Row(row)
                widget.button.clicked.connect(
                    lambda _checked=False, server=row.server.id: self.open_settings(server)
                )
                self.rows[row.server.id] = widget
                self._list.addWidget(widget)
        for row in rows:
            self.rows[row.server.id].show_status(row)
        self._say(
            ""
            if rows
            else NONE_CONNECTED_TEXT
            if snapshot.config.shown_servers()
            else NO_PLUGINS_TEXT
        )

    def _clear(self) -> None:
        for widget in self.rows.values():
            self._list.removeWidget(widget)
            widget.hide()
            widget.deleteLater()
        self.rows = {}
        self._shown = []

    def _enable(self, on: bool) -> None:
        self._list.setEnabled(on)
        for widget in self.rows.values():
            widget.setEnabled(on)

    def _say(self, text: str, tone: str = "muted") -> None:
        self.note.setText(text)
        set_status_tone(self.note, tone)
        self.note.setVisible(bool(text))

    # ---- Changing

    def open_settings(self, server_id: str) -> None:
        """The plugin's settings for this camera, or its first ones."""
        if self._snapshot is None or self._saving:
            return
        rows = camera_rows(self._snapshot, self._camera_id or "")
        row = next((r for r in rows if r.server.id == server_id), None)
        cameras = [c for c in self._snapshot.cameras if c.id == self._camera_id]
        if row is None or row.manifest is None or not cameras:
            return
        dialog = BindingDialog(
            row.name, row.manifest, cameras, row.binding, endpoint=self._endpoint, parent=self
        )
        if run_dialog(dialog) != QDialog.DialogCode.Accepted or self._stopped:
            return
        # A hosted plugin's camera stays with the part that has it.
        self._save(dialog.binding(row.binding.server if row.binding is not None else server_id))

    def _save(self, binding: PluginBinding) -> None:
        self._drop_job()  # what it read is out of date once this is saved
        self._saving = True
        self._enable(False)
        self._say("Saving…")
        self._start(Job(self._rpc, lambda rpc: saved_with(rpc, binding)))

    def _drop_job(self) -> None:
        job, self._job = self._job, None
        if job is None:
            return
        try:
            job.done.disconnect(self._on_done)
        except (RuntimeError, TypeError):
            logger.debug("plugin request already finished")
        retire(job)

    def stop(self) -> None:
        self._stopped = True
        self._drop_job()
