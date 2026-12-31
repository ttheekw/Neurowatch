"""Settings → Disk Space: what NeuroWatch keeps on this computer, largest
first, and deleting the older part of everything but recordings.

The recorder measures in the background and answers with what it last found,
so opening the page costs it nothing. Every call runs on a worker thread, one
at a time, and only while the page is shown.
"""

from __future__ import annotations

import logging
from collections.abc import Callable
from functools import partial
from typing import Any

from PySide6.QtCore import Qt, QTimer, Signal
from PySide6.QtGui import QHideEvent, QShowEvent
from PySide6.QtWidgets import (
    QCheckBox,
    QGridLayout,
    QHBoxLayout,
    QLabel,
    QProgressBar,
    QPushButton,
    QSpinBox,
    QVBoxLayout,
    QWidget,
)

from neurowatch.dialogs.confirm import confirm_action
from neurowatch.ipc.sync_client import SyncIpcClient
from neurowatch.models.archive import format_size
from neurowatch.models.disk_use import (
    EVERYTHING,
    MAX_MONTHS,
    UNTICKED,
    DiskItem,
    DiskUse,
    age_text,
    measured_text,
)
from neurowatch.theme import set_button_variant, set_label_role, set_status_tone
from neurowatch.utils import recorder_time
from neurowatch.utils.threads import Worker
from neurowatch.widgets.form_parts import Segmented, settings_card

logger = logging.getLogger(__name__)

DiskRpc = Callable[[str, dict[str, Any]], Any]

#: Asked again this soon while the recorder measures or deletes, else rarely.
BUSY_MS = 1_000
IDLE_MS = 60_000
_TIMEOUT_S = 10.0
_CUSTOM = -1
AGES: tuple[tuple[str, int], ...] = (
    ("1 month", 1),
    ("3 months", 3),
    ("6 months", 6),
    ("1 year", 12),
    ("Everything", EVERYTHING),
    ("Custom", _CUSTOM),
)


def client_rpc(endpoint: str | None) -> DiskRpc:
    def call(method: str, params: dict[str, Any]) -> Any:
        return SyncIpcClient(endpoint=endpoint).call(method, params, timeout=_TIMEOUT_S)

    return call


class _DiskWorker(Worker):
    """One ``disk_use.*`` call off the UI thread."""

    done = Signal(str, object)  # method, answer or Exception

    def __init__(self, rpc: DiskRpc, method: str, params: dict[str, Any]) -> None:
        super().__init__()
        self._rpc, self._method, self._params = rpc, method, params

    def run(self) -> None:
        try:
            self.done.emit(self._method, self._rpc(self._method, self._params))
        except Exception as exc:  # shown on the page, never raised in Qt
            self.done.emit(self._method, exc)


class _Row:
    """One kind of data in the list."""

    def __init__(self, grid: QGridLayout, line: int, item: DiskItem) -> None:
        self.key = item.key
        self.box: QCheckBox | None = None
        if item.clearable:
            self.box = QCheckBox()
            self.box.setAccessibleName(f"Delete older {item.name.lower()}")
            self.box.setChecked(item.key not in UNTICKED)
            grid.addWidget(self.box, line, 0)
        names = QVBoxLayout()
        names.setSpacing(1)
        self.name = QLabel(item.name)
        self.hint = QLabel()
        set_label_role(self.hint, "hint")
        names.addWidget(self.name)
        names.addWidget(self.hint)
        grid.addLayout(names, line, 1)
        self.bar = QProgressBar()
        self.bar.setTextVisible(False)
        self.bar.setRange(0, 1000)
        self.bar.setAccessibleName(f"{item.name}: share of the space")
        self.bar.setVisible(item.key != "recordings")
        grid.addWidget(self.bar, line, 2)
        self.size = QLabel()
        self.size.setAlignment(Qt.AlignmentFlag.AlignRight | Qt.AlignmentFlag.AlignVCenter)
        grid.addWidget(self.size, line, 3)

    def show(self, item: DiskItem, largest: int) -> None:
        self.hint.setText(item.hint)
        self.size.setText("Not measured yet" if item.size is None else format_size(item.size))
        share = (item.size or 0) * 1000 // largest if largest else 0
        # A sliver for what is there but small.
        self.bar.setValue(max(share, 8) if item.size else 0)


