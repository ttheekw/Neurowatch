"""Plugins: what the Plugins page and its dialogs share.

``Job`` runs recorder calls off the UI thread; ``AddPluginDialog`` adds a
plugin by name and address; ``BindingEditor`` is a camera's settings for a
plugin (which camera, which video, what shows on the live wall, and the
plugin's own settings drawn from its schema, with zones on the camera's
picture); ``BindingDialog`` shows the editor to bind a new camera.
"""

from __future__ import annotations

import logging
from collections.abc import Callable
from dataclasses import dataclass
from typing import Any

from PySide6.QtCore import QSize, Qt, QTimer, Signal
from PySide6.QtGui import QShowEvent
from PySide6.QtWidgets import (
    QCheckBox,
    QComboBox,
    QDialog,
    QDialogButtonBox,
    QDoubleSpinBox,
    QFormLayout,
    QFrame,
    QGridLayout,
    QHBoxLayout,
    QLabel,
    QLineEdit,
    QPushButton,
    QScrollArea,
    QSlider,
    QSpinBox,
    QVBoxLayout,
    QWidget,
)

from neurowatch.ipc.sync_client import SyncIpcClient
from neurowatch.models.plugins import (
    ExtraField,
    FormField,
    Manifest,
    PluginBinding,
    PluginModel,
    PluginsConfig,
    PluginServer,
    ServerStatus,
    address_problem,
    changed_text,
    chosen_first,
    form_fields,
    form_sections,
    group_status,
    model_of,
    parse_status,
    server_id_problem,
    shape_summary,
    short_list,
    titles_text,
)
from neurowatch.models.shapes import DRAWN_KINDS
from neurowatch.theme import (
    apply_form_theme,
    as_switch,
    set_button_variant,
    set_label_role,
    set_status_tone,
    style_button_box,
)
from neurowatch.utils.forms import align_labels
from neurowatch.utils.reveal import in_one_step, keep_scroll_bar_space, reveal
from neurowatch.utils.screens import screen_of
from neurowatch.utils.threads import Worker
from neurowatch.widgets.choice_list import ChoiceList, FieldGrid, setting_block, show_all_button
from neurowatch.widgets.extra_fields import connect_changed, get_value, make_input, set_value
from neurowatch.widgets.form_parts import Fold, Segmented, chevron_icon, settings_card
from neurowatch.widgets.shape_editor import ShapeEditor
from neurowatch.widgets.week_schedule import WeekSchedule
from neurowatch.widgets.wheel_guard import guard_wheel
from neurowatch.widgets.window_chrome import install_dialog_chrome, resize_window
from neurowatch.widgets.zone_editor import ZoneEditor

logger = logging.getLogger(__name__)

#: ``rpc(method, params)`` → result; raises on failure.
PluginsRpc = Callable[[str, dict[str, Any]], Any]

#: The Video choices: (stored value, shown text).
STREAM_TEXT = (
    (None, "The plugin's choice"),
    ("sub", "Sub stream (lighter, less detail)"),
    ("main", "Main stream (more detail, more work for the plugin)"),
)


@dataclass
class Camera:
    id: str
    name: str
    motion: dict[str, Any]


@dataclass
class Snapshot:
    """What the Plugins page shows: the saved settings, the cameras, the status."""

    config: PluginsConfig
    cameras: list[Camera]
    status: dict[str, ServerStatus]


def client_rpc(endpoint: str | None) -> PluginsRpc:
    def call(method: str, params: dict[str, Any]) -> Any:
        return SyncIpcClient(endpoint=endpoint).call(method, params)

    return call


def load(rpc: PluginsRpc) -> Snapshot:
    cameras = [
        Camera(
            str(c["id"]),
            str(c.get("name") or c["id"]),
            c["motion"] if isinstance(c.get("motion"), dict) else {},
        )
        for c in rpc("camera.list", {}) or []
        if isinstance(c, dict) and "id" in c
    ]
    config = rpc("plugins.get", {})
    parsed = PluginsConfig.from_dict(config)
    return Snapshot(parsed, cameras, group_status(parsed, parse_status(rpc("plugins.status", {}))))


class Job(Worker):
    """Runs ``job(rpc)`` off the UI thread."""

    done = Signal(object)  # the job's result, or Exception

    def __init__(self, rpc: PluginsRpc, job: Callable[[PluginsRpc], Any]) -> None:
        super().__init__()
        self._rpc = rpc
        self._job = job

    def run(self) -> None:
        try:
            self.done.emit(self._job(self._rpc))
        except Exception as exc:  # shown on the page, never raised in Qt
            self.done.emit(exc)


class CredentialDialog(QDialog):
    """The application's own frameless credential prompt."""

    def __init__(self, parent: QWidget | None = None) -> None:
        super().__init__(parent)
        self.setWindowTitle("Vendor credential")
        self.setMinimumWidth(440)
        apply_form_theme(self)
        layout = install_dialog_chrome(self, "Vendor credential")
        form = QFormLayout()
        self.credential_edit = QLineEdit()
        self.credential_edit.setEchoMode(QLineEdit.EchoMode.Password)
        self.credential_edit.setAccessibleName("Vendor credential")
        self.credential_edit.setMaxLength(16384)
        form.addRow("Credential", self.credential_edit)
        layout.addLayout(form)
        hint = QLabel("Enter a new credential, or leave it empty to clear the saved one.")
        hint.setWordWrap(True)
        set_label_role(hint, "hint")
        layout.addWidget(hint)
        buttons = QDialogButtonBox(
            QDialogButtonBox.StandardButton.Save | QDialogButtonBox.StandardButton.Cancel
        )
        buttons.accepted.connect(self.accept)
        buttons.rejected.connect(self.reject)
        style_button_box(buttons)
        layout.addWidget(buttons)

    def credential(self) -> str:
        return self.credential_edit.text()


#: The widest a plugin's settings card grows (pixels).
SETTINGS_WIDTH = 912

#: A whole-number setting with at most this many steps is a slider.
SLIDER_RANGE = 20

#: The Add Plugin window's width (pixels), where the screen allows it.
ADD_PLUGIN_WIDTH = 760


