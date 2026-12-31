"""Camera security check section of the Diagnostics view.

Shows each camera's security check (``camera.security.report_all``): an
overall status, every check's finding with its severity, plain-language fix
steps and the camera's firmware version, plus a Check Again button
(``camera.security.refresh``).

Threading and failure model:
- Every recorder call runs on a ``_SecurityWorker`` thread; the GUI thread
  never waits on the socket, and only one call runs at a time.
- An answer the recorder refuses (an older recorder without the methods, or a
  user who is not an admin) hides the section; an unreachable recorder keeps
  the last results with a short note. No dialog ever opens.
- Camera names and every text from the recorder are shown as plain text.
"""

from __future__ import annotations

import logging
from collections.abc import Callable
from typing import Any

from PySide6.QtCore import Qt, QTimer, Signal
from PySide6.QtGui import QShowEvent
from PySide6.QtWidgets import (
    QFrame,
    QHBoxLayout,
    QLabel,
    QPushButton,
    QSizePolicy,
    QVBoxLayout,
    QWidget,
)

from neurowatch.ipc.sync_client import IpcError
from neurowatch.models.security_check import (
    SEVERITY_COLORS,
    SEVERITY_LABELS,
    UNAVAILABLE_TEXT,
    SecurityFinding,
    SecurityReport,
    any_refreshing,
    checked_text,
    parse_report_all,
    severity_rank,
    summary_severity,
    summary_text,
)
from neurowatch.theme import set_label_role
from neurowatch.utils.threads import Worker, retire
from neurowatch.widgets.camera_diagnostics import themed
from neurowatch.widgets.pager import Pager

logger = logging.getLogger(__name__)

REPORT_ALL = "camera.security.report_all"
REFRESH = "camera.security.refresh"
#: While a re-check runs, the reports are asked for again this often…
POLL_INTERVAL_MS = 2000
#: …at most this many times.
MAX_POLLS = 10
#: Cameras needing attention opened by themselves; the others show their status
#: and open with a click.
_OPEN_AT_FIRST = 5
#: Cameras shown at a time, as in the list of cameras above it.
PAGE_SIZE = 24


class _SecurityWorker(Worker):
    """Runs one recorder call and emits its result (or the exception)."""

    done = Signal(object)

    def __init__(
        self, factory: Callable[[], Any], method: str, params: dict[str, Any] | None = None
    ) -> None:
        super().__init__()
        self._factory = factory
        self.method = method
        self.params = dict(params or {})

    def run(self) -> None:
        try:
            client = self._factory()
            result = client.call(self.method, self.params)
        except Exception as error:  # every failure is handled the same way on the GUI thread
            self.done.emit(error)
            return
        self.done.emit(result)


def _plain(text: str, role: str = "", wrap: bool = True) -> QLabel:
    label = QLabel(text)
    label.setTextFormat(Qt.TextFormat.PlainText)
    label.setWordWrap(wrap)
    if role:
        set_label_role(label, role)
    return label


class _Chip(QLabel):
    """A severity in its colour; painted again only when it changes."""

    def __init__(self, severity: str) -> None:
        super().__init__()
        self.setTextFormat(Qt.TextFormat.PlainText)
        self.setObjectName("securityChip")
        self.setAlignment(Qt.AlignmentFlag.AlignCenter)
        self.setFixedWidth(70)
        self.set_severity(severity)

    def set_severity(self, severity: str) -> None:
        if self.property("severity") == severity:
            return
        color = SEVERITY_COLORS.get(severity, SEVERITY_COLORS["not_applicable"])
        self.setText(SEVERITY_LABELS.get(severity, "N/A"))
        self.setProperty("severity", severity)
        self.setStyleSheet(
            f"color: #ffffff; background: {color}; border-radius: 3px; "
            "font-size: 10px; font-weight: 700; padding: 1px 4px;"
        )


