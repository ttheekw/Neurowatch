"""Getting started: a small checklist card over the live wall for a new setup.

It floats in the wall's bottom-right corner on the Live page (never in a
layout, so the wall keeps its size), only for accounts that may administer.
Each step is judged from data the window already reads (see
``models/first_run.py``); the card refreshes with the window's 2 s camera
poll and reads ``cloud.status`` once when it appears and after its Cloud
button. Closed (✕) or finished, it stays hidden at later starts; ≡ → Getting
Started brings it back. Fullscreen hides it, unless it was asked for there.
"""

from __future__ import annotations

import logging
from collections.abc import Callable, Mapping, Sized
from dataclasses import dataclass

from PySide6.QtCore import QEvent, QObject, QPoint, QPointF, Qt, Signal, SignalInstance
from PySide6.QtGui import QColor, QPainter, QPainterPath, QPaintEvent, QPen
from PySide6.QtWidgets import (
    QFrame,
    QGridLayout,
    QHBoxLayout,
    QLabel,
    QPushButton,
    QToolButton,
    QVBoxLayout,
    QWidget,
)

from neurowatch.models.first_run import (
    Inputs,
    Saved,
    Step,
    activate_for_new_setup,
    load_saved,
    progress_text,
    required_done,
    save_saved,
    steps,
)
from neurowatch.theme import ColorTokens, active_colors
from neurowatch.utils.threads import Worker, retire

logger = logging.getLogger(__name__)

WIDTH = 380
MARGIN = 16
MENU_TEXT = "Getting Started"


@dataclass(frozen=True)
class ChecklistHooks:
    """What the card reads from the window, and what its buttons do."""

    #: The window's camera list.
    cameras: Callable[[], Sized]
    #: Free bytes where recordings are saved (the status bar's reading).
    free_bytes: Callable[[], int | None]
    #: Camera id → the plugins analysing it.
    plugin_cameras: Callable[[], Mapping[str, Sized]]
    #: The window shows its panels (not compact view, not fullscreen).
    panels_shown: Callable[[], bool]
    #: Step key (``camera``, ``recording``, ``storage``, ``cloud``,
    #: ``plugin``) → what its button does; ``live`` shows the Live tab.
    actions: Mapping[str, Callable[[], object]]
    #: The backend endpoint, for the ``cloud.status`` read.
    endpoint: str = ""
    #: Reads ``cloud.status`` (on a worker thread); tests replace it.
    read_cloud: Callable[[], object] | None = None


class _CloudRead(Worker):
    """One ``cloud.status`` read, off the GUI thread."""

    read = Signal(object)  # True linked, False not, None unknown

    def __init__(self, reader: Callable[[], object]) -> None:
        super().__init__()
        self._reader = reader

    def run(self) -> None:
        try:
            status = self._reader()
        except Exception as error:  # an older or unreachable backend: unknown
            logger.debug("cloud.status for the checklist failed: %s", error)
            self.read.emit(None)
            return
        self.read.emit(status.get("phase") == "linked" if isinstance(status, dict) else None)


class _Mark(QWidget):
    """A step's mark: a filled circle with a tick when done, else a ring."""

    SIZE = 18

    def __init__(self, parent: QWidget | None = None) -> None:
        super().__init__(parent)
        self.setFixedSize(self.SIZE, self.SIZE)
        self._done = False
        self._colors = active_colors()
        self.setAccessibleName("Not done")

    def set_state(self, done: bool, colors: ColorTokens) -> None:
        if (done, colors) == (self._done, self._colors):
            return
        self._done, self._colors = done, colors
        self.setAccessibleName("Done" if done else "Not done")
        self.update()

    @property
    def done(self) -> bool:
        return self._done

    def paintEvent(self, _event: QPaintEvent) -> None:
        painter = QPainter(self)
        painter.setRenderHint(QPainter.RenderHint.Antialiasing)
        center = QPointF(self.width() / 2, self.height() / 2)
        radius = self.SIZE / 2 - 1.5
        if not self._done:
            painter.setPen(QPen(QColor(self._colors.border_strong), 1.6))
            painter.setBrush(Qt.BrushStyle.NoBrush)
            painter.drawEllipse(center, radius, radius)
            return
        painter.setPen(Qt.PenStyle.NoPen)
        painter.setBrush(QColor(self._colors.success))
        painter.drawEllipse(center, radius + 1, radius + 1)
        tick = QPainterPath(QPointF(center.x() - 4, center.y()))
        tick.lineTo(QPointF(center.x() - 1, center.y() + 3))
        tick.lineTo(QPointF(center.x() + 4.5, center.y() - 3.5))
        pen = QPen(QColor(self._colors.surface_raised), 2)
        pen.setCapStyle(Qt.PenCapStyle.RoundCap)
        pen.setJoinStyle(Qt.PenJoinStyle.RoundJoin)
        painter.setPen(pen)
        painter.setBrush(Qt.BrushStyle.NoBrush)
        painter.drawPath(tick)


