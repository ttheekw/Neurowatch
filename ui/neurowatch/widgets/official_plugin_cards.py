"""NeuroWatch's own plugins (Motion and Detect) on the Plugins page: Install
and Enable, Enable, Update, Check for Update, Uninstall and Reinstall, with
the progress of the job that runs. They show as full cards (the empty page)
or as the compact row, one line per plugin (the top of the list page).

Every recorder call runs on a worker thread. A ``JobFollower`` starts a job
(``plugins.official.run``) and reads it (``plugins.official.job``) every
``POLL_MS`` until it ends; ``shutdown`` lets go of it when the page is left or
the window closes (the job goes on in the recorder, and the list shows it
again when the page opens). Only administrators see the cards, and only on a
recorder that has ``plugins.official.list``.
"""

from __future__ import annotations

import logging
from collections.abc import Callable, Mapping
from typing import Any

from PySide6.QtCore import Qt, QThread, Signal
from PySide6.QtGui import QResizeEvent
from PySide6.QtWidgets import (
    QBoxLayout,
    QFrame,
    QHBoxLayout,
    QLabel,
    QProgressBar,
    QPushButton,
    QSizePolicy,
    QVBoxLayout,
    QWidget,
)

from neurowatch.dialogs.confirm import confirm_action
from neurowatch.dialogs.plugin_dialogs import Job, PluginsRpc
from neurowatch.ipc.auth import may
from neurowatch.models.official_plugins import (
    JobProgress,
    OfficialPlugin,
    OfficialPluginCard,
    UpdateCheck,
    card_for,
    error_text,
    needs_attention,
    parse_list,
    rpc_error,
    uninstall_question,
    unknown_method,
)
from neurowatch.theme import set_button_variant, set_label_role, set_status_tone
from neurowatch.utils.threads import Worker, retire

logger = logging.getLogger(__name__)

#: How often a running job is read.
POLL_MS = 500
#: Reads of a job that may fail in a row (the recorder restarting) before
#: the card says so.
READ_ATTEMPTS = 5

#: Each state's chip colour.
_STATE_TONE = {
    "approved": "success",
    "added_pending": "warning",
    "installed": "info",
}


class JobFollower(Worker):
    """Starts ``action`` for ``plugin`` (unless ``job`` names one already
    running), then reads the job until it ends. ``progress`` carries each
    ``JobProgress``; the last one is finished (a refused start, or a job that
    can no longer be read, comes as a ``failed`` one). Nothing is emitted once
    interruption was requested."""

    progress = Signal(object)  # JobProgress

    def __init__(
        self,
        rpc: PluginsRpc,
        plugin: str,
        action: str,
        job: str | None = None,
    ) -> None:
        super().__init__()
        self._rpc = rpc
        self.plugin = plugin
        self.action = action
        self.job = job

    def run(self) -> None:
        job = self.job
        if job is None:
            try:
                answer = self._rpc(
                    "plugins.official.run", {"plugin": self.plugin, "action": self.action}
                )
            except Exception as exc:  # shown on the card, never raised in Qt
                self._emit(JobProgress.refused(self.plugin, self.action, *rpc_error(exc)))
                return
            started = answer.get("job") if isinstance(answer, dict) else None
            if not isinstance(started, str) or not started:
                self._emit(
                    JobProgress.refused(
                        self.plugin, self.action, "", "The recorder did not start it"
                    )
                )
                return
            job = started
            self.job = job
        failures = 0
        while not self.isInterruptionRequested():
            code, message = "", "The recorder's answer could not be read"
            view: JobProgress | None = None
            try:
                view = JobProgress.from_dict(self._rpc("plugins.official.job", {"job": job}))
            except Exception as exc:
                code, message = rpc_error(exc)
            if view is not None:
                failures = 0
                self._emit(view)
                if view.finished:
                    return
            else:
                failures += 1
                if code == "not_found" or failures >= READ_ATTEMPTS:
                    self._emit(JobProgress.refused(self.plugin, self.action, code, message))
                    return
            self._pause()

    def _pause(self) -> None:
        waited = 0
        while waited < POLL_MS and not self.isInterruptionRequested():
            step = min(50, POLL_MS - waited)
            QThread.msleep(step)
            waited += step

    def _emit(self, view: JobProgress) -> None:
        if not self.isInterruptionRequested():
            self.progress.emit(view)