class _CameraCard(QFrame):
    """One camera's report: its name, status and, when open, every finding.

    The findings are built when the card is first opened: a wall of 256
    cameras would otherwise make thousands of labels nobody looks at.
    """

    toggled = Signal(str, bool)

    def __init__(self, name: str, report: SecurityReport, expanded: bool) -> None:
        super().__init__()
        self.camera_id = report.camera_id
        self._report = report
        #: The findings shown in ``details``; ``None`` before the first opening.
        self._shown: tuple[SecurityFinding, ...] | None = None
        self.setObjectName("securityCard")
        layout = QVBoxLayout(self)
        layout.setContentsMargins(0, 4, 0, 4)
        layout.setSpacing(4)

        header = QHBoxLayout()
        header.setSpacing(8)
        self.chip = _Chip(report.overall)
        header.addWidget(self.chip)
        self.name_label = _plain(name, "emphasis")
        header.addWidget(self.name_label, stretch=1)
        self.firmware_label = _plain(report.firmware.text(), "hint")
        header.addWidget(self.firmware_label)
        self.toggle = QPushButton()
        self.toggle.setFlat(True)
        self.toggle.setCursor(Qt.CursorShape.PointingHandCursor)
        self.toggle.clicked.connect(self._on_toggle)
        header.addWidget(self.toggle)
        layout.addLayout(header)

        self.details = QWidget()
        self._details_layout = QVBoxLayout(self.details)
        self._details_layout.setContentsMargins(0, 4, 0, 0)
        self._details_layout.setSpacing(6)
        layout.addWidget(self.details)
        self.set_expanded(expanded)

    def show_report(self, name: str, report: SecurityReport) -> None:
        """Show a newer report; labels that say the same are left alone."""
        self._report = report
        self.chip.set_severity(report.overall)
        for label, text in (
            (self.name_label, name),
            (self.firmware_label, report.firmware.text()),
        ):
            if label.text() != text:
                label.setText(text)
        self._name_toggle()
        if self.expanded:
            self._show_findings()

    def _show_findings(self) -> None:
        if self._shown == self._report.findings:
            return
        self._shown = self._report.findings
        while (item := self._details_layout.takeAt(0)) is not None:
            if (row := item.widget()) is not None:
                row.setParent(None)
                row.deleteLater()
        for finding in self._shown:
            self._details_layout.addWidget(self._finding_row(finding))

    @staticmethod
    def _finding_row(finding: SecurityFinding) -> QWidget:
        row = QWidget()
        row.setObjectName(f"finding_{finding.check}")
        row_layout = QHBoxLayout(row)
        row_layout.setContentsMargins(0, 0, 0, 0)
        row_layout.setSpacing(8)
        row_layout.addWidget(_Chip(finding.severity), 0, Qt.AlignmentFlag.AlignTop)
        text = QVBoxLayout()
        text.setSpacing(2)
        text.addWidget(_plain(finding.title, "emphasis"))
        text.addWidget(_plain(finding.summary, "hint"))
        if finding.fix_steps and finding.severity != "ok":
            steps = "\n".join(f"{i}. {step}" for i, step in enumerate(finding.fix_steps, start=1))
            step_label = _plain(steps)
            step_label.setObjectName("fixSteps")
            text.addWidget(step_label)
        row_layout.addLayout(text, stretch=1)
        return row

    def set_expanded(self, expanded: bool) -> None:
        if expanded:
            self._show_findings()
        self.details.setVisible(expanded)
        self.toggle.setText("Hide Details" if expanded else "Details")
        self._name_toggle()

    def _name_toggle(self) -> None:
        self.toggle.setAccessibleName(
            f"{'Hide' if self.expanded else 'Show'} security details for {self.name_label.text()}"
        )

    @property
    def expanded(self) -> bool:
        return not self.details.isHidden()

    def _on_toggle(self) -> None:
        self.set_expanded(not self.expanded)
        self.toggled.emit(self.camera_id, self.expanded)