class AddPluginDialog(QDialog):
    """Choose a discovered local daemon or supply an encrypted plugin URL."""

    def __init__(
        self, taken: list[str], parent: QWidget | None = None, *, rpc: PluginsRpc | None = None
    ) -> None:
        super().__init__(parent)
        self._taken = taken
        self._rpc = rpc or client_rpc(None)
        self._worker: Job | None = None
        self._adding = False
        self._closed = False
        self._started = False
        self._added: PluginServer | None = None
        self.setWindowTitle("Add Plugin")
        # Wide enough for a local plugin's socket path and a full URL on one
        # line, never wider than most of the screen.
        screen = screen_of(parent)
        available = screen.availableGeometry().width() if screen is not None else ADD_PLUGIN_WIDTH
        self.setMinimumWidth(min(ADD_PLUGIN_WIDTH, int(available * 0.9)))
        apply_form_theme(self)
        layout = install_dialog_chrome(self, "Add plugin")
        layout.setSpacing(12)
        intro = QLabel("Choose a running plugin on this recorder, or connect by URL.")
        intro.setWordWrap(True)
        set_label_role(intro, "hint")
        layout.addWidget(intro)
        self.source = Segmented([("Local", "local"), ("URL", "url")])
        self.source.setAccessibleName("Plugin connection type")
        layout.addWidget(self.source)
        self.local_panel = QWidget()
        local = QVBoxLayout(self.local_panel)
        local.setContentsMargins(0, 0, 0, 0)
        label = QLabel("Local plugin")
        self.local_plugins = QComboBox()
        self.local_plugins.setAccessibleName("Local plugin")
        label.setBuddy(self.local_plugins)
        local.addWidget(label)
        row = QHBoxLayout()
        row.addWidget(self.local_plugins, 1)
        self.refresh_button = QPushButton("Refresh")
        self.refresh_button.clicked.connect(self.refresh)
        row.addWidget(self.refresh_button)
        local.addLayout(row)
        self.local_note = QLabel("Looking for plugin sockets…")
        self.local_note.setWordWrap(True)
        set_label_role(self.local_note, "hint")
        local.addWidget(self.local_note)
        layout.addWidget(self.local_panel)
        self.url_panel = QWidget()
        url_form = QFormLayout(self.url_panel)
        url_form.setContentsMargins(0, 0, 0, 0)
        self.address_edit = QLineEdit()
        self.address_edit.setMaxLength(2048)
        self.address_edit.setPlaceholderText("quic://host:port or tls://host:port")
        self.address_edit.setAccessibleName("Plugin URL")
        url_form.addRow("Plugin URL", self.address_edit)
        hint = QLabel("Start the plugin first. Use TLS when its network blocks QUIC.")
        hint.setWordWrap(True)
        set_label_role(hint, "hint")
        url_form.addRow("", hint)
        layout.addWidget(self.url_panel)
        form = QFormLayout()
        self.name_edit = QLineEdit()
        self.name_edit.setMaxLength(64)
        self.name_edit.setAccessibleName("Plugin name")
        form.addRow("Name", self.name_edit)
        layout.addLayout(form)
        align_labels(url_form, form)
        self.problem = QLabel("")
        self.problem.setWordWrap(True)
        set_status_tone(self.problem, "error")
        layout.addWidget(self.problem)
        self.buttons = QDialogButtonBox(
            QDialogButtonBox.StandardButton.Ok | QDialogButtonBox.StandardButton.Cancel
        )
        self.add_button = self.buttons.button(QDialogButtonBox.StandardButton.Ok)
        self.add_button.setText("Add")
        self.buttons.accepted.connect(self.accept)
        self.buttons.rejected.connect(self.reject)
        style_button_box(self.buttons)
        layout.addWidget(self.buttons)
        self.source.changed.connect(self._source_changed)
        self.local_plugins.currentIndexChanged.connect(self._local_changed)
        self._source_changed("local")

    def showEvent(self, event: QShowEvent) -> None:
        super().showEvent(event)
        if not self._started:
            self._started = True
            self.refresh()

    def _source_changed(self, value: object) -> None:
        self.local_panel.setVisible(value == "local")
        self.url_panel.setVisible(value == "url")
        self.problem.clear()
        self._local_changed()

    def _local_changed(self) -> None:
        candidate = self.local_plugins.currentData()
        local = self.source.value() == "local"
        valid = isinstance(candidate, dict) and not candidate.get("added_as")
        self.add_button.setEnabled(
            self._worker is None and not self._adding and (not local or valid)
        )
        if local and isinstance(candidate, dict):
            manifest = candidate.get("manifest", {})
            self.name_edit.setText(str(manifest.get("id", "")))
            self.local_note.setText(
                f"Already added as {candidate['added_as']}."
                if candidate.get("added_as")
                else str(candidate.get("address", ""))
            )

    def refresh(self) -> None:
        if self._worker is not None:
            return
        self.refresh_button.setEnabled(False)
        self.local_note.setText("Looking for plugin sockets…")
        self._job(lambda rpc: rpc("plugins.discover", {}), self._discovered)

    def _job(self, job: Callable[[PluginsRpc], Any], done: Callable[[object], None]) -> None:
        worker = Job(self._rpc, job)
        worker.done.connect(done)
        worker.finished.connect(worker.deleteLater)
        self._worker = worker
        worker.start()

    def _discovered(self, result: object) -> None:
        self._worker = None
        if self._closed:
            return
        self.refresh_button.setEnabled(True)
        self.local_plugins.clear()
        if isinstance(result, Exception):
            self.local_note.setText(f"Local plugins could not be read: {result}")
            return
        entries = result.get("plugins", []) if isinstance(result, dict) else []
        errors = []
        for candidate in entries:
            if not isinstance(candidate, dict):
                continue
            manifest = candidate.get("manifest")
            if not isinstance(manifest, dict):
                if candidate.get("error"):
                    errors.append(str(candidate["error"]))
                continue
            label = str(manifest.get("name") or manifest.get("id"))
            if candidate.get("added_as"):
                label += " · Already added"
            self.local_plugins.addItem(label, candidate)
        available = next(
            (
                i
                for i in range(self.local_plugins.count())
                if not self.local_plugins.itemData(i).get("added_as")
            ),
            -1,
        )
        self.local_plugins.setCurrentIndex(available if available >= 0 else 0)
        if not self.local_plugins.count():
            self.local_note.setText(
                errors[0]
                if errors
                else "No running local plugins found. Start a plugin, then refresh."
            )
        self._local_changed()

    def server(self) -> PluginServer:
        if self._added is not None:
            return self._added
        candidate = self.local_plugins.currentData()
        address = (
            str(candidate["address"])
            if self.source.value() == "local" and isinstance(candidate, dict)
            else self.address_edit.text().strip()
        )
        return PluginServer(self.name_edit.text().strip(), address)

    def accept(self) -> None:
        if self._worker is not None:
            return
        server = self.server()
        problem = server_id_problem(server.id, self._taken) or address_problem(server.address)
        if self.source.value() == "url" and not server.address.startswith(("quic:", "tls:")):
            problem = "Use a quic://host:port or tls://host:port URL."
        if self.source.value() == "local":
            candidate = self.local_plugins.currentData()
            if not isinstance(candidate, dict):
                problem = "Choose a running local plugin."
            elif candidate.get("added_as"):
                problem = "This plugin has already been added."
        if problem:
            self.problem.setText(problem)
            return
        self._adding = True
        for control in (
            self.source,
            self.name_edit,
            self.address_edit,
            self.local_plugins,
            self.refresh_button,
        ):
            control.setEnabled(False)
        self.problem.clear()
        self.add_button.setText("Adding…")
        self.add_button.setEnabled(False)
        self.buttons.button(QDialogButtonBox.StandardButton.Cancel).setEnabled(False)
        self._job(
            lambda rpc: rpc("plugins.add", {"id": server.id, "address": server.address}),
            self._on_added,
        )

    def _on_added(self, result: object) -> None:
        self._worker = None
        self._adding = False
        for control in (
            self.source,
            self.name_edit,
            self.address_edit,
            self.local_plugins,
            self.refresh_button,
        ):
            control.setEnabled(True)
        self.add_button.setText("Add")
        self.buttons.button(QDialogButtonBox.StandardButton.Cancel).setEnabled(True)
        self._local_changed()
        if isinstance(result, Exception):
            self.problem.setText(str(result))
            return
        servers = PluginsConfig.from_dict({"servers": [result]}).servers
        if not servers:
            self.problem.setText("The recorder returned an invalid plugin.")
            return
        self._added = servers[0]
        self._closed = True
        QDialog.accept(self)

    def reject(self) -> None:
        if self._adding:
            return
        self._closed = True
        super().reject()