class OfficialPluginView(QFrame):
    """What a plugin's card and its line in the compact row share: the
    labels, the progress bar, the buttons and how a card is shown on them.
    A subclass lays them out (every label starts hidden and unparented, so
    it must add each one to its layout)."""

    def __init__(self, plugin: str, on_action: Callable[[str, str], None]) -> None:
        super().__init__()
        self.plugin = plugin
        self._on_action = on_action
        self.title = QLabel("")
        self.title.setTextFormat(Qt.TextFormat.PlainText)
        set_label_role(self.title, "emphasis")
        self.status = QLabel("")
        self.status.setObjectName("pluginState")
        self.status.setTextFormat(Qt.TextFormat.PlainText)
        self.note = self._label("warning")
        self.outcome = self._label("info")
        self.error = self._label("error")
        self.progress_text = self._label()
        self.progress_bar = QProgressBar()
        self.progress_bar.setTextVisible(False)
        self.progress_bar.hide()
        self._buttons_row = QHBoxLayout()
        self._buttons_row.setSpacing(8)
        #: The buttons, by action key.
        self.buttons: dict[str, QPushButton] = {}
        self._shown: tuple[tuple[str, str, str], ...] = ()

    @staticmethod
    def _label(tone: str | None = None) -> QLabel:
        label = QLabel("")
        label.setWordWrap(True)
        label.setTextFormat(Qt.TextFormat.PlainText)
        if tone is not None:
            set_status_tone(label, tone)
        label.hide()
        return label

    @staticmethod
    def _set(label: QLabel, text: str) -> None:
        if label.text() != text:
            label.setText(text)
        label.setVisible(bool(text))

    def _show_about(self, card: OfficialPluginCard) -> None:
        """What the plugin is and which copy runs (each form its own way)."""
        raise NotImplementedError

    def show_card(self, card: OfficialPluginCard, *, enabled: bool, checking: bool = False) -> None:
        """Show ``card``; its buttons (Cancel aside) only when ``enabled``."""
        self.setAccessibleName(card.title)
        self._set(self.title, card.title)
        self._set(self.status, card.status)
        tone = _STATE_TONE.get(card.state, "muted")
        if self.status.property("tone") != tone:
            set_status_tone(self.status, tone)
        self._show_about(card)
        self._set(self.note, card.note)
        if self.outcome.property("tone") != card.outcome_tone:
            set_status_tone(self.outcome, card.outcome_tone)
        self._set(self.outcome, "" if checking else card.outcome)
        self._set(self.error, "" if checking else card.error)
        self._set(self.progress_text, "Checking for an update…" if checking else card.progress)
        if checking or card.busy:
            if card.percent is None:
                self.progress_bar.setRange(0, 0)  # busy, no amount known
            else:
                self.progress_bar.setRange(0, 100)
                self.progress_bar.setValue(card.percent)
            self.progress_bar.show()
        else:
            self.progress_bar.hide()
        self._show_buttons(card)
        cancelling = any(a.key == "cancel" and a.text != "Cancel" for a in card.actions)
        for key, button in self.buttons.items():
            if key == "cancel":
                button.setEnabled(not cancelling)
            else:
                button.setEnabled(enabled and not checking)

    def _show_buttons(self, card: OfficialPluginCard) -> None:
        wanted = tuple((a.key, a.text, a.variant) for a in card.actions)
        if wanted == self._shown:
            return
        for button in self.buttons.values():
            self._buttons_row.removeWidget(button)
            button.hide()
            button.deleteLater()
            button.setParent(None)
        self.buttons = {}
        for index, (key, text, variant) in enumerate(wanted):
            button = QPushButton(text)
            set_button_variant(button, variant)
            button.clicked.connect(lambda _checked=False, k=key: self._on_action(self.plugin, k))
            # In order; a card's stretch stays last (its buttons left-aligned).
            self._buttons_row.insertWidget(index, button)
            self.buttons[key] = button
        self._shown = wanted