class _Row:
    """One step's widgets in the card's grid."""

    def __init__(self, key: str, grid: QGridLayout, row: int, parent: QWidget) -> None:
        self.key = key
        self._shown: tuple[Step, bool, ColorTokens] | None = None
        self.mark = _Mark(parent)
        self.title = QLabel(parent)
        self.title.setObjectName("firstRunStepTitle")
        self.title.setTextFormat(Qt.TextFormat.PlainText)
        self.detail = QLabel(parent)
        self.detail.setObjectName("firstRunStepDetail")
        self.detail.setTextFormat(Qt.TextFormat.PlainText)
        self.detail.setWordWrap(True)
        self.button = QPushButton(parent)
        self.button.setObjectName("firstRunStepButton")
        self.button.setCursor(Qt.CursorShape.PointingHandCursor)
        # Keyboard focus only: a click must not leave a focus box behind.
        self.button.setFocusPolicy(Qt.FocusPolicy.TabFocus)
        text = QVBoxLayout()
        text.setContentsMargins(0, 0, 0, 0)
        text.setSpacing(1)
        text.addWidget(self.title)
        text.addWidget(self.detail)
        grid.addWidget(self.mark, row, 0, Qt.AlignmentFlag.AlignTop)
        grid.addLayout(text, row, 1)
        grid.addWidget(self.button, row, 2, Qt.AlignmentFlag.AlignVCenter)

    def show_step(self, step: Step, *, next_step: bool, colors: ColorTokens) -> None:
        shown = (step, next_step, colors)
        if shown == self._shown:
            return  # re-sent every poll: restyling is not free
        self._shown = shown
        self.mark.set_state(step.done, colors)
        self.title.setText(step.title)
        self.detail.setText(step.detail)
        self.detail.setStyleSheet(f"color: {colors.warning};" if step.problem else "")
        self.button.setText(step.button)
        self.button.setAccessibleName(f"{step.button.rstrip('…')}: {step.title}")
        state = "done" if step.done else "not done"
        kind = "" if step.required else " (optional)"
        self.button.setAccessibleDescription(f"{step.title}{kind}, {state}. {step.detail}")
        if self.button.property("next") != next_step:
            self.button.setProperty("next", next_step)
            self.button.style().unpolish(self.button)
            self.button.style().polish(self.button)


def _stylesheet(c: ColorTokens) -> str:
    return (
        f"QFrame#firstRunChecklist {{ background: {c.surface_raised};"
        f" border: 1px solid {c.border_strong}; border-top: 2px solid {c.accent};"
        " border-radius: 10px; }"
        # The window's own style sheet gives every plain widget its background.
        "QWidget#firstRunBody { background: transparent; }"
        "QFrame#firstRunChecklist QLabel { background: transparent; border: none;"
        f" color: {c.text}; }}"
        "QLabel#firstRunTitle { font-weight: 700; font-size: 13px; }"
        f"QLabel#firstRunProgress, QLabel#firstRunStepDetail, QLabel#firstRunFooter"
        f" {{ color: {c.text_muted}; font-size: 11px; }}"
        "QLabel#firstRunStepTitle { font-weight: 600; font-size: 12px; }"
        f"QLabel#firstRunGroup {{ color: {c.text_muted}; font-size: 10px; font-weight: 600; }}"
        f"QPushButton#firstRunStepButton {{ background: {c.surface}; color: {c.text};"
        f" border: 1px solid {c.border_control}; border-radius: 6px; padding: 3px 10px;"
        " font-size: 11px; }"
        f"QPushButton#firstRunStepButton:hover {{ border-color: {c.accent}; }}"
        f'QPushButton#firstRunStepButton[next="true"] {{ background: {c.accent};'
        f" color: {c.on_accent}; border-color: {c.accent}; }}"
        f"QPushButton#firstRunStepButton:focus {{ border-color: {c.focus_ring}; }}"
        f"QToolButton {{ background: transparent; border: none; color: {c.text_muted};"
        " font-size: 13px; padding: 0 4px; }"
        f"QToolButton:hover {{ color: {c.text}; }}"
    )