class CameraSecuritySection(QFrame):
    """The "Camera security" section: a summary, one card per camera, Re-check."""

    #: Emitted on the GUI thread after each recorder reply was handled.
    reports_rendered = Signal()

    def __init__(self, client_factory: Callable[[], Any], parent: QWidget | None = None) -> None:
        super().__init__(parent)
        self._factory = client_factory
        self._worker: _SecurityWorker | None = None
        self._reports: dict[str, SecurityReport] = {}
        self._names: dict[str, str] = {}
        self._expanded: dict[str, bool] = {}
        self._polls_left = 0
        self._unavailable = False
        self._cards: list[_CameraCard] = []
        self._page = 0
        self._shown_severity = ""
        self._stale = False

        self.setObjectName("settingsCard")
        self.setSizePolicy(QSizePolicy.Policy.Expanding, QSizePolicy.Policy.Preferred)
        layout = QVBoxLayout(self)
        layout.setContentsMargins(16, 14, 16, 16)
        layout.setSpacing(8)

        heading = QLabel("Camera security")
        heading.setObjectName("cardTitle")
        layout.addWidget(heading)

        top = QHBoxLayout()
        top.setSpacing(10)
        self._summary_label = _plain("Checking cameras…", wrap=False)
        self._summary_label.setObjectName("securitySummary")
        self._set_summary_color("not_applicable")
        top.addWidget(self._summary_label)
        self._checked_label = _plain("", "hint", wrap=False)
        top.addWidget(self._checked_label)
        top.addStretch(1)
        self._recheck_button = QPushButton("Check Again")
        self._recheck_button.setObjectName("securityRecheck")
        self._recheck_button.setToolTip(
            "Check again now. Nothing is sent to cameras to test their passwords."
        )
        self._recheck_button.clicked.connect(self.recheck)
        top.addWidget(self._recheck_button)
        layout.addLayout(top)

        self._hint_label = _plain("")
        self._hint_label.setStyleSheet(f"color: {themed('#fbbf24')};")
        self._hint_label.setObjectName("securityHint")
        self._hint_label.setVisible(False)
        layout.addWidget(self._hint_label)

        self._cards_box = QWidget()
        self._cards_layout = QVBoxLayout(self._cards_box)
        self._cards_layout.setContentsMargins(0, 0, 0, 0)
        self._cards_layout.setSpacing(6)
        layout.addWidget(self._cards_box)
        self.pager = Pager()
        self.pager.turned.connect(self._turn_page)
        layout.addWidget(self.pager)

        note = _plain(
            "Passwords are compared with a list of well-known defaults on this computer; "
            "nothing is sent to the cameras to test them.",
            "hint",
        )
        layout.addWidget(note)

        self._poll_timer = QTimer(self)
        self._poll_timer.setSingleShot(True)
        self._poll_timer.timeout.connect(self.load)

    # ------------------------------------------------------------------
    # Public API
    # ------------------------------------------------------------------

    def load(self) -> None:
        """Ask for every camera's report in the background; returns at once."""
        self._start(REPORT_ALL)

    def recheck(self) -> None:
        """Start a re-check on the recorder, then follow it until it ends."""
        if self._start(REFRESH):
            self._recheck_button.setEnabled(False)

    def stop(self) -> None:
        """Stop following a re-check (the view is no longer shown)."""
        self._poll_timer.stop()
        self._polls_left = 0

    def shutdown(self) -> None:
        """Let go of a running call: its late answer is dropped."""
        self.stop()
        worker = self._worker
        self._worker = None
        if worker is not None:
            try:
                worker.done.disconnect(self._on_done)
            except (RuntimeError, TypeError):
                pass
            retire(worker)

    def set_camera_names(self, names: dict[str, str]) -> None:
        self._names = dict(names)
        if not self._reports:
            return
        if self.isVisible():
            self._render()
        else:
            self._stale = True  # drawn when the view is shown again

    def showEvent(self, event: QShowEvent) -> None:
        super().showEvent(event)
        if self._stale:
            self._render()

    def is_busy(self) -> bool:
        return self._worker is not None

    def is_unavailable(self) -> bool:
        return self._unavailable

    def summary(self) -> str:
        return self._summary_label.text()

    def hint(self) -> str:
        return self._hint_label.text() if not self._hint_label.isHidden() else ""

    def cards(self) -> list[_CameraCard]:
        return list(self._cards)

    def section_text(self) -> str:
        """Every label's text (tests read the section without its layout)."""
        return "\n".join(label.text() for label in self.findChildren(QLabel) if label.text())

    # ------------------------------------------------------------------
    # Calls
    # ------------------------------------------------------------------

    def _start(self, method: str) -> bool:
        if self._worker is not None:
            return False
        worker = _SecurityWorker(self._factory, method, {})
        worker.done.connect(self._on_done)
        worker.finished.connect(worker.deleteLater)
        self._worker = worker
        worker.start()
        return True

    def _on_done(self, payload: object) -> None:
        worker = self._worker
        method = worker.method if worker is not None else REPORT_ALL
        self._worker = None
        if isinstance(payload, IpcError):
            # An older recorder, or a user who may not see it: not shown.
            logger.debug("Camera security check not available: %s", payload.code)
            self._unavailable = True
            self.stop()
            self.setVisible(False)
        elif isinstance(payload, Exception):
            logger.debug("Camera security check failed: %s", type(payload).__name__)
            self._show_hint(UNAVAILABLE_TEXT)
            self.stop()
        elif method == REFRESH:
            # Started or not (one ran moments ago), show what is known now.
            self._polls_left = MAX_POLLS
            self.load()
        else:
            reports = parse_report_all(payload)
            if reports is None:
                self._show_hint(UNAVAILABLE_TEXT)
            else:
                self._unavailable = False
                self._reports = reports
                self._show_hint("")
                self._render()
                self._follow(reports)
        if self._worker is None and not self._poll_timer.isActive():
            self._recheck_button.setEnabled(True)
        self.reports_rendered.emit()

    def _follow(self, reports: dict[str, SecurityReport]) -> None:
        """Ask again while the recorder says a re-check is running."""
        if any_refreshing(reports.values()) and self._polls_left > 0:
            self._polls_left -= 1
            self._recheck_button.setEnabled(False)
            self._poll_timer.start(POLL_INTERVAL_MS)
        else:
            self._polls_left = 0

    # ------------------------------------------------------------------
    # Rendering
    # ------------------------------------------------------------------

    def _show_hint(self, text: str) -> None:
        self._hint_label.setText(text)
        self._hint_label.setVisible(bool(text))

    def _set_summary_color(self, severity: str) -> None:
        if severity == self._shown_severity:
            return
        self._shown_severity = severity
        color = SEVERITY_COLORS.get(severity, SEVERITY_COLORS["not_applicable"])
        self._summary_label.setStyleSheet(
            f"color: #ffffff; background: {color}; border-radius: 4px; "
            "font-size: 12px; font-weight: 600; padding: 3px 8px;"
        )

    def _name(self, camera_id: str) -> str:
        return self._names.get(camera_id) or camera_id

    def _render(self) -> None:
        self._stale = False
        if not self._unavailable:
            self.setVisible(True)
        reports = self._reports
        self._summary_label.setText(summary_text(reports))
        self._set_summary_color(summary_severity(reports) if reports else "not_applicable")
        self._checked_label.setText(checked_text(reports))
        ordered = sorted(
            reports.values(),
            key=lambda r: (-severity_rank(r.overall), self._name(r.camera_id).lower()),
        )
        pages = max(1, -(-len(ordered) // PAGE_SIZE))
        self._page = min(self._page, pages - 1)
        start = self._page * PAGE_SIZE
        shown = ordered[start : start + PAGE_SIZE]
        self.pager.label.setText(f"{start + 1}–{start + len(shown)} of {len(ordered)} cameras")
        self.pager.show_page(self._page, pages)
        self.pager.setVisible(pages > 1)
        old = {card.camera_id: card for card in self._cards}
        cards = []
        for index, report in enumerate(shown):
            name = self._name(report.camera_id)
            expanded = self._expanded.get(
                report.camera_id, report.needs_attention and start + index < _OPEN_AT_FIRST
            )
            card = old.pop(report.camera_id, None)
            if card is None:
                card = _CameraCard(name, report, expanded)
                card.toggled.connect(self._on_card_toggled)
            else:
                card.show_report(name, report)
                if card.expanded != expanded:
                    card.set_expanded(expanded)
            if self._cards_layout.indexOf(card) != index:
                self._cards_layout.insertWidget(index, card)
            cards.append(card)
        for card in old.values():
            self._cards_layout.removeWidget(card)
            card.setParent(None)
            card.deleteLater()
        self._cards = cards

    def _turn_page(self, step: int) -> None:
        self._page = max(0, self._page + step)
        self._render()

    def _on_card_toggled(self, camera_id: str, expanded: bool) -> None:
        self._expanded[camera_id] = expanded