class PluginCard(OfficialPluginView):
    """One plugin's card: its name and state, what it is, what happened, the
    running job and its buttons."""

    def __init__(self, plugin: str, on_action: Callable[[str, str], None]) -> None:
        super().__init__(plugin, on_action)
        self.setObjectName("pluginCallout")
        self.setProperty("tone", "muted")
        body = QVBoxLayout(self)
        body.setContentsMargins(14, 12, 14, 12)
        body.setSpacing(6)
        header = QHBoxLayout()
        header.setSpacing(8)
        header.addWidget(self.title, 1)
        header.addWidget(self.status, 0, Qt.AlignmentFlag.AlignTop)
        body.addLayout(header)
        self.detail = self._label()
        set_label_role(self.detail, "hint")
        for label in (self.detail, self.note, self.outcome, self.error, self.progress_text):
            body.addWidget(label)
        body.addWidget(self.progress_bar)
        body.addStretch(1)
        self._buttons_row.addStretch(1)
        body.addLayout(self._buttons_row)

    def _show_about(self, card: OfficialPluginCard) -> None:
        self._set(self.detail, card.detail)


class _ElidedLabel(QLabel):
    """One line that gives up width first: its text ends in "…" when the row
    is narrow (``full_text`` is the whole of it)."""

    def __init__(self) -> None:
        super().__init__("")
        self.setTextFormat(Qt.TextFormat.PlainText)
        self.setSizePolicy(QSizePolicy.Policy.Ignored, QSizePolicy.Policy.Preferred)
        self._full = ""

    def full_text(self) -> str:
        return self._full

    def set_full_text(self, text: str) -> None:
        # Never hidden: empty, it still takes the line's spare width, so the
        # buttons stay at the right end.
        if text != self._full:
            self._full = text
            self._elide()

    def resizeEvent(self, event: QResizeEvent) -> None:
        super().resizeEvent(event)
        self._elide()

    def _elide(self) -> None:
        shown = self.fontMetrics().elidedText(
            self._full, Qt.TextElideMode.ElideRight, max(0, self.width())
        )
        if shown != self.text():
            self.setText(shown)


class CompactPluginLine(OfficialPluginView):
    """One plugin in the compact row: its name, state, version and buttons on
    one line; below it, only while there is one, what happened, a warning or
    the running job in words. What the plugin is shows as the line's tooltip."""

    #: The progress bar's width beside the buttons while a job runs.
    BAR_WIDTH = 120

    def __init__(self, plugin: str, on_action: Callable[[str, str], None]) -> None:
        super().__init__(plugin, on_action)
        self.setObjectName("officialPluginLine")
        body = QVBoxLayout(self)
        body.setContentsMargins(0, 0, 0, 0)
        body.setSpacing(4)
        line = QHBoxLayout()
        line.setSpacing(8)
        line.addWidget(self.title)
        line.addWidget(self.status, 0, Qt.AlignmentFlag.AlignVCenter)
        self.brief = _ElidedLabel()
        set_label_role(self.brief, "hint")
        line.addWidget(self.brief, 1)
        self.progress_bar.setFixedWidth(self.BAR_WIDTH)
        line.addWidget(self.progress_bar, 0, Qt.AlignmentFlag.AlignVCenter)
        line.addLayout(self._buttons_row)
        body.addLayout(line)
        for label in (self.note, self.outcome, self.error, self.progress_text):
            body.addWidget(label)

    def _show_about(self, card: OfficialPluginCard) -> None:
        self.brief.set_full_text(card.brief)
        if self.toolTip() != card.detail:
            self.setToolTip(card.detail)