class FirstRunChecklist(QFrame):
    """The Getting started card. ``host`` is the Live page it floats on,
    ``anchor`` the wall whose bottom-right corner it sits in, ``title_bar``
    the bar with the ≡ menu (hidden in compact view)."""

    def __init__(
        self,
        hooks: ChecklistHooks,
        host: QWidget,
        anchor: QWidget,
        title_bar: QWidget | None = None,
    ) -> None:
        super().__init__(host)
        self.setObjectName("firstRunChecklist")
        self.setAttribute(Qt.WidgetAttribute.WA_StyledBackground, True)
        self.setFocusPolicy(Qt.FocusPolicy.NoFocus)
        self.setFixedWidth(WIDTH)
        self.setAccessibleName("Getting started checklist")
        self._hooks = hooks
        self._host = host
        self._anchor = anchor
        self._title_bar = title_bar
        self._saved = load_saved()
        #: Opened from the ≡ menu: stays until closed, even when complete.
        self._pinned = False
        #: Opened from the ≡ menu in fullscreen: shown for this fullscreen.
        self._asked_fullscreen = False
        #: The recorder has answered a poll: the steps are known.
        self._ready = False
        #: Whether a new setup switches it on was decided (by an admin's poll).
        self._decided = False
        self._collapsed = False
        self._recording: dict[str, str] = {}
        self._cloud_linked: bool | None = None
        self._cloud_worker: _CloudRead | None = None
        self._steps: tuple[Step, ...] = ()
        self._colors = active_colors()
        self.setStyleSheet(_stylesheet(self._colors))

        outer = QVBoxLayout(self)
        outer.setContentsMargins(14, 10, 8, 12)
        outer.setSpacing(8)

        header = QHBoxLayout()
        header.setSpacing(6)
        title = QLabel("Getting started", self)
        title.setObjectName("firstRunTitle")
        header.addWidget(title)
        self._progress = QLabel("", self)
        self._progress.setObjectName("firstRunProgress")
        header.addWidget(self._progress, 1)
        self._collapse = QToolButton(self)
        self._collapse.setArrowType(Qt.ArrowType.DownArrow)
        self._collapse.setAccessibleName("Collapse the checklist")
        self._collapse.setToolTip("Collapse")
        self._collapse.setFocusPolicy(Qt.FocusPolicy.TabFocus)
        self._collapse.setCursor(Qt.CursorShape.PointingHandCursor)
        self._collapse.clicked.connect(self._toggle_collapsed)
        header.addWidget(self._collapse)
        self._close = QToolButton(self)
        self._close.setText("✕")
        self._close.setAccessibleName("Close the checklist")
        self._close.setToolTip(f"Close (≡ → {MENU_TEXT} brings it back)")
        self._close.setFocusPolicy(Qt.FocusPolicy.TabFocus)
        self._close.setCursor(Qt.CursorShape.PointingHandCursor)
        self._close.clicked.connect(self.dismiss)
        header.addWidget(self._close)
        outer.addLayout(header)

        self._body = QWidget(self)
        self._body.setObjectName("firstRunBody")
        body = QVBoxLayout(self._body)
        body.setContentsMargins(0, 0, 6, 0)
        body.setSpacing(6)
        required = QGridLayout()
        required.setHorizontalSpacing(10)
        required.setVerticalSpacing(10)
        required.setColumnStretch(1, 1)
        optional = QGridLayout()
        optional.setHorizontalSpacing(10)
        optional.setVerticalSpacing(10)
        optional.setColumnStretch(1, 1)
        self._rows: dict[str, _Row] = {}
        for index, key in enumerate(("camera", "recording", "storage")):
            self._rows[key] = _Row(key, required, index, self._body)
        for index, key in enumerate(("cloud", "plugin")):
            self._rows[key] = _Row(key, optional, index, self._body)
        for row in self._rows.values():
            row.button.clicked.connect(lambda _checked=False, k=row.key: self._run(k))
        body.addLayout(required)
        group = QLabel("Optional", self._body)
        group.setObjectName("firstRunGroup")
        body.addSpacing(4)
        body.addWidget(group)
        body.addLayout(optional)
        self._footer = QLabel("", self._body)
        self._footer.setObjectName("firstRunFooter")
        self._footer.setWordWrap(True)
        body.addSpacing(2)
        body.addWidget(self._footer)
        outer.addWidget(self._body)

        self.hide()
        host.installEventFilter(self)
        self.refresh()

    # ------------------------------------------------------------------
    # What the window calls
    # ------------------------------------------------------------------

    def on_poll(self, _states: object, _infos: object, recording: object, ok: object) -> None:
        """The window's 2 s poll (connected after the window's own slot)."""
        from neurowatch.ipc.auth import may

        if ok is True and isinstance(recording, dict):
            self._recording = {k: v for k, v in recording.items() if isinstance(v, str)}
            self._ready = True
            # Only an admin's poll decides: the recorder lists other accounts
            # only their own cameras, so a viewer with none would make an
            # existing install look new.
            if not self._decided and may("admin"):
                self._decided = True
                saved = activate_for_new_setup(self._saved, self._camera_count())
                if saved is not self._saved:
                    self._saved = saved
                    save_saved(saved)
                    logger.info("First-run checklist on: a new setup without cameras")
        self.refresh()

    def reopen(self) -> None:
        """≡ → Getting Started: show it on the Live tab until it is closed."""
        self._pinned = True
        self._asked_fullscreen = self.window().isFullScreen()
        self._collapsed = False
        show_live = self._hooks.actions.get("live")
        if show_live is not None:
            show_live()
        self.refresh()

    def dismiss(self) -> None:
        """✕: hide it, now and at later starts (≡ brings it back)."""
        self._pinned = False
        self._asked_fullscreen = False
        if self._saved is not Saved.COMPLETED:
            self._saved = Saved.DISMISSED
            save_saved(self._saved)
        self.refresh()

    def set_cloud_linked(self, linked: bool | None) -> None:
        if linked is not None:
            self._cloud_linked = linked
        self.refresh()

    def steps(self) -> tuple[Step, ...]:
        return self._steps

    @property
    def saved(self) -> Saved:
        return self._saved

    @property
    def collapsed(self) -> bool:
        return self._collapsed

    def row_button(self, key: str) -> QPushButton:
        return self._rows[key].button

    def row_done(self, key: str) -> bool:
        return self._rows[key].mark.done

    def footer_text(self) -> str:
        return self._footer.text()

    def shutdown(self) -> None:
        """The window closes: let a running read finish on its own."""
        retire(self._cloud_worker)
        self._cloud_worker = None

    # ------------------------------------------------------------------
    # State
    # ------------------------------------------------------------------

    def refresh(self) -> None:
        """Recompute the steps; show, hide and place the card."""
        colors = active_colors()
        if colors is not self._colors:
            self._colors = colors
            self.setStyleSheet(_stylesheet(colors))
        rows = steps(
            Inputs(
                camera_count=self._camera_count(),
                recording_states=self._recording,
                free_bytes=self._hooks.free_bytes(),
                cloud_linked=self._cloud_linked,
                plugin_cameras=sum(1 for p in self._hooks.plugin_cameras().values() if len(p)),
            )
        )
        self._steps = rows
        upcoming = next((s.key for s in rows if s.required and not s.done), None)
        for step in rows:
            self._rows[step.key].show_step(
                step, next_step=step.key == upcoming, colors=self._colors
            )
        complete = required_done(rows)
        self._progress.setText(progress_text(rows))
        self._footer.setText(
            "All required steps are done."
            if complete
            else f"Close it any time: ≡ → {MENU_TEXT} brings it back."
        )
        if self._ready and complete and self._saved is Saved.ACTIVE:
            self._saved = Saved.COMPLETED
            save_saved(self._saved)
            logger.info("First-run checklist done: its required steps are all done")
        self._apply_visibility()

    def _camera_count(self) -> int:
        # recording.status_all lists every configured camera: also right
        # when the window could not load its list.
        return max(len(self._hooks.cameras()), len(self._recording))

    def _wanted(self) -> bool:
        from neurowatch.ipc.auth import may

        if not self.window().isFullScreen():
            self._asked_fullscreen = False
        if not may("admin"):
            return False
        if not self._hooks.panels_shown():
            # Compact view or fullscreen. Fullscreen keeps the title bar, so
            # its ≡ menu must be able to open the card; compact view hides it.
            bar = self._title_bar
            return self._asked_fullscreen and bar is not None and not bar.isHidden()
        return self._pinned or (self._ready and self._saved is Saved.ACTIVE)

    def _apply_visibility(self) -> None:
        if not self._wanted():
            # Nothing to lay out for a card nobody sees (most polls).
            if not self.isHidden():
                self.hide()
            return
        self._body.setVisible(not self._collapsed)
        self._collapse.setArrowType(
            Qt.ArrowType.RightArrow if self._collapsed else Qt.ArrowType.DownArrow
        )
        self._collapse.setAccessibleName(
            "Expand the checklist" if self._collapsed else "Collapse the checklist"
        )
        self._collapse.setToolTip("Expand" if self._collapsed else "Collapse")
        height = self.heightForWidth(WIDTH)
        if height <= 0:
            height = self.sizeHint().height()
        self.setFixedHeight(height)
        area = self._anchor_rect()
        show = area[2] >= WIDTH + 2 * MARGIN and area[3] >= height + 2 * MARGIN
        if show:
            self.move(area[0] + area[2] - WIDTH - MARGIN, area[1] + area[3] - height - MARGIN)
        if show == (not self.isHidden()):
            return
        self.setVisible(show)
        if show:
            self.raise_()
            self._read_cloud()

    def _anchor_rect(self) -> tuple[int, int, int, int]:
        """The wall's rectangle in the host's coordinates."""
        origin = self._anchor.mapTo(self._host, QPoint(0, 0))
        return origin.x(), origin.y(), self._anchor.width(), self._anchor.height()

    def _toggle_collapsed(self) -> None:
        self._collapsed = not self._collapsed
        self.refresh()

    def _run(self, key: str) -> None:
        action = self._hooks.actions.get(key)
        if action is None:
            return
        action()
        # Dialogs are modal: what they changed shows now, not at the next poll.
        self.refresh()
        if key == "cloud":
            self._read_cloud()

    def _read_cloud(self) -> None:
        if self._cloud_worker is not None and self._cloud_worker.isRunning():
            return
        reader = self._hooks.read_cloud or self._default_cloud_reader
        worker = _CloudRead(reader)
        worker.read.connect(self.set_cloud_linked)
        worker.finished.connect(worker.deleteLater)
        worker.finished.connect(lambda done=worker: self._clear_cloud_worker(done))
        self._cloud_worker = worker
        worker.start()

    def _clear_cloud_worker(self, done: _CloudRead) -> None:
        # Its C++ object is deleted next: forget it, unless a newer one runs.
        if self._cloud_worker is done:
            self._cloud_worker = None

    def _default_cloud_reader(self) -> object:
        from neurowatch.ipc.sync_client import SyncIpcClient

        return SyncIpcClient(endpoint=self._hooks.endpoint or None).call("cloud.status")

    def eventFilter(self, watched: QObject, event: QEvent) -> bool:  # noqa: N802
        if watched is self._host and event.type() in (QEvent.Type.Resize, QEvent.Type.Show):
            self._apply_visibility()
        elif event.type() == QEvent.Type.WindowActivate:
            # Back from a sign-in prompt: the account may be another one.
            self._apply_visibility()
        return super().eventFilter(watched, event)


def install(
    window: QWidget,
    *,
    anchor: QWidget,
    poll_done: SignalInstance,
    hooks: ChecklistHooks,
    add_menu_action: Callable[[str, Callable[[], object], str | None], None],
    add_shutdown_callback: Callable[[Callable[[], object]], None],
) -> FirstRunChecklist:
    """Put the card over ``anchor`` (the wall), on the page that holds it
    (the Live page, so other tabs hide it), refresh it with ``poll_done`` and
    add ≡ → Getting Started (admins)."""
    from neurowatch.widgets.title_bar import TitleBar

    card = FirstRunChecklist(
        hooks, anchor.parentWidget() or anchor, anchor, window.findChild(TitleBar)
    )
    poll_done.connect(card.on_poll)
    window.installEventFilter(card)
    add_menu_action(MENU_TEXT, card.reopen, "admin")
    add_shutdown_callback(card.shutdown)
    return card