class DiskUsePanel(QWidget):
    """The list of sizes, and "Free up space"."""

    def __init__(
        self,
        parent: QWidget | None = None,
        *,
        endpoint: str | None = None,
        rpc: DiskRpc | None = None,
    ) -> None:
        super().__init__(parent)
        self._rpc = rpc or client_rpc(endpoint)
        self._use = DiskUse()
        self._loaded = False
        self._worker: _DiskWorker | None = None
        #: Asked while a call was running: sent when it ends.
        self._next: tuple[str, dict[str, Any]] | None = None
        #: The removal started from this page: only its end is announced.
        self._started = False
        self._rows: dict[str, _Row] = {}
        self._timer = QTimer(self)
        self._timer.setSingleShot(True)
        self._timer.timeout.connect(lambda: self._ask("disk_use.get"))

        layout = QVBoxLayout(self)
        layout.setContentsMargins(0, 0, 0, 0)
        layout.setSpacing(14)

        card, body, heading = settings_card(
            "Used by NeuroWatch", "What NeuroWatch keeps on this computer, largest first."
        )
        self.total_label = QLabel()
        self.total_label.setObjectName("cardTitle")
        heading.addWidget(self.total_label)
        self.refresh_button = QPushButton("Measure Again")
        set_button_variant(self.refresh_button, "secondary")
        self.refresh_button.clicked.connect(lambda: self._ask("disk_use.get", {"refresh": True}))
        heading.addWidget(self.refresh_button)
        self._list = QWidget()
        self._grid = QGridLayout(self._list)
        self._grid.setContentsMargins(0, 0, 0, 0)
        self._grid.setHorizontalSpacing(14)
        self._grid.setVerticalSpacing(10)
        self._grid.setColumnMinimumWidth(0, 22)
        self._grid.setColumnMinimumWidth(3, 90)
        self._grid.setColumnStretch(1, 3)
        self._grid.setColumnStretch(2, 2)
        body.addWidget(self._list)
        self.measured_label = QLabel("Measuring…")
        set_label_role(self.measured_label, "hint")
        body.addWidget(self.measured_label)
        layout.addWidget(card)

        card, body, _ = settings_card(
            "Free up space",
            "Deletes the older part of what is ticked above. Recordings are never deleted here,"
            " and neither are bookmarks that keep their footage or anything from the last 24"
            " hours.",
        )
        body.addWidget(QLabel("Delete items older than"))
        self.age = Segmented(AGES)
        self.age.setAccessibleName("Delete items older than")
        body.addWidget(self.age)
        self._custom = QWidget()
        custom = QHBoxLayout(self._custom)
        custom.setContentsMargins(0, 0, 0, 0)
        custom.setSpacing(8)
        self.years = QSpinBox()
        self.years.setRange(0, MAX_MONTHS // 12)
        self.years.setValue(1)
        self.years.setAccessibleName("Years")
        self.months = QSpinBox()
        self.months.setRange(0, 11)
        self.months.setValue(2)
        self.months.setAccessibleName("Months")
        for spin, unit in ((self.years, "years"), (self.months, "months")):
            custom.addWidget(spin)
            custom.addWidget(QLabel(unit))
        custom.addStretch(1)
        self._custom.setVisible(False)
        body.addWidget(self._custom)

        actions = QHBoxLayout()
        self.summary_label = QLabel()
        self.summary_label.setWordWrap(True)
        actions.addWidget(self.summary_label, 1)
        self.delete_button = QPushButton("Delete…")
        set_button_variant(self.delete_button, "danger")
        self.delete_button.clicked.connect(self._on_delete)
        actions.addWidget(self.delete_button)
        self.stop_button = QPushButton("Stop")
        set_button_variant(self.stop_button, "secondary")
        self.stop_button.clicked.connect(self._on_stop)
        self.stop_button.setVisible(False)
        actions.addWidget(self.stop_button)
        body.addLayout(actions)
        self.progress = QProgressBar()
        self.progress.setTextVisible(False)
        self.progress.setAccessibleName("Deleting")
        self.progress.setVisible(False)
        body.addWidget(self.progress)
        self.result_label = QLabel()
        self.result_label.setWordWrap(True)
        self.result_label.setVisible(False)
        body.addWidget(self.result_label)
        layout.addWidget(card)

        self.age.changed.connect(self._update_choice)
        self.years.valueChanged.connect(self._update_choice)
        self.months.valueChanged.connect(self._update_choice)
        self._update_choice()

    # -- what is chosen -------------------------------------------------------

    def chosen_months(self) -> int | None:
        """The age chosen; ``None`` for a custom one of nothing."""
        value = self.age.value()
        if value != _CUSTOM:
            return value if isinstance(value, int) else None
        months = self.years.value() * 12 + self.months.value()
        return months if 1 <= months <= MAX_MONTHS else None

    def chosen_items(self) -> list[str]:
        return [k for k, row in self._rows.items() if row.box is not None and row.box.isChecked()]

    def _on_ticked(self, key: str, on: bool) -> None:
        """An event's picture is deleted with it: events tick the pictures,
        and pictures that stay keep their events."""
        other = self._rows.get(
            {("events", True): "pictures", ("pictures", False): "events"}.get((key, on), "")
        )
        if other is not None and other.box is not None:
            other.box.setChecked(on)
        self._update_choice()

    def _update_choice(self, *_args: object) -> None:
        self._custom.setVisible(self.age.value() == _CUSTOM)
        running = self._use.job is not None and self._use.job.running
        months, items = self.chosen_months(), self.chosen_items()
        found = [] if months is None else self._use.chosen(items, months)
        if running:
            text = "Deleting… You can close this window; it goes on."
        elif not self._loaded:
            text = ""
        elif not items:
            text = "Tick what to delete in the list above."
        elif months is None:
            text = f"Choose an age of 1 month to {MAX_MONTHS // 12} years."
        elif not found:
            text = "There is nothing that old."
        else:
            text = f"Frees about {format_size(sum(size for _, size, _ in found))}."
        self.summary_label.setText(text)
        self.delete_button.setEnabled(bool(found) and not running)
        self.delete_button.setVisible(not running)
        self.stop_button.setVisible(running)

    # -- showing the recorder's answer ----------------------------------------

    def _show_use(self, use: DiskUse) -> None:
        self._use = use
        order = [item.key for item in use.items]
        if order != list(self._rows):
            self._build_rows(use)
        for item in use.items:
            self._rows[item.key].show(item, use.largest)
        self.total_label.setText(format_size(use.total) if use.items else "")
        measured = measured_text(use.measured_at_ms, recorder_time.now_ms())
        self.measured_label.setText("Measuring…" if use.measuring else measured)
        self.refresh_button.setEnabled(not use.measuring)
        job = use.job
        running = job is not None and job.running
        self.progress.setVisible(running)
        if job is not None and job.running:
            # Unknown yet how much there is: a moving bar.
            self.progress.setRange(0, 100 if job.expected else 0)
            self.progress.setValue(job.percent)
            self.stop_button.setEnabled(not job.cancelled)
            self.result_label.setVisible(False)
        elif job is not None and self._started:
            self._started = False
            self._say(job.summary, "warning" if job.error or job.failed else "success")
        self._update_choice()

    def _build_rows(self, use: DiskUse) -> None:
        """The rows in a new order; what was ticked stays so."""
        ticked = {k: row.box.isChecked() for k, row in self._rows.items() if row.box is not None}
        self._rows = {}
        while (old := self._grid.takeAt(0)) is not None:
            _discard(old)
        for line, item in enumerate(use.items):
            row = _Row(self._grid, line, item)
            if row.box is not None:
                row.box.setChecked(ticked.get(item.key, row.box.isChecked()))
                row.box.toggled.connect(partial(self._on_ticked, item.key))
            self._rows[item.key] = row

    def _say(self, text: str, tone: str) -> None:
        self.result_label.setText(text)
        set_status_tone(self.result_label, tone)
        self.result_label.setVisible(bool(text))

    # -- actions --------------------------------------------------------------

    def _on_delete(self) -> None:
        months, items = self.chosen_months(), self.chosen_items()
        if months is None or not items:
            return
        found = self._use.chosen(items, months)
        lines = "\n".join(f"•  {item.name}: about {format_size(size)}" for item, size, _ in found)
        what = "everything" if months == EVERYTHING else f"what is older than {age_text(months)}"
        if not confirm_action(
            self,
            "Free up disk space",
            f"Delete {what} from:\n\n{lines}",
            confirm_text="Delete",
            destructive=True,
            informative_text="This cannot be undone. Recordings, bookmarks that keep"
            " their footage and the last 24 hours stay."
            + (
                " Room from the event list is used again for new events; its file itself can"
                " only get smaller when the recorder restarts."
                if "events" in items
                else ""
            ),
        ):
            return
        self.delete_button.setEnabled(False)
        self._ask("disk_use.clear", {"items": items, "older_than_months": months})

    def _on_stop(self) -> None:
        self.stop_button.setEnabled(False)
        self._ask("disk_use.cancel")

    # -- asking the recorder --------------------------------------------------

    def showEvent(self, event: QShowEvent) -> None:
        super().showEvent(event)
        self._ask("disk_use.get")

    def hideEvent(self, event: QHideEvent) -> None:
        super().hideEvent(event)
        self._timer.stop()

    def _ask(self, method: str, params: dict[str, Any] | None = None) -> None:
        if self._worker is not None:
            if method != "disk_use.get" or params or self._next is None:
                self._next = (method, params or {})
            return
        self._timer.stop()
        worker = _DiskWorker(self._rpc, method, params or {})
        worker.done.connect(self._on_answer)
        self._worker = worker
        worker.start()

    def _on_answer(self, method: str, answer: object) -> None:
        self._worker = None
        if isinstance(answer, Exception):
            logger.warning("%s failed: %s", method, answer)
            self._say(
                "Disk space could not be read from the recorder."
                if method == "disk_use.get"
                else str(answer),
                "error",
            )
            if not self._loaded:
                self.measured_label.setText("")
            self._update_choice()
        else:
            if not self._loaded:
                self._say("", "muted")
            self._loaded = True
            if method == "disk_use.clear":
                self._started = True  # only this removal is told about when it ends
            self._show_use(DiskUse.from_json(answer))
        following, self._next = self._next, None
        if following is not None:
            self._ask(*following)
        elif self.isVisible():
            busy = self._use.measuring or (self._use.job is not None and self._use.job.running)
            self._timer.start(BUSY_MS if busy else IDLE_MS)


def _discard(item: Any) -> None:
    """Remove a layout item with everything in it."""
    widget = item.widget()
    if widget is not None:
        widget.hide()
        widget.deleteLater()
        return
    inner = item.layout()
    while inner is not None and (child := inner.takeAt(0)) is not None:
        _discard(child)