class OfficialPluginCards(QWidget):
    """NeuroWatch's own plugins, in one of two forms: a card per plugin side
    by side, or (``set_compact``) the compact row, one line per plugin in
    one frame. Both forms show the same cards (``card_for``) with the same
    buttons, and are kept up to date together, so switching never makes or
    deletes a widget (a button may be on the stack, as while Uninstall asks).

    ``available`` is false (and the page shows no cards) for a user who is not
    an administrator, on a recorder without ``plugins.official.list``, and
    until the list was read. ``wants_attention`` tells whether a card asks for
    something (``needs_attention``) or a job is followed."""

    #: A job ended: the recorder's plugins may have changed.
    job_finished = Signal()
    #: ``available`` or ``wants_attention`` may have changed.
    attention_changed = Signal()

    def __init__(
        self, rpc: PluginsRpc, parent: QWidget | None = None, *, compact: bool = False
    ) -> None:
        super().__init__(parent)
        self.setObjectName("officialPlugins")
        self._rpc = rpc
        self._plugins: list[OfficialPlugin] = []
        self._available = False
        self._list_job: Job | None = None
        self._list_again = False
        self._follower: JobFollower | None = None
        #: Each plugin's job as this page last read it: fresher than the
        #: list's while followed; a refused start has no job id.
        self._jobs: dict[str, JobProgress] = {}
        self._checks: dict[str, UpdateCheck] = {}
        self._check_errors: dict[str, str] = {}
        self._check_job: Job | None = None
        self._checking: str | None = None
        self._cancel_job: Job | None = None
        self._cancelling: set[str] = set()
        self._compact = compact
        #: Each form's widgets, by plugin id.
        self._full: dict[str, PluginCard] = {}
        self._lines: dict[str, CompactPluginLine] = {}
        outer = QVBoxLayout(self)
        outer.setContentsMargins(0, 0, 0, 0)
        outer.setSpacing(0)
        # The cards, side by side.
        self._full_box = QWidget()
        self._row = QHBoxLayout(self._full_box)
        self._row.setContentsMargins(0, 0, 0, 0)
        self._row.setSpacing(12)
        outer.addWidget(self._full_box)
        # The compact row: one frame, a line per plugin.
        self.compact_box = QFrame()
        self.compact_box.setObjectName("pluginCallout")
        self.compact_box.setProperty("tone", "muted")
        self.compact_box.setAccessibleName("NeuroWatch's own plugins")
        self._line_list = QVBoxLayout(self.compact_box)
        self._line_list.setContentsMargins(12, 8, 12, 8)
        self._line_list.setSpacing(6)
        outer.addWidget(self.compact_box)
        self._full_box.setVisible(not compact)
        self.compact_box.setVisible(compact)

    # ------------------------------------------------------------------
    # What the page asks
    # ------------------------------------------------------------------

    @property
    def available(self) -> bool:
        return self._available

    @property
    def compact(self) -> bool:
        return self._compact

    @property
    def cards(self) -> Mapping[str, OfficialPluginView]:
        """The shown form's widgets, by plugin id: the cards, or the compact
        row's lines."""
        if self._compact:
            return self._lines
        return self._full

    def set_compact(self, compact: bool) -> None:
        """Show the compact row (else the cards). Both are current: nothing
        is made, deleted or read again."""
        if compact == self._compact:
            return
        self._compact = compact
        self._full_box.setVisible(not compact)
        self.compact_box.setVisible(compact)

    def current(self) -> list[OfficialPluginCard]:
        """Each plugin's card, in the recorder's order."""
        return [self._card(plugin) for plugin in self._plugins]

    def wants_attention(self) -> bool:
        return self._available and (needs_attention(self.current()) or self._follower is not None)

    def busy(self) -> bool:
        """A job runs (from this page or another client) or was asked for."""
        if self._follower is not None:
            return True
        return any(card.busy for card in self.current())

    def refresh(self) -> None:
        """Read the official plugins again (off the UI thread)."""
        if not may("admin"):
            self._set_available(False)
            return
        if self._list_job is not None:
            self._list_again = True
            return
        worker = Job(self._rpc, lambda rpc: rpc("plugins.official.list", {}))
        worker.done.connect(self._on_list)
        worker.finished.connect(worker.deleteLater)
        self._list_job = worker
        worker.start()

    def shutdown(self) -> None:
        """The page is left or the window closes: let go of every worker
        (nothing it reports reaches this widget any more). A running job goes
        on in the recorder; ``refresh`` shows it again."""
        follower = self._follower
        if follower is not None:
            follower.requestInterruption()
            try:
                follower.progress.disconnect()
            except (RuntimeError, TypeError):
                pass
            retire(follower)
        for worker in (self._list_job, self._check_job, self._cancel_job):
            if worker is None:
                continue
            worker.requestInterruption()
            try:
                worker.done.disconnect()
            except (RuntimeError, TypeError):
                pass
            retire(worker)
        self._follower = None
        self._list_job = self._check_job = self._cancel_job = None
        self._list_again = False
        self._checking = None
        self._cancelling.clear()
        # A followed job is read from the list again next time.
        self._jobs = {plugin: job for plugin, job in self._jobs.items() if job.finished}

    # ------------------------------------------------------------------
    # The list
    # ------------------------------------------------------------------

    def _on_list(self, result: object) -> None:
        self._list_job = None
        if isinstance(result, Exception):
            if unknown_method(result) or not self._plugins:
                # An older recorder, a user who may not, or no recorder: no cards.
                logger.debug("No official plugins from this recorder: %s", result)
                self._set_available(False)
            else:
                logger.warning("Official plugins could not be read: %s", result)
        else:
            self._plugins = parse_list(result)
            for plugin in self._plugins:
                self._merge(plugin)
            if self._follower is None:
                self._follow_running()
            self._available = bool(self._plugins)
            self._render()
        if self._list_again:
            self._list_again = False
            self.refresh()

    def _merge(self, plugin: OfficialPlugin) -> None:
        """Forget this page's view of a job once the list knows better."""
        mine, theirs = self._jobs.get(plugin.id), plugin.job
        if mine is None or theirs is None:
            return
        follower = self._follower
        if mine.running and follower is not None and follower.plugin == plugin.id:
            return
        if mine.job:
            if theirs.job != mine.job or theirs.finished:
                del self._jobs[plugin.id]
        elif theirs.running:
            del self._jobs[plugin.id]

    def _follow_running(self) -> None:
        """A job the list reports running (started before the page opened, or
        by another client) is followed here too."""
        for plugin in self._plugins:
            job = plugin.job
            if job is None or not job.running or not job.job:
                continue
            seen = self._jobs.get(plugin.id)
            if seen is not None and seen.job == job.job and seen.finished:
                continue  # it just ended here; the list was read before
            self._follow(plugin.id, job.action, job.job)
            return

    def _set_available(self, available: bool) -> None:
        if not available:
            self._plugins = []
            self._drop_missing()
        self._available = available
        self.attention_changed.emit()

    def _drop_missing(self) -> None:
        """Delete each form's widget of a plugin no longer listed."""
        listed = {plugin.id for plugin in self._plugins}
        forms: tuple[tuple[dict[str, Any], QBoxLayout], ...] = (
            (self._full, self._row),
            (self._lines, self._line_list),
        )
        for widgets, layout in forms:
            for ident in [i for i in widgets if i not in listed]:
                widget = widgets.pop(ident)
                layout.removeWidget(widget)
                widget.hide()
                widget.deleteLater()
                widget.setParent(None)

    # ------------------------------------------------------------------
    # The cards
    # ------------------------------------------------------------------

    def _plugin(self, plugin_id: str) -> OfficialPlugin | None:
        return next((p for p in self._plugins if p.id == plugin_id), None)

    def _card(self, plugin: OfficialPlugin) -> OfficialPluginCard:
        return card_for(
            plugin,
            job=self._jobs.get(plugin.id),
            check=self._checks.get(plugin.id),
            check_error=self._check_errors.get(plugin.id, ""),
            cancelling=plugin.id in self._cancelling,
        )

    def _render(self) -> None:
        self._drop_missing()
        # One job at a time per recorder: every button waits while one runs.
        enabled = not self.busy() and self._checking is None
        for index, plugin in enumerate(self._plugins):
            card = self._card(plugin)
            checking = self._checking == plugin.id
            full = self._full.get(plugin.id)
            if full is None:
                full = PluginCard(plugin.id, self._on_action)
                self._row.insertWidget(index, full, 1)
                self._full[plugin.id] = full
            full.show_card(card, enabled=enabled, checking=checking)
            line = self._lines.get(plugin.id)
            if line is None:
                line = CompactPluginLine(plugin.id, self._on_action)
                self._line_list.insertWidget(index, line)
                self._lines[plugin.id] = line
            line.show_card(card, enabled=enabled, checking=checking)
        self.attention_changed.emit()

    # ------------------------------------------------------------------
    # Actions
    # ------------------------------------------------------------------

    def _on_action(self, plugin_id: str, key: str) -> None:
        plugin = self._plugin(plugin_id)
        if plugin is None:
            return
        if key == "cancel":
            self._cancel(plugin)
        elif key == "check_update":
            self._check(plugin)
        elif key == "uninstall":
            if self.busy() or self._checking is not None:
                return
            title, text = uninstall_question(plugin)
            if confirm_action(self, title, text, confirm_text="Uninstall", destructive=True):
                self._start(plugin, key)
        else:
            self._start(plugin, key)

    def _start(self, plugin: OfficialPlugin, action: str) -> None:
        if self.busy() or self._checking is not None:
            return
        self._checks.pop(plugin.id, None)
        self._check_errors.pop(plugin.id, None)
        self._cancelling.discard(plugin.id)
        self._jobs[plugin.id] = JobProgress.starting(plugin.id, action)
        self._follow(plugin.id, action, None)
        self._render()

    def _follow(self, plugin: str, action: str, job: str | None) -> None:
        worker = JobFollower(self._rpc, plugin, action, job)
        worker.progress.connect(self._on_progress)
        worker.finished.connect(worker.deleteLater)
        self._follower = worker
        worker.start()

    def _on_progress(self, view: object) -> None:
        follower = self._follower
        if follower is None or not isinstance(view, JobProgress):
            return
        self._jobs[follower.plugin] = view
        if not view.finished:
            self._render()
            return
        self._follower = None
        self._cancelling.discard(follower.plugin)
        self._render()
        self.job_finished.emit()
        self.refresh()

    def _cancel(self, plugin: OfficialPlugin) -> None:
        job = self._jobs.get(plugin.id) or plugin.job
        if job is None or not job.job:
            follower = self._follower
            ident = follower.job if follower is not None and follower.plugin == plugin.id else None
        else:
            ident = job.job if job.running else None
        if not ident or self._cancel_job is not None:
            return
        self._cancelling.add(plugin.id)
        worker = Job(self._rpc, lambda rpc: rpc("plugins.official.cancel", {"job": ident}))
        worker.done.connect(self._on_cancel_asked)
        worker.finished.connect(worker.deleteLater)
        self._cancel_job = worker
        worker.start()
        self._render()

    def _on_cancel_asked(self, result: object) -> None:
        self._cancel_job = None
        if isinstance(result, Exception):
            # The job goes on; Cancel can be chosen again.
            logger.warning("Cancel was refused: %s", result)
            self._cancelling.clear()
            self._render()

    def _check(self, plugin: OfficialPlugin) -> None:
        if self.busy() or self._checking is not None:
            return
        self._checking = plugin.id
        self._checks.pop(plugin.id, None)
        self._check_errors.pop(plugin.id, None)
        ident = plugin.id
        worker = Job(self._rpc, lambda rpc: rpc("plugins.official.check_update", {"plugin": ident}))
        worker.done.connect(self._on_checked)
        worker.finished.connect(worker.deleteLater)
        self._check_job = worker
        worker.start()
        self._render()

    def _on_checked(self, result: object) -> None:
        plugin, self._checking, self._check_job = self._checking, None, None
        if plugin is None:
            return
        if isinstance(result, Exception):
            self._check_errors[plugin] = error_text(*rpc_error(result))
        else:
            checked = UpdateCheck.from_dict(result)
            if checked is None:
                self._check_errors[plugin] = "The recorder's answer could not be read."
            else:
                self._checks[plugin] = checked
        self._render()
        # The recorder now lists the latest release too.
        self.refresh()