class _ManyChoices(ChoiceList):
    """Any number of a plugin's choices (``many`` settings): check boxes, or
    with many options a searchable scrolling list. Its description is shown
    by the form, under it."""

    def __init__(self, item: FormField, value: object, parent: QWidget | None = None) -> None:
        chosen = [str(v) for v in value] if isinstance(value, list) else []
        super().__init__(
            item.choices, item.choice_labels, chosen, noun=item.title.lower(), parent=parent
        )


ALERT_TIP = (
    "On: events of this kind are alerts and can send notifications. "
    "Off: they are only recorded and listed."
)


class _ClassesPicker(QWidget):
    """The classes a detection plugin reports (``nw:classes``) as a table: a
    check box and name, then (for a chosen class) its confidence, whether it
    sends alerts (``alerts``: the ids of the plugin's own list setting) and a
    button opening its fine-tuning under the row. Only the classes in use show;
    the search box and "Show all N" reach the others. Controls are made when a
    class is first chosen and the fine-tuning panel when first opened, so 80
    classes cost 80 check boxes. Ids the schema does not list (a model that
    changed) are kept as saved."""

    #: The list is as tall as its rows, up to about eight of them.
    ROW_HEIGHT = 38
    LIST_HEIGHT = 8 * ROW_HEIGHT + 6
    #: Widths of the columns after the name.
    CONFIDENCE_WIDTH = 250
    SPIN_WIDTH = 104
    ALERT_WIDTH = 64
    SHAPE_WIDTH = 150

    changed = Signal()

    def __init__(
        self,
        item: FormField,
        value: object,
        parent: QWidget | None = None,
        *,
        alerts: list[Any] | None = None,
    ) -> None:
        super().__init__(parent)
        self._item = item
        #: The classes that send alerts; None when the plugin has no such list.
        self._alerts = None if alerts is None else list(alerts)
        self.alert_boxes: dict[str, QCheckBox] = {}
        self.sliders: dict[str, QSlider] = {}
        saved: dict[str, int | None] = {}
        self._raw: dict[str, dict[str, Any]] = {}
        self._unknown: list[Any] = []
        for entry in value if isinstance(value, list) else []:
            ident = entry.get("id") if isinstance(entry, dict) else entry
            if not isinstance(ident, str):
                continue
            if ident not in item.choices:
                self._unknown.append(entry)
                continue
            raw = entry.get("confidence") if isinstance(entry, dict) else None
            self._raw[ident] = entry if isinstance(entry, dict) else {}
            saved[ident] = (
                int(raw) if isinstance(raw, (int, float)) and not isinstance(raw, bool) else None
            )
        self._saved = saved
        # "Confirmed at" is a column of its own unless the plugin calls it
        # fine-tuning; the other fields (size and shape) open under the row.
        self._inline = next(
            (f for f in item.class_fields if f.key == "confirm" and not f.advanced), None
        )
        suggested = [
            str(e["id"])
            for e in (item.default if isinstance(item.default, list) else [])
            if isinstance(e, dict) and "id" in e
        ]
        #: The rows shown before a search or "Show all": grows as classes are chosen.
        self._short = set(short_list(item.choices, list(saved), suggested))
        self._panel_fields = [f for f in item.class_fields if f is not self._inline]
        layout = QVBoxLayout(self)
        layout.setContentsMargins(0, 0, 0, 0)
        layout.setSpacing(6)
        if item.description:
            # What the picker is for, under its title (the form shows no
            # description for this field itself).
            about = QLabel(item.description)
            about.setWordWrap(True)
            set_label_role(about, "hint")
            layout.addWidget(about)
        #: The models this camera uses, and their check boxes: asked first, also
        #: with one model (hidden, nobody found where to choose).
        #: Only their kinds are offered below.
        self.model_boxes: dict[str, QCheckBox] = {}
        self._models_on = {
            model.ident
            for ident in (list(saved) or suggested)
            if (model := model_of(item.models, ident)) is not None
        }
        if item.models:
            self._models_row(layout)
        top = QHBoxLayout()
        top.setSpacing(12)
        self.search = QLineEdit()
        self.search.setPlaceholderText(f"Find another kind ({len(item.choices)} in all)")
        self.search.setClearButtonEnabled(True)
        self.search.setAccessibleName("Search kinds to detect")
        self.search.textChanged.connect(self._filter)
        top.addWidget(self.search, 1)
        self.show_all = show_all_button(len(item.choices))
        self.show_all.toggled.connect(self._filter)
        self.show_all.toggled.connect(lambda _on: self._say_models())
        top.addWidget(self.show_all)
        self.summary = QLabel()
        set_label_role(self.summary, "hint")
        top.addWidget(self.summary)
        layout.addLayout(top)
        self._boxes: dict[str, QCheckBox] | None = None
        self.spins: dict[str, QSpinBox] = {}
        #: Each class's extra inputs made so far: class id -> field key -> input.
        self.extras: dict[str, dict[str, QWidget]] = {}
        self._row: dict[str, int] = {}
        self._shape_buttons: dict[str, QPushButton] = {}
        self._panels: dict[str, QWidget] = {}
        self._filtered_out: set[str] = set()
        self._header(layout)
        body = QWidget()
        self._grid = QGridLayout(body)
        self._grid.setContentsMargins(8, 2, 8, 2)
        self._grid.setHorizontalSpacing(12)
        self._grid.setVerticalSpacing(0)
        self._columns(self._grid)
        self._grid.setRowStretch(2 * len(item.choices), 1)
        self.empty = QLabel("Nothing matches.", body)
        set_label_role(self.empty, "hint")
        self.empty.hide()
        self._grid.addWidget(self.empty, 2 * len(item.choices) + 1, 0, 1, 5)
        self._scroll = QScrollArea()
        self._scroll.setWidgetResizable(True)
        self._scroll.setObjectName("kindList")
        body.setObjectName("kindRows")
        self._scroll.viewport().setAutoFillBackground(False)
        self._scroll.setHorizontalScrollBarPolicy(Qt.ScrollBarPolicy.ScrollBarAlwaysOff)
        self._scroll.setWidget(body)
        self._visible = len(self._short)
        self._fit_height()
        layout.addWidget(self._scroll)
        self._summarise()

    @property
    def boxes(self) -> dict[str, QCheckBox]:
        """The check boxes by class. The rows are made when the list first
        appears (or when asked), so opening the form stays quick."""
        if self._boxes is None:
            self._build_rows()
        assert self._boxes is not None
        return self._boxes

    def showEvent(self, event: QShowEvent) -> None:
        super().showEvent(event)
        if self._boxes is None:
            QTimer.singleShot(0, self._build_rows)

    def _build_rows(self) -> None:
        if self._boxes is not None:
            return
        item = self._item
        body = self._grid.parentWidget()
        boxes: dict[str, QCheckBox] = {}
        self._boxes = boxes
        for index, choice in enumerate(chosen_first(item.choices, list(self._saved))):
            box = QCheckBox(item.choice_labels.get(choice, choice), body)
            box.setChecked(choice in self._saved)
            boxes[choice] = box
            self._row[choice] = 2 * index
            self._grid.addWidget(box, 2 * index, 0)
        self._boxes = {c: boxes[c] for c in item.choices}
        for choice, box in self._boxes.items():
            if box.isChecked():
                self._ensure_controls(choice)
            box.toggled.connect(lambda on, c=choice: self._chosen(c, on))
        self._filter()

    # -- models ---------------------------------------------------------

    def _models_row(self, layout: QVBoxLayout) -> None:
        title = QLabel("Models")
        set_label_role(title, "emphasis")
        layout.addWidget(title)
        grid = FieldGrid(cell_width=250, max_columns=3)
        for model in self._item.models:
            box = QCheckBox(model.name)
            box.setChecked(model.ident in self._models_on)
            if not model.ready:
                box.setText(f"{model.name} (can't be used)")
                box.setToolTip(model.error)
                box.setEnabled(box.isChecked())  # it can be let go of
            box.toggled.connect(lambda on, m=model: self._use_model(m, on))
            self.model_boxes[model.ident] = box
            grid.add(box)
        layout.addWidget(grid)
        self.model_note = QLabel("")
        self.model_note.setWordWrap(True)
        layout.addWidget(self.model_note)

    def _use_model(self, model: PluginModel, on: bool) -> None:
        """Choosing a model chooses the kinds it starts with; letting go of it
        lets go of all of its kinds: a camera runs the models of its kinds."""
        own = [c for c in self._item.choices if model_of(self._item.models, c) == model]
        if on:
            self._models_on.add(model.ident)
            start = [c for c in model.start if c in own]
            # With nothing to start with, some rows to choose from.
            self._short.update(start or own[:8])
            for choice in start:
                self.boxes[choice].setChecked(True)
        else:
            self._models_on.discard(model.ident)
            for choice in own:
                self.boxes[choice].setChecked(False)
        self._filter()
        self._summarise()
        self.changed.emit()

    def _offered(self, choice: str) -> bool:
        """Whether a model this camera uses knows it."""
        if not self.model_boxes:
            return True
        model = model_of(self._item.models, choice)
        return model is None or model.ident in self._models_on

    def _say_models(self) -> None:
        if not self.model_boxes:
            return
        offered = sum(self._offered(c) for c in self._item.choices)
        self.search.setPlaceholderText(f"Find another kind ({offered} in all)")
        self.show_all.setText("Show fewer" if self.show_all.isChecked() else f"Show all {offered}")
        chosen = self.chosen()
        idle = [
            m.name
            for m in self._item.models
            if m.ident in self._models_on
            and not any(model_of(self._item.models, c) == m for c in chosen)
        ]
        if not self._models_on:
            text, tone = "Choose a model, or nothing is looked for.", "warning"
        elif idle:
            text, tone = f"Choose what {' and '.join(idle)} should look for below.", "warning"
        elif len(self._models_on) > 1:
            text, tone = (
                "Each model looks at every picture, so more models take more time.",
                "muted",
            )
        elif len(self._item.models) == 1 and self._item.adds_models:
            text, tone = (
                "To use your own model here, add it on the plugin's page (Models → Add Model…).",
                "muted",
            )
        else:
            text, tone = "", "muted"
        self.model_note.setText(text)
        self.model_note.setVisible(bool(text))
        set_status_tone(self.model_note, tone)

    # -- layout ---------------------------------------------------------

    def _columns(self, grid: QGridLayout) -> None:
        grid.setColumnStretch(0, 1)
        grid.setColumnStretch(1, 1 if self._item.has_confidence else 0)
        widths = (
            self.CONFIDENCE_WIDTH if self._item.has_confidence else 0,
            self.SPIN_WIDTH if self._inline else 0,
            self.ALERT_WIDTH if self._alerts is not None else 0,
            self.SHAPE_WIDTH if self._panel_fields else 0,
        )
        for column, width in enumerate(widths, start=1):
            grid.setColumnMinimumWidth(column, width)

    def _header(self, layout: QVBoxLayout) -> None:
        """Column labels over the list; what each means is its tooltip, and the
        ends of the confidence slider say which way finds more."""
        item = self._item
        header = QWidget()
        grid = QGridLayout(header)
        # The list's frame and scroll bar take a little width the header must too.
        grid.setContentsMargins(10, 0, 10 + 14, 0)
        grid.setHorizontalSpacing(12)
        grid.setVerticalSpacing(0)
        self._columns(grid)
        columns = [
            ("Kind", ""),
            (item.confidence_title, item.confidence_description)
            if item.has_confidence
            else ("", ""),
            (self._inline.title, self._inline.description) if self._inline else ("", ""),
            ("Alert", ALERT_TIP) if self._alerts is not None else ("", ""),
            ("", ""),
        ]
        for column, (title, tip) in enumerate(columns):
            if title:
                label = QLabel(title)
                label.setToolTip(tip)
                set_label_role(label, "sectionLabel")
                grid.addWidget(label, 0, column)
        if item.has_confidence and item.confidence_ends is not None:
            ends = QHBoxLayout()
            for index, text in enumerate(item.confidence_ends):
                note = QLabel(text)
                set_label_role(note, "hint")
                if index:
                    ends.addStretch(1)
                ends.addWidget(note)
            # Under the slider only: the number's box is beside it.
            ends.addSpacing(self.SPIN_WIDTH - 12)
            grid.addLayout(ends, 1, 1)
        layout.addWidget(header)
        if self._inline is not None:
            # A plugin that explains nothing by its slider's ends: in words.
            for title, text in (
                (item.confidence_title, item.confidence_description),
                (self._inline.title, self._inline.description),
            ):
                if text:
                    note = QLabel(f"{title}: {text}")
                    note.setWordWrap(True)
                    set_label_role(note, "hint")
                    layout.addWidget(note)

    # -- a class's controls, made when first needed -----------------------

    def _ensure_controls(self, choice: str) -> None:
        if choice in self.extras:
            return
        item = self._item
        row = self._row[choice]
        body = self._grid.parentWidget()
        box = self.boxes[choice]
        self.extras[choice] = {}
        if item.has_confidence:
            spin = QSpinBox(body)
            spin.setRange(item.confidence_min, item.confidence_max)
            spin.setSuffix(" %")
            spin.setAccessibleName(f"{item.confidence_title} for {box.text()}")
            if item.confidence_description:
                spin.setToolTip(item.confidence_description)
            start = self._saved.get(choice)
            if start is None:
                start = item.class_defaults.get(choice, item.confidence_default)
            spin.setValue(start)
            self.spins[choice] = spin
            slider = QSlider(Qt.Orientation.Horizontal, body)
            slider.setRange(item.confidence_min, item.confidence_max)
            slider.setValue(start)
            slider.setAccessibleName(spin.accessibleName())
            slider.setToolTip(item.confidence_description)
            slider.valueChanged.connect(spin.setValue)
            spin.valueChanged.connect(slider.setValue)
            spin.valueChanged.connect(lambda _v: self.changed.emit())
            guard_wheel(self, spin, slider)
            spin.setFixedWidth(self.SPIN_WIDTH - 24)
            self.sliders[choice] = slider
            pair = QHBoxLayout()
            pair.setSpacing(10)
            pair.addWidget(slider, 1)
            pair.addWidget(spin)
            self._grid.addLayout(pair, row, 1)
        if self._inline is not None:
            self._extra_input(choice, self._inline, body, self._grid, row, 2)
        if self._alerts is not None:
            bell = as_switch(QCheckBox(body))
            bell.setAccessibleName(f"Alerts for {box.text()}")
            bell.setToolTip(ALERT_TIP)
            bell.setChecked(choice in self._alerts)
            bell.toggled.connect(lambda on, c=choice: self._set_alert(c, on))
            self.alert_boxes[choice] = bell
            self._grid.addWidget(bell, row, 3)
        if self._panel_fields:
            button = QPushButton(body)
            button.setCheckable(True)
            set_button_variant(button, "ghost" if self._folds_confirm else "secondary")
            button.setAccessibleName(f"Fine-tune {box.text()}")
            button.setToolTip("How long it must be seen, and the sizes and shapes that count")
            button.setIcon(chevron_icon(False))
            button.toggled.connect(lambda on, c=choice: self._open_panel(c, on))
            button.clicked.connect(lambda on, c=choice: self._reveal_panel(c, on))
            self._shape_buttons[choice] = button
            self._grid.addWidget(button, row, 4)
            self._update_summary(choice)
        self._show_controls(choice, box.isChecked() and choice not in self._filtered_out)

    def _extra_input(
        self,
        choice: str,
        extra: ExtraField,
        parent: QWidget,
        grid: QGridLayout,
        row: int,
        column: int,
    ) -> QWidget:
        widget = make_input(extra)
        widget.setParent(parent)
        set_value(widget, extra, self._raw.get(choice, {}).get(extra.key))
        if extra.description:
            widget.setToolTip(extra.description)
        connect_changed(widget, lambda c=choice: self._update_summary(c))
        self.extras[choice][extra.key] = widget
        grid.addWidget(widget, row, column)
        return widget

    def _show_controls(self, choice: str, shown: bool) -> None:
        for widget in (
            self.spins.get(choice),
            self.sliders.get(choice),
            self.alert_boxes.get(choice),
            self._shape_buttons.get(choice),
            *self.extras.get(choice, {}).values(),
        ):
            if widget is not None and widget.parent() is self._grid.parentWidget():
                widget.setVisible(shown)
        panel = self._panels.get(choice)
        button = self._shape_buttons.get(choice)
        if panel is not None:
            panel.setVisible(shown and button is not None and button.isChecked())

    def _chosen(self, choice: str, on: bool) -> None:
        if on:
            self._ensure_controls(choice)
        for widget in (
            self.spins.get(choice),
            self.sliders.get(choice),
            *self.extras.get(choice, {}).values(),
        ):
            if widget is not None:
                widget.setEnabled(on)
        self._show_controls(choice, on and choice not in self._filtered_out)
        if on:
            self._short.add(choice)
        self._summarise()
        self._fit_height()
        self.changed.emit()

    def _set_alert(self, choice: str, on: bool) -> None:
        assert self._alerts is not None
        self._alerts = [c for c in self._alerts if c != choice] + ([choice] if on else [])
        self.changed.emit()

    def alerts(self) -> list[Any]:
        """The classes that send alerts, in the model's order. One that is not
        detected now keeps its choice, and ids the schema lacks are kept."""
        chosen = self._alerts or []
        known = [c for c in self._item.choices if c in chosen]
        return known + [c for c in chosen if c not in self._item.choices]

    def chosen(self) -> list[str]:
        if self._boxes is None:
            return [c for c in self._item.choices if c in self._saved]
        return [c for c, box in self._boxes.items() if box.isChecked()]

    @property
    def _folds_confirm(self) -> bool:
        return any(f.key == "confirm" for f in self._panel_fields)

    def extra_input(self, choice: str, key: str) -> QWidget:
        """The input of a class's field, made if it was not yet."""
        self._build_rows()  # the rows exist
        self._ensure_controls(choice)
        if key not in self.extras[choice]:
            self._make_panel(choice)
        return self.extras[choice][key]

    def _make_panel(self, choice: str) -> QWidget:
        panel = self._panels.get(choice)
        if panel is not None:
            return panel
        body = self._grid.parentWidget()
        panel = QFrame(body)
        panel.setObjectName("kindPanel")
        grid = QGridLayout(panel)
        grid.setContentsMargins(16, 12, 16, 14)
        grid.setHorizontalSpacing(24)
        grid.setVerticalSpacing(10)
        for index, extra in enumerate(self._panel_fields):
            holder = QWidget(panel)
            holder_grid = QGridLayout(holder)
            holder_grid.setContentsMargins(0, 0, 0, 0)
            widget = self._extra_input(choice, extra, holder, holder_grid, 1, 0)
            widget.setFixedWidth(self.SPIN_WIDTH + 16)
            holder_grid.setColumnStretch(1, 1)
            title = QLabel(extra.title, holder)
            set_label_role(title, "emphasis")
            holder_grid.addWidget(title, 0, 0)
            if extra.description:
                note = QLabel(extra.description, holder)
                note.setWordWrap(True)
                set_label_role(note, "hint")
                holder_grid.addWidget(note, 2, 0)
            grid.addWidget(holder, index // 2, index % 2, Qt.AlignmentFlag.AlignTop)
        grid.setColumnStretch(0, 1)
        grid.setColumnStretch(1, 1)
        self._panels[choice] = panel
        self._grid.addWidget(panel, self._row[choice] + 1, 0, 1, 5)
        return panel

    def _open_panel(self, choice: str, on: bool) -> None:
        panel = self._make_panel(choice)
        with in_one_step(self):
            panel.setVisible(on)
            self._shape_buttons[choice].setIcon(chevron_icon(on))
            self._fit_height()

    def _reveal_panel(self, choice: str, on: bool) -> None:
        if on:
            reveal(self._panels[choice])

    def _fit_height(self) -> None:
        """As tall as the rows shown (to a limit), with room for open panels."""
        width = max(self._scroll.viewport().width(), 600)
        extra = 0
        for choice, panel in self._panels.items():
            button = self._shape_buttons.get(choice)
            if button is not None and button.isChecked() and not panel.isHidden():
                layout = panel.layout()
                extra += layout.totalHeightForWidth(width) if layout is not None else 0
        rows = max(1, self._visible) * self.ROW_HEIGHT + 6
        self._scroll.setFixedHeight(min(self.LIST_HEIGHT, rows) + min(extra, 420))

    def _field_value(self, choice: str, extra: ExtraField) -> Any:
        widget = self.extras.get(choice, {}).get(extra.key)
        if widget is not None:
            return get_value(widget)
        return extra.value_of(self._raw.get(choice, {}).get(extra.key))

    def _summary_text(self, choice: str) -> str:
        shape = {f.key: f for f in self._panel_fields}
        values = {k: self._field_value(choice, f) for k, f in shape.items()}
        defaults = {k: f.initial() for k, f in shape.items()}
        if self._folds_confirm:
            changed = sum(values[k] != defaults[k] for k in shape)
            return f"Fine-tune ({changed})" if changed else "Fine-tune"
        if not {"min_size", "max_size", "min_ratio", "max_ratio"} & shape.keys():
            return "More"
        return shape_summary(values, defaults)

    def _update_summary(self, choice: str) -> None:
        button = self._shape_buttons.get(choice)
        if button is not None:
            button.setText(self._summary_text(choice))
        self.changed.emit()

    # -- search, summary, values -----------------------------------------

    def _filter(self, *_args: object) -> None:
        needle = self.search.text().strip().casefold()
        everything = self.show_all.isChecked()
        shown = 0
        self._filtered_out = set()
        for choice, box in self.boxes.items():
            if not self._offered(choice):
                visible = False
            elif needle:
                visible = needle in box.text().casefold() or needle in choice.casefold()
            else:
                visible = everything or choice in self._short
            box.setVisible(visible)
            # A hidden row takes no height, so the list has no gaps.
            self._grid.setRowMinimumHeight(self._row[choice], self.ROW_HEIGHT if visible else 0)
            if not visible:
                self._filtered_out.add(choice)
            self._show_controls(choice, visible and box.isChecked())
            shown += visible
        self._visible = shown
        self.empty.setVisible(shown == 0)
        self._fit_height()

    def _summarise(self, *_args: object) -> None:
        self.summary.setText(f"{len(self.chosen())} chosen")
        self._say_models()

    def values(self) -> list[Any]:
        chosen: list[Any] = []
        for choice, box in self.boxes.items():
            if not box.isChecked():
                continue
            self._ensure_controls(choice)
            entry: dict[str, Any] = {
                k: v for k, v in self._raw.get(choice, {}).items() if k != "confidence"
            } | {"id": choice}
            if choice in self.spins:
                entry["confidence"] = self.spins[choice].value()
            for extra in self._item.class_fields:
                entry[extra.key] = self._field_value(choice, extra)
            chosen.append(entry)
        return chosen + self._unknown


def _value_of(widget: QWidget) -> Any:
    """What an input of the settings form holds."""
    if isinstance(widget, (_ClassesPicker, _ManyChoices, WeekSchedule)):
        return widget.values()
    if isinstance(widget, QCheckBox):
        return widget.isChecked()
    if isinstance(widget, QComboBox):
        return widget.currentData()
    if isinstance(widget, QSpinBox):
        return widget.value()
    if isinstance(widget, QDoubleSpinBox):
        return round(widget.value(), 3)
    return widget.text() if isinstance(widget, QLineEdit) else None


def _default_of(item: FormField) -> Any:
    """What the input shows when nothing is saved."""
    return _value_of(BindingEditor._input(item, item.default))


def _on_edit(widget: QWidget, slot: Callable[[], None]) -> None:
    """Call ``slot`` when the user changes an input of the settings form."""
    if isinstance(widget, (_ClassesPicker, _ManyChoices, WeekSchedule)):
        widget.changed.connect(slot)
    elif isinstance(widget, QCheckBox):
        widget.toggled.connect(lambda _on: slot())
    elif isinstance(widget, QComboBox):
        widget.currentIndexChanged.connect(lambda _i: slot())
    elif isinstance(widget, (QSpinBox, QDoubleSpinBox)):
        widget.valueChanged.connect(lambda _v: slot())
    elif isinstance(widget, QLineEdit):
        widget.textChanged.connect(lambda _t: slot())


def _with_slider(spin: QSpinBox, title: str) -> QWidget:
    """A short range (such as 1 to 10) as a slider, its number beside it."""
    pair = QWidget()
    row = QHBoxLayout(pair)
    row.setContentsMargins(0, 0, 0, 0)
    row.setSpacing(10)
    slider = QSlider(Qt.Orientation.Horizontal)
    slider.setRange(spin.minimum(), spin.maximum())
    slider.setValue(spin.value())
    slider.setPageStep(1)
    slider.setMaximumWidth(280)
    slider.setAccessibleName(title)
    slider.setToolTip(spin.toolTip())
    slider.valueChanged.connect(spin.setValue)
    spin.valueChanged.connect(slider.setValue)
    guard_wheel(pair, slider)
    spin.setFixedWidth(72)
    row.addWidget(slider, 1)
    row.addWidget(spin)
    row.addStretch(0)
    return pair


def _plain_card() -> tuple[QFrame, QVBoxLayout, None]:
    """A settings card without a title: one line of its own."""
    card = QFrame()
    card.setObjectName("settingsCard")
    body = QVBoxLayout(card)
    body.setContentsMargins(16, 10, 16, 10)
    return card, body, None


class BindingEditor(QWidget):
    """A camera's settings for a plugin. Settings the form cannot show are
    kept as they were; a camera moving from the built-in motion detector
    starts with its settings and zones."""

    def __init__(
        self,
        manifest: Manifest | None,
        cameras: list[Camera],
        binding: PluginBinding | None,
        *,
        endpoint: str | None = None,
        parent: QWidget | None = None,
    ) -> None:
        super().__init__(parent)
        self._manifest = manifest
        self._cameras = cameras
        self._existing = binding
        self._fields = form_fields(manifest.config_schema if manifest else None)
        self._inputs: dict[str, QWidget] = {}
        self._layer_boxes: dict[str, QCheckBox] = {}
        self._zones: ZoneEditor | None = None
        self._zones_key = ""
        self._shapes: ShapeEditor | None = None
        #: The settings as the form showed them, taken once it shows (reading
        #: them makes every row).
        self._opened_as: PluginBinding | None = None
        #: The list setting shown as the class table's Alert column.
        self._alerts_key = ""

        layout = QVBoxLayout(self)
        layout.setContentsMargins(0, 0, 0, 0)
        layout.setSpacing(12)
        # On or off, and for a new camera which one, before anything else.
        top, top_body, _ = settings_card("Camera") if binding is None else _plain_card()
        self.camera = QComboBox()
        self.camera.setAccessibleName("Camera")
        self.camera.setMinimumWidth(280)
        for camera in cameras:
            self.camera.addItem(camera.name, camera.id)
        top_body.addWidget(self.camera, 0, Qt.AlignmentFlag.AlignLeft)
        if binding is not None:
            # The page already names the camera; it cannot change here.
            self.camera.setEnabled(False)
            self.camera.hide()
        self.enabled = as_switch(QCheckBox("Analyse this camera"))
        self.enabled.setToolTip("Off keeps these settings and stops the analysis")
        self.enabled.setChecked(binding.enabled if binding is not None else True)
        top_body.addWidget(self.enabled)
        layout.addWidget(top)
        # What the plugin receives and what the wall shows: rarely changed, last.
        self.video = Fold(
            "Video and live wall",
            about="Which stream is analysed, who decodes it, and what is drawn on the live wall",
        )
        general_body = self.video.body
        form = QFormLayout()
        form.setHorizontalSpacing(16)
        form.setVerticalSpacing(10)
        form.setLabelAlignment(Qt.AlignmentFlag.AlignLeft | Qt.AlignmentFlag.AlignVCenter)
        form.setFieldGrowthPolicy(QFormLayout.FieldGrowthPolicy.FieldsStayAtSizeHint)
        self.stream = QComboBox()
        self.stream.setAccessibleName("Video the plugin analyses")
        self.stream.setMinimumWidth(280)
        for value, text in STREAM_TEXT:
            self.stream.addItem(text, value)
        chosen = binding.stream if binding is not None else None
        self.stream.setCurrentIndex(next(i for i, (v, _) in enumerate(STREAM_TEXT) if v == chosen))
        self.stream.setToolTip(
            "The camera's sub stream is smaller and cheaper to analyse; the main stream "
            "has more detail (useful for licence plates or faces far away)"
        )
        form.addRow("Video", self.stream)
        self.own_decoder = QCheckBox("Always decode in the plugin")
        self.own_decoder.setChecked(binding.own_decoder if binding is not None else False)
        self.own_decoder.setToolTip(
            "Off (automatic): the plugin uses the pictures NeuroWatch already decodes "
            "(for a video wall, or a stream set to decode all the time in the camera's "
            "settings) and decodes the camera itself only when there are none. On: it "
            "always decodes the camera itself."
        )
        if manifest is None or manifest.uses_recorder_pictures:
            form.addRow("Decoding", self.own_decoder)
        else:
            self.own_decoder.setVisible(False)
            only_own = QLabel("This plugin always decodes the camera itself.")
            set_label_role(only_own, "hint")
            form.addRow("Decoding", only_own)
        if manifest is not None and manifest.layers:
            shown = set(manifest.wall_layers(binding or PluginBinding("", "")))
            # Two to a row: one long row was the page's minimum width.
            boxes = QGridLayout()
            boxes.setHorizontalSpacing(16)
            boxes.setVerticalSpacing(6)
            for index, (ident, label, _default) in enumerate(manifest.layers):
                box = QCheckBox(label)
                box.setChecked(ident in shown)
                self._layer_boxes[ident] = box
                boxes.addWidget(box, index // 2, index % 2)
            boxes.setColumnStretch(2, 1)
            form.addRow("On the live wall", boxes)
        general_body.addLayout(form)

        config = binding.config if binding is not None else {}
        #: A class table's own alert column stands for the list setting it names.
        columns_of = {f.alerts_key for f in self._fields if f.alerts_key}
        folded = form_sections(self._fields)
        in_sections = {f.key for _title, items in folded for f in items}
        settings_fields = [
            f
            for f in self._fields
            if f.kind not in DRAWN_KINDS and f.key not in columns_of | in_sections
        ]
        note: QLabel | None = None
        if manifest is None:
            note = QLabel(
                "The plugin is not connected, so its settings cannot be shown. The camera "
                "can still be bound; its settings keep what they were."
            )
        elif not self._fields:
            note = QLabel("This plugin has no settings for its cameras.")
        if note is not None:
            note.setWordWrap(True)
            set_label_role(note, "hint")
            layout.addWidget(note)
        # Lanes, lines or areas: all of them together on one picture. A plugin with
        # zones alone (motion) keeps the simpler editor under its settings.
        drawn = [f for f in self._fields if f.kind in DRAWN_KINDS]
        if any(f.kind != "zones" for f in drawn):
            card, body, _ = settings_card(
                "Drawing on the picture",
                "Choose what to change, then click the camera's picture.",
            )
            self._shapes = ShapeEditor(
                drawn, dict(config), endpoint=endpoint, camera_id=self.camera_id()
            )
            body.addWidget(self._shapes)
            layout.addWidget(card)
        # The settings, then the camera picture under them at full width: the same
        # for every plugin with zones, whatever its settings need.
        columns = QHBoxLayout()
        columns.setSpacing(12)
        stacked = QVBoxLayout()
        stacked.setSpacing(12)
        zones_field = next((f for f in drawn if f.kind == "zones"), None)
        if self._shapes is not None:
            zones_field = None
        if settings_fields:
            # A lone class table is its own card: its title says what it is.
            lone = settings_fields[0] if len(settings_fields) == 1 else None
            title = lone.title if lone is not None and lone.kind == "classes" else "Settings"
            card, body, _ = settings_card(title)
            card.setMinimumWidth(300)
            if zones_field is None:
                # Readable at any window size: the settings stay this wide.
                card.setMaximumWidth(SETTINGS_WIDTH)
            for item in settings_fields:
                body.addWidget(self._block(item, config, with_title=title != item.title))
            body.addStretch(1)
            if zones_field is not None:
                stacked.addWidget(card)
            else:
                columns.addWidget(card, 1)
                columns.addStretch(0)
        if zones_field is not None:
            card, body, _ = settings_card(
                zones_field.title or "Zones",
                zones_field.description or "Draw where movement counts.",
            )
            zones = config.get(zones_field.key)
            self._zones = ZoneEditor(
                zones if isinstance(zones, list) else [],
                endpoint=endpoint,
                camera_id=self.camera_id(),
                area_fields=zones_field.area_fields,
            )
            self._suggest_kinds()
            self._zones_key = zones_field.key
            body.addWidget(self._zones)
            columns.addWidget(card, 1)
        layout.addLayout(stacked)
        layout.addLayout(columns)
        self._folds: list[tuple[Fold, list[tuple[FormField, Any]]]] = []
        for title, items in folded:
            fold = Fold(title, about=titles_text([item.title for item in items]))
            grid = FieldGrid(cell_width=360, max_columns=2)
            for item in items:
                grid.add(self._block(item, config), wide=item.kind == "week")
            fold.body.addWidget(grid)
            fold.setMaximumWidth(SETTINGS_WIDTH if zones_field is None else 16_777_215)
            self._folds.append((fold, [(f, _default_of(f)) for f in items]))
            layout.addWidget(fold)
        layout.addWidget(self.video)
        layout.addStretch(1)
        for widget in self._inputs.values():
            _on_edit(widget, self._summarise)
        for box in (self.own_decoder, *self._layer_boxes.values()):
            box.toggled.connect(lambda _on: self._summarise())
        self.stream.currentIndexChanged.connect(lambda _i: self._summarise())
        self._summarise()
        if manifest is None:
            self.video.set_open(True)
        self._config: dict[str, Any] = dict(config)

        self.camera.currentIndexChanged.connect(self._on_camera)
        self._on_camera()

    @property
    def manifest(self) -> Manifest | None:
        """What the form was drawn from."""
        return self._manifest

    def edited(self) -> bool:
        """Whether it holds changes that are not saved."""
        return self._opened_as is not None and self.binding("") != self._opened_as

    def showEvent(self, event: QShowEvent) -> None:
        super().showEvent(event)
        if self._opened_as is None:
            QTimer.singleShot(0, self, self._note_opened)

    def _note_opened(self) -> None:
        if self._opened_as is None:
            self._opened_as = self.binding("")

    def _block(
        self, item: FormField, config: dict[str, Any], *, with_title: bool = True
    ) -> QWidget:
        """One setting: its title, its input and what it means."""
        value = config.get(item.key, item.default)
        if item.kind == "classes" and item.alerts_key:
            listed = next(f for f in self._fields if f.key == item.alerts_key)
            alerts = config.get(listed.key, listed.default)
            widget: QWidget = _ClassesPicker(
                item, value, alerts=alerts if isinstance(alerts, list) else []
            )
            self._alerts_key = item.alerts_key
        else:
            widget = self._input(item, value)
        if isinstance(widget, _ClassesPicker):
            widget.changed.connect(self._suggest_kinds)
        elif item.description and item.kind != "week":
            widget.setToolTip(item.description)
        self._inputs[item.key] = widget
        if isinstance(widget, QSpinBox):
            guard_wheel(self, widget)
            if widget.maximum() - widget.minimum() <= SLIDER_RANGE:
                widget = _with_slider(widget, item.title)
        # The class picker shows its description itself, above its list.
        description = "" if item.kind == "classes" else item.description
        return setting_block(
            item.title, widget, description, with_title=with_title and item.kind != "bool"
        )

    def _suggest_kinds(self) -> None:
        """An area's lists offer the kinds this camera detects first."""
        picker = next((w for w in self._inputs.values() if isinstance(w, _ClassesPicker)), None)
        if picker is not None and self._zones is not None:
            self._zones.set_suggested(picker.chosen())

    def _summarise(self) -> None:
        """What each closed section holds that is not at its default."""
        for fold, items in self._folds:
            changed = [f.title for f, start in items if _value_of(self._inputs[f.key]) != start]
            fold.set_summary(changed_text(changed))
        changed = [] if self.stream.currentData() is None else ["Video"]
        if self.own_decoder.isChecked():
            changed.append("Decoding")
        if self._layer_boxes and self._wall_layers() is not None:
            changed.append("On the live wall")
        self.video.set_summary(changed_text(changed))

    @property
    def zones(self) -> ZoneEditor | None:
        return self._zones

    @property
    def shapes(self) -> ShapeEditor | None:
        return self._shapes

    def _pictures(self) -> list[ZoneEditor | ShapeEditor]:
        return [editor for editor in (self._shapes, self._zones) if editor is not None]

    def camera_id(self) -> str:
        return str(self.camera.currentData() or "")

    def _on_camera(self) -> None:
        for editor in self._pictures():
            editor.set_camera(self.camera_id() or None)
            if self.isVisible():
                editor.load_snapshot()

    def load_snapshot(self) -> None:
        """Take the camera's picture for the zones and lanes, once."""
        for editor in self._pictures():
            if not editor.canvas.has_snapshot():
                editor.load_snapshot()

    @staticmethod
    def _input(item: FormField, value: Any) -> QWidget:
        if item.kind == "bool":
            box = as_switch(QCheckBox(item.title))
            box.setChecked(bool(value))
            return box
        if item.kind == "many":
            return _ManyChoices(item, value)
        if item.kind == "week":
            return WeekSchedule(value)
        if item.kind == "classes":
            return _ClassesPicker(item, value)
        if item.kind == "choice":
            combo = QComboBox()
            for choice in item.choices:
                combo.addItem(item.choice_labels.get(choice, choice), choice)
            if str(value) in item.choices:
                combo.setCurrentIndex(item.choices.index(str(value)))
            return combo
        if item.kind == "int":
            spin = QSpinBox()
            spin.setRange(
                int(item.minimum) if item.minimum is not None else -1_000_000,
                int(item.maximum) if item.maximum is not None else 1_000_000,
            )
            spin.setValue(int(value) if isinstance(value, (int, float)) else spin.minimum())
            return spin
        if item.kind == "float":
            double = QDoubleSpinBox()
            double.setDecimals(1)
            double.setRange(
                float(item.minimum) if item.minimum is not None else -1e6,
                float(item.maximum) if item.maximum is not None else 1e6,
            )
            double.setValue(float(value) if isinstance(value, (int, float)) else double.minimum())
            return double
        return QLineEdit("" if value is None else str(value))

    def config(self) -> dict[str, Any]:
        """The plugin's settings to save: the form's values over what was there."""
        config = dict(self._config)
        for key, widget in self._inputs.items():
            config[key] = _value_of(widget)
            if isinstance(widget, _ClassesPicker) and self._alerts_key:
                config[self._alerts_key] = widget.alerts()
        if self._zones is not None:
            config[self._zones_key] = self._zones.zones()
        if self._shapes is not None:
            config.update(self._shapes.values())
        return config

    def _wall_layers(self) -> list[str] | None:
        """The chosen wall layers; None while they are the plugin's defaults
        (so a plugin that changes its defaults is followed)."""
        if not self._layer_boxes or self._manifest is None:
            return self._existing.wall_layers if self._existing is not None else None
        chosen = [ident for ident, box in self._layer_boxes.items() if box.isChecked()]
        defaults = [ident for ident, _label, on in self._manifest.layers if on]
        return None if chosen == defaults else chosen

    def binding(self, server: str) -> PluginBinding:
        return PluginBinding(
            server,
            self.camera_id(),
            self.enabled.isChecked(),
            self.config(),
            self.stream.currentData(),
            self._wall_layers(),
            self.own_decoder.isChecked(),
        )

    def problem(self) -> str | None:
        """Why these settings cannot be saved (shown where the problem is)."""
        for key, widget in self._inputs.items():
            if isinstance(widget, WeekSchedule) and (week := widget.problem()) is not None:
                for fold, items in self._folds:
                    if any(item.key == key for item, _start in items):
                        fold.set_open(True)
                return week
        if self._shapes is not None:
            shapes_problem = self._shapes.problem()
            if shapes_problem is not None:
                self._shapes.show_problem(shapes_problem)
                return shapes_problem
        if self._zones is not None and not self._zones.valid():
            text = "Complete each zone with 3–64 points, or remove it."
            self._zones.show_problem(text)
            return text
        return None

    def stop(self) -> None:
        for editor in self._pictures():
            editor.stop()


class BindingDialog(QDialog):
    """Bind a camera to a plugin: the camera and its settings."""

    def __init__(
        self,
        plugin_name: str,
        manifest: Manifest | None,
        cameras: list[Camera],
        binding: PluginBinding | None = None,
        *,
        endpoint: str | None = None,
        parent: QWidget | None = None,
    ) -> None:
        super().__init__(parent)
        editing = binding is not None
        title = f"{plugin_name}: camera settings" if editing else f"Bind a camera to {plugin_name}"
        self.setWindowTitle(title)
        apply_form_theme(self)
        layout = install_dialog_chrome(self, title, resizable=True)
        layout.setSpacing(12)
        self.editor = BindingEditor(manifest, cameras, binding, endpoint=endpoint)
        # Scrolls: the settings can be taller than the screen, and a window held
        # smaller than its contents lays them over each other.
        self.settings_area = QScrollArea()
        keep_scroll_bar_space(self.settings_area)
        self.settings_area.setWidgetResizable(True)
        self.settings_area.setFrameShape(QFrame.Shape.NoFrame)
        self.settings_area.setWidget(self.editor)
        layout.addWidget(self.settings_area, 1)
        buttons = QDialogButtonBox(
            QDialogButtonBox.StandardButton.Ok | QDialogButtonBox.StandardButton.Cancel
        )
        buttons.button(QDialogButtonBox.StandardButton.Ok).setText("Save" if editing else "Bind")
        buttons.accepted.connect(self.accept)
        buttons.rejected.connect(self.reject)
        style_button_box(buttons)
        layout.addWidget(buttons)
        self._open_size()

    def showEvent(self, event: Any) -> None:
        super().showEvent(event)
        self.editor.load_snapshot()

    def _open_size(self) -> None:
        screen = screen_of(self)
        if screen is None:
            return
        available = screen.availableGeometry()
        tall = self.editor.zones is not None or self.editor.shapes is not None
        size = QSize(
            min(int(available.width() * 0.7), 1180 if tall else 600),
            min(int(available.height() * 0.75), 760 if tall else self.sizeHint().height() + 40),
        )
        resize_window(self, size.expandedTo(self.minimumSizeHint()))

    def binding(self, server: str) -> PluginBinding:
        return self.editor.binding(server)

    def accept(self) -> None:
        if self.editor.problem() is None:
            super().accept()

    def done(self, result: int) -> None:
        self.editor.stop()
        super().done(result)
