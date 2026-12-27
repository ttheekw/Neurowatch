"""How each camera is doing, in plain words, a page of cameras at a time; each
camera's Details show its streams and measurements. Reads never open media
consumers."""

from __future__ import annotations

import logging
import time
from collections.abc import Callable
from dataclasses import dataclass
from functools import partial
from typing import Any

from PySide6.QtCore import QPointF, QSize, Qt, QTimer, Signal
from PySide6.QtGui import (
    QColor,
    QHideEvent,
    QPainter,
    QPaintEvent,
    QPen,
    QPolygonF,
    QResizeEvent,
    QShowEvent,
)
from PySide6.QtWidgets import (
    QButtonGroup,
    QFrame,
    QGridLayout,
    QHBoxLayout,
    QLabel,
    QLineEdit,
    QPushButton,
    QSizePolicy,
    QToolButton,
    QVBoxLayout,
    QWidget,
)

from neurowatch.models.camera_health import (
    FILTERS,
    CameraVerdict,
    Problem,
    camera_verdict,
    matches,
    ordered,
)
from neurowatch.models.restream import RestreamStatus
from neurowatch.models.stream_flow import FlowNode, FlowRow, flatten, stream_flow, stream_state
from neurowatch.models.stream_health import (
    CameraStreamHealth,
    finding_lines,
    metrics_line,
    parse_stream_health,
    suggestion_text,
    visible_suggestions,
)
from neurowatch.models.suggestion_dismissals import SuggestionDismissals, shared_dismissals
from neurowatch.theme import LIGHT_COLORS, active_colors, set_button_variant
from neurowatch.utils.network import format_bitrate
from neurowatch.widgets.pager import Pager

logger = logging.getLogger(__name__)

#: The light theme's colour for each colour below, which are the dark theme's.
_LIGHT = {
    "#6ee7b7": "#047857",
    "#fcd34d": "#b45309",
    "#fda4af": "#be123c",
    "#94a3b8": "#64748b",
    "#dbe7f4": "#172033",
    "#f1f5f9": "#172033",
    "#a5b4c9": "#475569",
    "#7dd3fc": "#0369a1",
    "#67e8f9": "#0369a1",
    "#a3e635": "#3f6212",
    "#fbbf24": "#b45309",
    "#f59e0b": "#b45309",
    "#ff8b81": "#b91c1c",
    "#c4b5fd": "#6d28d9",
    "#0d121b": "#eef2f7",
    "#121824": "#f8fafc",
    "#19212f": "#ffffff",
    "#222c3d": "#e2e8f0",
    "#273146": "#cbd5e1",
    "#3a4660": "#94a3b8",
}


def themed(color: str) -> str:
    """``color`` (a dark theme colour) in the app's current theme."""
    return _LIGHT.get(color, color) if active_colors() is LIGHT_COLORS else color


_COLORS = {
    "green": "#6ee7b7",
    "yellow": "#fcd34d",
    "red": "#fda4af",
    "blue": "#7dd3fc",
    "unknown": "#94a3b8",
}
#: A card's colour by how the camera is doing (``models.camera_health``).
_LEVEL_TONES = {
    "down": "red",
    "look": "yellow",
    "better": "blue",
    "checking": "unknown",
    "ok": "green",
}
#: Cameras on one page (whole rows of one, two and three columns). Only these
#: have widgets: a recorder may have 256 cameras.
PAGE_SIZE = 24
#: With more cameras than this there is a search box and filters.
_TOOLS_ABOVE = 8
#: Problems said on a card before "more in Details".
_PROBLEMS_SHOWN = 2


def _tone(state: object) -> str:
    if state == "streaming":
        return "green"
    # "disconnected": nothing needs the stream, so it is not open. A lost
    # camera is "retrying" (yellow); red is never shown for an unused stream.
    return "yellow" if state in ("idle", "connecting", "retrying") else "unknown"


def _number(value: object, digits: int = 1) -> str:
    return f"{value:.{digits}f}" if isinstance(value, (int, float)) else "—"


@dataclass(frozen=True)
class CameraHealthReadout:
    decode: str
    render: str
    decode_drops: str
    render_drops: str
    latency: str


def camera_health_readout(
    health: dict[str, Any] | None, streams: list[dict[str, Any]], streams_reported: bool
) -> CameraHealthReadout:
    """Desktop work is distinct from incoming video; unmeasured values stay explicit."""
    values = health or {}
    decoded = values.get("decoder_fps")
    rendered = values.get("renderer_fps")
    desktop = any((row.get("roles") or {}).get("desktop", 0) > 0 for row in streams)
    decode = f"{_number(decoded)} fps" if decoded is not None else "Not reported"
    if decoded == 0 and streams_reported and not desktop:
        decode = "Idle (no desktop view)"
    render = f"{_number(rendered)} fps" if rendered is not None else "Not reported"
    decode_drops = str(values["decoder_drops"]) if "decoder_drops" in values else "Not reported"
    render_drops = (
        str(values.get("renderer_drops", "Not reported"))
        if rendered is not None or values.get("renderer_drops", 0) > 0
        else "Not reported"
    )
    delay = values.get("end_to_end_latency_ms")
    # Older recorders defaulted to zero even without a capture-to-display probe.
    latency = "Not measured"
    if delay is not None and delay >= 0 and (delay > 0 or rendered is not None):
        latency = f"{_number(delay, 1 if 0 < delay < 1 else 0)} ms"
    return CameraHealthReadout(decode, render, decode_drops, render_drops, latency)


def _restyle(widget: QWidget, sheet: str) -> None:
    """Set a style sheet only when it changes: Qt restyles the widget and all
    in it every time, and this page reads its values again every 2 s."""
    if widget.styleSheet() != sheet:
        widget.setStyleSheet(sheet)


def _part(parent: QWidget) -> QWidget:
    widget = QWidget(parent)
    widget.setObjectName("cameraPart")
    return widget


def _label(text: str = "", *, color: str = "#dbe7f4", size: int = 12) -> QLabel:
    label = QLabel(text)
    label.setTextFormat(Qt.TextFormat.PlainText)
    label.setWordWrap(True)
    label.setStyleSheet(
        f"background:transparent; border:none; color:{themed(color)}; font-size:{size}px;"
    )
    label.setMinimumWidth(0)
    label.setSizePolicy(QSizePolicy.Policy.Ignored, QSizePolicy.Policy.Preferred)
    return label


class _CameraIcon(QWidget):
    def __init__(self, parent: QWidget) -> None:
        super().__init__(parent)
        self.color = _COLORS["unknown"]
        self.setObjectName("cameraPart")
        self.setFixedSize(28, 28)
        self.setAccessibleName("Camera")

    def paintEvent(self, event: QPaintEvent) -> None:
        painter = QPainter(self)
        painter.setRenderHint(QPainter.RenderHint.Antialiasing)
        painter.scale(28 / 48, 28 / 48)
        painter.setPen(QPen(QColor(themed(self.color)), 2))
        painter.setBrush(QColor(themed("#0d121b")))
        painter.drawRoundedRect(1, 1, 46, 46, 11, 11)
        painter.drawRoundedRect(10, 15, 20, 14, 3, 3)
        painter.drawPolygon(
            QPolygonF([QPointF(30, 19), QPointF(38, 15), QPointF(38, 29), QPointF(30, 25)])
        )
        painter.drawLine(17, 30, 17, 35)
        painter.drawLine(12, 35, 24, 35)


class _StreamRail(QWidget):
    """Owns the connector pixels so opaque theme containers cannot cover them."""

    def __init__(self, parent: QWidget) -> None:
        super().__init__(parent)
        self.setObjectName("cameraPart")
        self.setFixedWidth(28)
        self.color = _COLORS["unknown"]
        self.last = False

    def paintEvent(self, event: QPaintEvent) -> None:
        painter = QPainter(self)
        painter.setRenderHint(QPainter.RenderHint.Antialiasing)
        painter.setPen(QPen(QColor(themed(self.color)), 1.5))
        x = self.width() / 2
        y = min(14, self.height() / 2)
        painter.drawLine(QPointF(x, 0), QPointF(x, y if self.last else self.height()))
        painter.drawLine(QPointF(x, y), QPointF(self.width(), y))
        painter.setBrush(QColor(themed(self.color)))
        painter.drawEllipse(QPointF(self.width() - 2, y), 2, 2)


#: Box borders per component: what each box is reads at a glance.
_BOX_COLORS = {
    "stream": "#dbe7f4",
    "buffer": "#7dd3fc",
    "decoder": "#fbbf24",
    "transcode": "#f59e0b",
    "plugin": "#c4b5fd",
    "consumer": "#64748b",
}
#: Cards filled as soon as a reading arrives, and between two of the others: a
#: recorder may have 256 cameras, and filling every card at once stopped the
#: window for seconds.
_CARDS_AT_ONCE = 6
_CARD_EVERY_MS = 10
_CARDS_TURN_S = 0.010
_GUIDE = 18  # px per tree level
_ELBOW = 11  # px from a row's top to its box's first line


def _chip_style(color: str) -> str:
    return (
        f"background:{themed('#222c3d')}; border:1px solid {themed(color)};"
        f"border-radius:3px; color:{themed(color)};"
        "font-size:10px; font-weight:600; padding:0px 3px;"
    )


def _chip(text: str, color: str) -> QLabel:
    chip = QLabel(text)
    chip.setTextFormat(Qt.TextFormat.PlainText)
    chip.setStyleSheet(_chip_style(color))
    chip.setFixedHeight(15)
    chip.setSizePolicy(QSizePolicy.Policy.Fixed, QSizePolicy.Policy.Fixed)
    return chip


class _Guides(QWidget):
    """The tree's connectors for one row, painted here so opaque theme
    containers cannot cover them. Dashed: shared decoded pictures."""

    def __init__(self, parent: QWidget) -> None:
        super().__init__(parent)
        self.setObjectName("cameraPart")
        self.color = _COLORS["unknown"]
        self.row: FlowRow | None = None

    def show_row(self, row: FlowRow, color: str) -> None:
        self.row, self.color = row, color
        self.setFixedWidth(_GUIDE * row.depth)
        self.update()

    def paintEvent(self, event: QPaintEvent) -> None:
        row = self.row
        if row is None or row.depth == 0:
            return
        painter = QPainter(self)
        painter.setRenderHint(QPainter.RenderHint.Antialiasing)
        solid = QPen(QColor(themed(self.color)), 1.3)
        painter.setPen(solid)
        height = self.height()
        for level, continues in enumerate(row.guides, start=1):
            if continues:
                x = (level - 1) * _GUIDE + _GUIDE / 2
                painter.drawLine(QPointF(x, 0), QPointF(x, height))
        x = (row.depth - 1) * _GUIDE + _GUIDE / 2
        y = min(_ELBOW, height / 2)
        painter.drawLine(QPointF(x, 0), QPointF(x, height if not row.last else y))
        branch = QPen(QColor(themed(self.color)), 1.3)
        if row.node.dashed:
            branch.setStyle(Qt.PenStyle.CustomDashLine)
            branch.setDashPattern([2.5, 2.0])
        painter.setPen(branch)
        end = self.width() - 1
        painter.drawLine(QPointF(x, y), QPointF(end, y))
        painter.setPen(solid)
        painter.drawLine(QPointF(end - 3, y - 3), QPointF(end, y))
        painter.drawLine(QPointF(end - 3, y + 3), QPointF(end, y))


class _ElidedLabel(QLabel):
    """One line, shortened with "…" when the card is narrow; the full text
    stays in the tooltip and accessible name."""

    def __init__(self, color: str) -> None:
        super().__init__()
        self.full = ""
        self.setTextFormat(Qt.TextFormat.PlainText)
        self.setStyleSheet(
            f"background:transparent; border:none; color:{themed(color)}; font-size:11px;"
        )
        self.setSizePolicy(QSizePolicy.Policy.Ignored, QSizePolicy.Policy.Fixed)
        self.setMinimumWidth(24)

    def set_full(self, text: str) -> None:
        self.full = text
        self.setToolTip(text)
        self._elide()
        self.updateGeometry()

    def natural_width(self) -> int:
        return self.fontMetrics().horizontalAdvance(self.full) + 2

    def sizeHint(self) -> QSize:
        return QSize(self.natural_width(), super().sizeHint().height())

    def resizeEvent(self, event: QResizeEvent) -> None:
        super().resizeEvent(event)
        self._elide()

    def _elide(self) -> None:
        self.setText(
            self.fontMetrics().elidedText(self.full, Qt.TextElideMode.ElideRight, self.width())
        )


class _FlowBox(QFrame):
    """One component: a chip (codec), its name and its measurements."""

    def __init__(self, parent: QWidget) -> None:
        super().__init__(parent)
        self.setObjectName("flowBox")
        self.setSizePolicy(QSizePolicy.Policy.Maximum, QSizePolicy.Policy.Preferred)
        layout = QHBoxLayout(self)
        layout.setContentsMargins(5, 1, 5, 1)
        layout.setSpacing(5)
        self.box_layout = layout
        self.chip_holder = _part(self)
        self.chip_layout = QHBoxLayout(self.chip_holder)
        self.chip_layout.setContentsMargins(0, 0, 0, 0)
        self.chip: QLabel | None = None
        self.title = _label(size=11)
        self.title.setWordWrap(False)
        self.title.setSizePolicy(QSizePolicy.Policy.Preferred, QSizePolicy.Policy.Preferred)
        self.detail = _ElidedLabel("#a5b4c9")
        layout.addWidget(self.chip_holder)
        layout.addWidget(self.title)
        layout.addWidget(self.detail, 1)

    def show_node(self, node: FlowNode, tone: str) -> None:
        color = _COLORS[tone] if node.kind == "stream" else _BOX_COLORS.get(node.kind, "")
        self.setProperty("kind", node.kind)
        style = "dashed" if node.dashed or not color else "solid"
        border = f"1px {style} {themed(color or '#3a4660')}"
        _restyle(
            self,
            f"QFrame#flowBox {{background:{themed('#19212f')};"
            f" border:{border}; border-radius:5px;}}",
        )
        if (self.chip.text() if self.chip else None) != node.chip:
            if self.chip is not None:
                self.chip_layout.removeWidget(self.chip)
                self.chip.setParent(None)
                self.chip.deleteLater()
                self.chip = None
            if node.chip:
                self.chip = _chip(node.chip, "#7dd3fc")
                self.chip.setAccessibleName(f"{node.chip} video")
                self.chip_layout.addWidget(self.chip)
        self.chip_holder.setVisible(self.chip is not None)
        self.title.setText(node.title)
        title_color = _COLORS[tone] if node.kind == "stream" else "#dbe7f4"
        if node.kind == "note":
            title_color = "#a5b4c9"
        _restyle(
            self.title,
            f"background:transparent; border:none; color:{themed(title_color)}; font-size:11px;"
            + (
                "font-weight:600;"
                if node.kind in ("stream", "buffer", "decoder", "transcode")
                else ""
            ),
        )
        self.detail.set_full(node.detail)
        self.detail.setVisible(bool(node.detail))
        self.setToolTip(node.description)
        self.updateGeometry()

    def sizeHint(self) -> QSize:
        """Its whole text on one line when there is room."""
        hint = super().sizeHint()
        margins = self.box_layout.contentsMargins()
        spacing = self.box_layout.spacing()
        width = margins.left() + margins.right()
        width += self.title.fontMetrics().horizontalAdvance(self.title.text())
        if self.chip is not None:
            width += self.chip.sizeHint().width() + spacing
        if self.detail.isVisibleTo(self):
            width += spacing + self.detail.natural_width()
        return QSize(max(hint.width(), width + 4), hint.height())


class _FlowRowWidget(QWidget):
    def __init__(self, parent: QWidget) -> None:
        super().__init__(parent)
        self.setObjectName("cameraPart")
        layout = QHBoxLayout(self)
        layout.setContentsMargins(0, 1, 0, 1)
        layout.setSpacing(0)
        self.guides = _Guides(self)
        self.box = _FlowBox(self)
        layout.addWidget(self.guides)
        layout.addWidget(self.box)
        layout.addStretch(1)
        self.row: FlowRow | None = None

    def show_row(self, row: FlowRow, tone: str) -> None:
        self.row = row
        self.guides.show_row(row, _COLORS[tone])
        self.box.show_node(row.node, tone)
        node = row.node
        spoken = node.description or ", ".join(
            part for part in (node.chip, node.title, node.detail) if part
        )
        self.setAccessibleName(spoken)


def _stream_name(stream: str) -> str:
    return {"main": "Main", "sub": "Sub", "main+sub": "Main / Sub"}.get(
        stream, stream.replace("other_", "Other ")
    )


class _StreamRow(QFrame):
    """One stream as a tree: stream → frame buffer → consumers and decoders."""

    def __init__(self, parent: QWidget) -> None:
        super().__init__(parent)
        self.setObjectName("streamBranch")
        layout = QVBoxLayout(self)
        layout.setContentsMargins(4, 3, 2, 4)
        layout.setSpacing(0)
        self.tree = _part(self)
        self.tree_layout = QVBoxLayout(self.tree)
        self.tree_layout.setContentsMargins(0, 0, 0, 0)
        self.tree_layout.setSpacing(0)
        layout.addWidget(self.tree)
        self.cache_label = _label(color="#a5b4c9", size=11)
        layout.addWidget(self.cache_label)
        self.rows: list[_FlowRowWidget] = []

    def update_reading(
        self,
        row: dict[str, Any],
        plugins: list[dict[str, Any]],
        *,
        desktop_decoder: str | None = None,
        desktop_fps: object = None,
        shared_elsewhere: str | None = None,
        restream_players: int | None = None,
    ) -> None:
        tone = _tone(stream_state(row))
        self.setProperty("tone", tone)
        self.setProperty("stream", row.get("stream"))
        flow = flatten(
            stream_flow(
                row,
                plugins,
                bitrate=format_bitrate(row.get("video_bps")),
                desktop_decoder=desktop_decoder,
                desktop_fps=desktop_fps,
                shared_elsewhere=shared_elsewhere,
                restream_players=restream_players,
            )
        )
        while len(self.rows) > len(flow):
            widget = self.rows.pop()
            self.tree_layout.removeWidget(widget)
            widget.setParent(None)
            widget.deleteLater()
        while len(self.rows) < len(flow):
            self.rows.append(_FlowRowWidget(self.tree))
            self.tree_layout.addWidget(self.rows[-1])
        for widget, flow_row in zip(self.rows, flow, strict=True):
            widget.show_row(flow_row, tone)
        available = row.get("state") != "unavailable"
        consumers = row.get("consumers", "—") if available else "—"
        self.cache_label.setText(
            f"Audio {format_bitrate(row.get('audio_bps'))} · "
            f"{consumers} consumer{'' if consumers == 1 else 's'} (subscriptions, not people)"
        )
        self.setToolTip(self.cache_label.text())

    def boxes(self) -> list[tuple[str, str, str]]:
        """(kind, title, detail) of each box, in order (tests, accessibility)."""
        return [(w.row.node.kind, w.row.node.title, w.row.node.detail) for w in self.rows if w.row]


class _SuggestionRow(QWidget):
    """One optimization suggestion and its Dismiss button."""

    dismissed = Signal(str)

    def __init__(self, parent: QWidget) -> None:
        super().__init__(parent)
        self.setObjectName("cameraPart")
        layout = QHBoxLayout(self)
        layout.setContentsMargins(0, 0, 0, 0)
        layout.setSpacing(4)
        self.key = ""
        self.text = _label(color="#dbe7f4", size=11)
        self.dismiss_button = QToolButton(self)
        self.dismiss_button.setText("Dismiss")
        self.dismiss_button.setToolTip(
            "Hide this suggestion on this camera (for example a camera kept at "
            "30 fps on purpose). Restore it at any time."
        )
        self.dismiss_button.clicked.connect(self._dismiss)
        layout.addWidget(self.text, 1)
        layout.addWidget(self.dismiss_button, 0, Qt.AlignmentFlag.AlignTop)

    def show_suggestion(self, key: str, text: str, summary: str, dismissible: bool) -> None:
        self.key = key
        self.text.setText(text)
        self.dismiss_button.setAccessibleName(f"Dismiss suggestion: {summary}")
        self.dismiss_button.setVisible(dismissible)

    def _dismiss(self) -> None:
        self.dismissed.emit(self.key)


class _ProblemText(QWidget):
    """One problem: what it is, what it means and what to do."""

    def __init__(self, parent: QWidget) -> None:
        super().__init__(parent)
        self.setObjectName("cameraPart")
        layout = QVBoxLayout(self)
        layout.setContentsMargins(0, 2, 0, 2)
        layout.setSpacing(1)
        self.title = _label(size=12)
        font = self.title.font()
        font.setBold(True)
        self.title.setFont(font)
        self.means = _label(color="#a5b4c9", size=12)
        self.fix = _label(size=12)
        for label in (self.title, self.means, self.fix):
            layout.addWidget(label)

    def show_problem(self, problem: Problem, whole: bool) -> None:
        """``whole``: also what it means and what to do."""
        self.title.setText(problem.title)
        self.means.setText(problem.means)
        self.means.setVisible(whole and bool(problem.means))
        self.fix.setText(f"What to do: {problem.fix}")
        self.fix.setVisible(whole and bool(problem.fix))


class _CameraCard(QFrame):
    """A camera in plain words. Its Details (streams, measurements, what the
    recorder found, optional suggestions) are made when they are opened."""

    details_toggled = Signal()

    def __init__(
        self,
        parent: QWidget,
        camera_id: str = "",
        dismissals: SuggestionDismissals | None = None,
    ) -> None:
        super().__init__(parent)
        self.camera_id = camera_id
        #: Dismissed suggestions (memory only here); ``None``: none can be.
        self.dismissals = dismissals
        self.setObjectName("cameraDiagnostic")
        self.setSizePolicy(QSizePolicy.Policy.Expanding, QSizePolicy.Policy.Maximum)
        layout = QVBoxLayout(self)
        layout.setContentsMargins(8, 6, 8, 6)
        layout.setSpacing(3)
        header = _part(self)
        header_layout = QHBoxLayout(header)
        header_layout.setContentsMargins(0, 0, 0, 0)
        header_layout.setSpacing(8)
        self.icon = _CameraIcon(header)
        self.identity = _label(size=13)
        self.details_button = QToolButton(header)
        self.details_button.setText("Details")
        self.details_button.setCheckable(True)
        self.details_button.setAccessibleName("Show technical details")
        self.details_button.setToolButtonStyle(Qt.ToolButtonStyle.ToolButtonTextBesideIcon)
        self.details_button.setArrowType(Qt.ArrowType.RightArrow)
        self.details_button.toggled.connect(self._show_details)
        self.health_badge = _chip("", _COLORS["unknown"])
        self.health_badge.setParent(header)
        self._badge_color = _COLORS["unknown"]
        header_layout.addWidget(self.icon)
        header_layout.addWidget(self.identity, 1)
        header_layout.addWidget(self.health_badge)
        header_layout.addWidget(self.details_button)
        layout.addWidget(header)
        self.problems_box = _part(self)
        self.problems_layout = QVBoxLayout(self.problems_box)
        self.problems_layout.setContentsMargins(26, 0, 4, 2)
        self.problems_layout.setSpacing(4)
        self.problems_box.setVisible(False)
        layout.addWidget(self.problems_box)
        self.problems: list[_ProblemText] = []
        self.hint = _label(color="#a5b4c9", size=11)
        self.hint.setContentsMargins(26, 0, 4, 2)
        self.hint.setVisible(False)
        layout.addWidget(self.hint)
        self.details_box = _part(self)
        self.details_box.setVisible(False)
        layout.addWidget(self.details_box)
        layout = QVBoxLayout(self.details_box)
        layout.setContentsMargins(0, 4, 0, 0)
        layout.setSpacing(3)
        self.state = _label(color="#a5b4c9", size=11)
        layout.addWidget(self.state)
        branches = _part(self)
        self.branches = QGridLayout(branches)
        self.branches.setContentsMargins(0, 0, 0, 0)
        self.branches.setSpacing(0)
        self.branches.setColumnStretch(1, 1)
        self.empty = _label(color="#a5b4c9", size=11)
        self.branches.addWidget(self.empty, 0, 1)
        layout.addWidget(branches)
        self.health_details = _label(color="#a5b4c9", size=11)
        layout.addWidget(self.health_details)
        # Stream health check: the key measurements, then every finding with
        # its advice. Plain text: nothing is read as markup.
        self.stream_health = _label(color="#a5b4c9", size=11)
        self.stream_health.setVisible(False)
        layout.addWidget(self.stream_health)
        self.advice = _label(color="#dbe7f4", size=11)
        self.advice.setVisible(False)
        layout.addWidget(self.advice)
        # Optimization suggestions: a section of their own, apart from the
        # findings above, and never part of the verdict.
        self.suggestions_box = _part(self)
        suggestions_layout = QVBoxLayout(self.suggestions_box)
        suggestions_layout.setContentsMargins(0, 3, 0, 0)
        suggestions_layout.setSpacing(2)
        self.suggestions_title = _label("Optimization suggestions", color="#7dd3fc", size=11)
        self.suggestions_title.setToolTip(
            "Optional settings that would save storage, bandwidth or CPU. They are not "
            "problems and never change the camera's health verdict. Savings are rough "
            "estimates from the video already arriving."
        )
        suggestions_layout.addWidget(self.suggestions_title)
        self.suggestion_list = _part(self.suggestions_box)
        self.suggestion_layout = QVBoxLayout(self.suggestion_list)
        self.suggestion_layout.setContentsMargins(0, 0, 0, 0)
        self.suggestion_layout.setSpacing(2)
        suggestions_layout.addWidget(self.suggestion_list)
        self.restore_button = QToolButton(self.suggestions_box)
        self.restore_button.setAccessibleName("Restore dismissed suggestions for this camera")
        self.restore_button.clicked.connect(self._restore)
        self.restore_button.setVisible(False)
        suggestions_layout.addWidget(self.restore_button, 0, Qt.AlignmentFlag.AlignLeft)
        self.suggestions_box.setVisible(False)
        layout.addWidget(self.suggestions_box)
        self.suggestion_rows: list[_SuggestionRow] = []
        self.health_check: CameraStreamHealth | None = None
        self._problems: tuple[Problem, ...] = ()
        #: In a list of many cameras: say less until Details are open.
        self.brief = False
        #: Problems left out of the card; fills the open Details.
        self._more = 0
        self._fill_details: Callable[[], None] | None = None
        self.stream_rows: list[_StreamRow] = []
        self.rails: list[_StreamRail] = []

    def _show_details(self, shown: bool) -> None:
        self.details_button.setArrowType(
            Qt.ArrowType.DownArrow if shown else Qt.ArrowType.RightArrow
        )
        if shown and self._fill_details is not None:
            self._fill_details()
        self.details_box.setVisible(shown)
        self._show_problems()
        self._show_hint()
        self.details_toggled.emit()

    def _show_verdict(self, verdict: CameraVerdict) -> None:
        tone = _LEVEL_TONES[verdict.level]
        color = _COLORS[tone]
        self.setProperty("tone", tone)
        self.icon.color = color
        self.icon.update()
        self.health_badge.setText(verdict.label)
        if color != self._badge_color:  # a new sheet lays the card out again
            self._badge_color = color
            self.health_badge.setStyleSheet(_chip_style(color))
        self.health_badge.setAccessibleName(f"Camera health: {verdict.label}")
        self._problems = verdict.problems
        self._show_problems()

    def _show_problems(self) -> None:
        """Each problem with what it means and what to do; in a list of many
        cameras (``brief``) only what it is, until Details are open."""
        details = self.details_button.isChecked()
        shown = self._problems if details else self._problems[:_PROBLEMS_SHOWN]
        while len(self.problems) > len(shown):
            widget = self.problems.pop()
            self.problems_layout.removeWidget(widget)
            widget.setParent(None)
            widget.deleteLater()
        while len(self.problems) < len(shown):
            self.problems.append(_ProblemText(self.problems_box))
            self.problems_layout.addWidget(self.problems[-1])
        for widget, problem in zip(self.problems, shown, strict=True):
            widget.show_problem(problem, details or not self.brief)
        self.problems_box.setVisible(bool(shown))
        self._more = len(self._problems) - len(shown)

    def _tips(self) -> int:
        store, check = self.dismissals, self.health_check
        if check is None or (store is not None and not store.loaded):
            return 0
        dismissed = store.dismissed(self.camera_id) if store is not None else frozenset()
        return len(visible_suggestions(check, dismissed)[0])

    def _show_hint(self) -> None:
        """What else Details holds; nothing while they are open."""
        parts = []
        if self._more > 0:
            parts.append(f"{self._more} more thing{'' if self._more == 1 else 's'} to look at")
        try:
            tips = self._tips()
        except Exception:
            logger.debug("Optimization suggestions not counted", exc_info=True)
            tips = 0
        if tips:
            parts.append(f"{tips} optional way{'' if tips == 1 else 's'} to save space")
        if self.brief and self._problems:
            parts.insert(0, "What to do")
        text = ", ".join(parts)
        self.hint.setText(f"{text}: see Details" if text else "")
        self.hint.setVisible(bool(text) and not self.details_button.isChecked())

    def _show_health_check(self) -> None:
        """The measurements and every finding; hidden and empty when the
        backend sent no health check for this camera."""
        check = self.health_check
        self.stream_health.setText(metrics_line(check))
        self.advice.setText("\n".join(f"• {line}" for line in finding_lines(check)))
        self.stream_health.setVisible(bool(self.stream_health.text()))
        self.advice.setVisible(bool(self.advice.text()))
        self.show_suggestions()

    def show_suggestions(self) -> None:
        """The suggestions not dismissed, each with Dismiss, and "Restore
        dismissed (N)". Hidden until the dismissals are known (read in the
        background), and on any error: a suggestion is never worth a broken
        card."""
        self._show_hint()
        try:
            self._show_suggestions()
        except Exception:
            logger.debug("Optimization suggestions not shown", exc_info=True)
            self.suggestions_box.setVisible(False)

    def _show_suggestions(self) -> None:
        check = self.health_check
        store = self.dismissals
        if check is None or not check.suggestions or (store is not None and not store.loaded):
            self.suggestions_box.setVisible(False)
            return
        dismissed = store.dismissed(self.camera_id) if store is not None else frozenset()
        shown, hidden = visible_suggestions(check, dismissed)
        while len(self.suggestion_rows) > len(shown):
            row = self.suggestion_rows.pop()
            self.suggestion_layout.removeWidget(row)
            row.setParent(None)
            row.deleteLater()
        while len(self.suggestion_rows) < len(shown):
            row = _SuggestionRow(self.suggestion_list)
            row.dismissed.connect(self._dismiss)
            self.suggestion_rows.append(row)
            self.suggestion_layout.addWidget(row)
        for row, suggestion in zip(self.suggestion_rows, shown, strict=True):
            row.show_suggestion(
                suggestion.key,
                suggestion_text(suggestion),
                suggestion.summary,
                store is not None,
            )
        self.suggestion_list.setVisible(bool(shown))
        self.restore_button.setText(f"Restore dismissed ({hidden})")
        self.restore_button.setVisible(hidden > 0)
        self.suggestions_box.setVisible(bool(shown) or hidden > 0)

    def _dismiss(self, key: str) -> None:
        try:
            if self.dismissals is not None and key:
                self.dismissals.dismiss(self.camera_id, key)
        except Exception:
            logger.debug("Suggestion not dismissed", exc_info=True)
        self.show_suggestions()

    def _restore(self) -> None:
        try:
            if self.dismissals is not None:
                self.dismissals.restore(self.camera_id)
        except Exception:
            logger.debug("Suggestions not restored", exc_info=True)
        self.show_suggestions()

    def update_reading(
        self,
        name: str,
        health: dict[str, Any] | None,
        streams: list[dict[str, Any]],
        reported: bool,
        plugins: dict[str, list[dict[str, Any]]],
        desktop_decoder: str | None = None,
        restream: RestreamStatus | None = None,
        *,
        stream_health: CameraStreamHealth | None = None,
        verdict: CameraVerdict,
        brief: bool = False,
    ) -> None:
        self.brief = brief
        self.health_check = stream_health
        if self.identity.text() != name:
            self.identity.setText(name)
        self._show_verdict(verdict)
        self._show_hint()
        self._fill_details = partial(
            self._update_details, health, streams, reported, plugins, desktop_decoder, restream
        )
        if self.details_button.isChecked():
            self._fill_details()

    def _update_details(
        self,
        health: dict[str, Any] | None,
        streams: list[dict[str, Any]],
        reported: bool,
        plugins: dict[str, list[dict[str, Any]]],
        desktop_decoder: str | None,
        restream: RestreamStatus | None,
    ) -> None:
        self._show_health_check()
        state = str(health.get("state", "Not reported")) if health else "Health not reported"
        self.state.setText(f"Connection: {state.replace('_', ' ')}" if health else state)
        while len(self.stream_rows) > len(streams):
            for widget in (self.stream_rows.pop(), self.rails.pop()):
                self.branches.removeWidget(widget)
                widget.setParent(None)
                widget.deleteLater()
        for index, stream in enumerate(streams):
            if index == len(self.stream_rows):
                self.stream_rows.append(_StreamRow(self))
                self.rails.append(_StreamRail(self))
                self.branches.addWidget(self.rails[-1], index, 0)
                self.branches.addWidget(self.stream_rows[-1], index, 1)
            # A shared plugin may borrow another stream's video wall pictures
            # (a Main tile serving a plugin on Sub).
            walls = [
                str(other.get("stream"))
                for other in streams
                if other is not stream
                and ((other.get("roles") or {}).get("desktop") or other.get("always_decoded"))
            ]
            self.stream_rows[index].update_reading(
                stream,
                plugins.get(str(stream.get("stream")), []),
                desktop_decoder=desktop_decoder,
                desktop_fps=(health or {}).get("decoder_fps"),
                shared_elsewhere=_stream_name(walls[0]) if walls else None,
                restream_players=restream.camera_players(
                    str(stream.get("camera_id")), str(stream.get("stream"))
                )
                if restream
                else None,
            )
            rail = self.rails[index]
            rail.color = _COLORS[_tone(stream_state(stream))]
            rail.last = index == len(streams) - 1
            rail.update()
        self.empty.setVisible(not streams)
        self.empty.setText(
            "Stream connection details not reported by this backend."
            if not reported
            else "No stream connections reported."
        )
        readout = camera_health_readout(health, streams, reported)
        self.health_details.setToolTip(
            "Desktop decoding runs only while a desktop view needs pictures. "
            "Incoming camera FPS is shown on each stream. Render FPS and end-to-end "
            "latency appear only when measured."
        )
        self.health_details.setText(
            f"Desktop decode: {readout.decode} · Render: {readout.render} · "
            f"Frame drops (decode / render): {readout.decode_drops} / {readout.render_drops} · "
            f"End-to-end latency: {readout.latency}"
        )


class CameraDiagnostics(QWidget):
    """The cameras that need attention first, then the rest by name, a page at
    a time in up to three columns; with many cameras, a search box and filters.

    ``dismissals``: the optimization suggestions dismissed on each camera
    (the desktop's shared store, read in the background, by default)."""

    #: Whether any camera's Details are open.
    details_open = Signal(bool)

    def __init__(
        self, parent: QWidget | None = None, *, dismissals: SuggestionDismissals | None = None
    ) -> None:
        super().__init__(parent)
        #: The filter and search in use (kept over a theme change by the page).
        self.chosen = "all"
        self.page = 0
        self.dismissals = dismissals if dismissals is not None else shared_dismissals()
        # Suggestions show once the dismissals are known; until then (the
        # file is read on another thread) the rest of each card shows as usual.
        self._dismissals_timer = QTimer(self)
        self._dismissals_timer.setInterval(100)
        self._dismissals_timer.timeout.connect(self._dismissals_known)
        if not self.dismissals.loaded:
            self._dismissals_timer.start()
        self.setObjectName("cameraDiagnostics")
        self.setStyleSheet(f"""
            QWidget#cameraDiagnostics, QWidget#cameraPart {{background:transparent;}}
            QFrame#cameraDiagnostic {{background:{themed("#121824")};
                border:1px solid {themed("#273146")};
                                     border-radius:8px;}}
            QFrame#streamBranch {{background:transparent; border:none;
                                border-bottom:1px solid {themed("#273146")};}}
            QToolButton {{background:transparent; color:{themed("#a5b4c9")}; border:none;
                         padding:3px 5px; font-size:11px;}}
            QToolButton:hover {{background:{themed("#222c3d")};
                color:{themed("#f1f5f9")}; border-radius:4px;}}
            QToolButton:focus {{border:1px solid {themed("#67e8f9")};}}
        """)
        outer = QVBoxLayout(self)
        outer.setContentsMargins(0, 0, 0, 0)
        outer.setSpacing(10)
        outer.addWidget(self._build_tools())
        self.cards: dict[str, _CameraCard] = {}
        cards = _part(self)
        self.layout_ = QGridLayout(cards)
        self.layout_.setContentsMargins(0, 0, 0, 0)
        self.layout_.setSpacing(6)
        self.layout_.setAlignment(Qt.AlignmentFlag.AlignTop)
        outer.addWidget(cards)
        self.empty = _label("No cameras configured.", color="#a5b4c9")
        self.layout_.addWidget(self.empty, 0, 0)
        self.pager = Pager()
        self.pager.turned.connect(self._turn_page)
        outer.addWidget(self.pager)
        #: Every camera's verdict, name and number of suggestions, as last read.
        self.verdicts: dict[str, CameraVerdict] = {}
        self._names: dict[str, str] = {}
        self._checks: dict[str, CameraStreamHealth] = {}
        self._tips: dict[str, int] = {}
        #: The cameras on the page shown, in order.
        self._page_ids: list[str] = []
        self._order: list[str] = []
        self._columns = 0
        #: Fills a camera's card with its newest reading; the cards waiting
        #: for that, the top ones first.
        self._fill: dict[str, Callable[[], None]] = {}
        self._waiting: list[str] = []
        self._fill_timer = QTimer(self)
        self._fill_timer.setInterval(_CARD_EVERY_MS)
        self._fill_timer.timeout.connect(self._fill_some)

    # -- finding cameras --------------------------------------------------

    def _build_tools(self) -> QWidget:
        self.tools = _part(self)
        row = QHBoxLayout(self.tools)
        row.setContentsMargins(0, 0, 0, 0)
        row.setSpacing(6)
        self.search = QLineEdit()
        self.search.setPlaceholderText("Find a camera")
        self.search.setAccessibleName("Find a camera")
        self.search.setClearButtonEnabled(True)
        self.search.setMaximumWidth(260)
        self._search_timer = QTimer(self)
        self._search_timer.setSingleShot(True)
        self._search_timer.setInterval(150)
        self._search_timer.timeout.connect(self._first_page)
        self.search.textChanged.connect(lambda _text: self._search_timer.start())
        row.addWidget(self.search, 1)
        self.filters: dict[str, QPushButton] = {}
        group = QButtonGroup(self)
        for key in FILTERS:
            button = QPushButton(FILTERS[key])
            button.setCheckable(True)
            button.setChecked(key == self.chosen)
            set_button_variant(button, "secondary")
            button.clicked.connect(partial(self.choose, key))
            group.addButton(button)
            self.filters[key] = button
            row.addWidget(button)
        row.addStretch(1)
        self.tools.hide()
        return self.tools

    def choose(self, key: str, _checked: bool = True) -> None:
        """Show only the cameras of one of ``FILTERS``."""
        self.chosen = key
        self.filters[key].setChecked(True)
        self._first_page()

    def restore_view(self, other: CameraDiagnostics) -> None:
        """Take over what another list showed (it is made again for a theme)."""
        self.chosen, self.page = other.chosen, other.page
        self.filters[self.chosen].setChecked(True)
        self.search.setText(other.search.text())
        self._search_timer.stop()

    def _first_page(self) -> None:
        self._search_timer.stop()
        self.page = 0
        self._show_page(hold=False)
        self._details_toggled()

    def _turn_page(self, step: int) -> None:
        self.page += step
        self._show_page(hold=False)
        self._details_toggled()

    def _count_tips(self) -> None:
        store = self.dismissals
        self._tips = {}
        if not store.loaded:
            return
        try:
            for camera_id, check in self._checks.items():
                if check.suggestions:
                    dismissed = store.dismissed(camera_id)
                    self._tips[camera_id] = len(visible_suggestions(check, dismissed)[0])
        except Exception:
            logger.debug("Optimization suggestions not counted", exc_info=True)

    def _show_tools(self) -> None:
        many = len(self.verdicts) > _TOOLS_ABOVE
        if not many and (self.chosen != "all" or self.search.text()):
            self.chosen = "all"
            self.filters["all"].setChecked(True)
            self.search.clear()
            self._search_timer.stop()
        for key, button in self.filters.items():
            count = sum(
                matches(key, verdict.level, self._tips.get(camera_id, 0))
                for camera_id, verdict in self.verdicts.items()
            )
            text = f"{FILTERS[key]} ({count})"
            if button.text() != text:
                button.setText(text)
            button.setVisible(bool(count) or key in ("all", "attention") or key == self.chosen)
        self.tools.setVisible(many)

    def _show_page(self, *, hold: bool = True) -> None:
        """Put the cameras that belong on this page there. While someone reads
        a camera's Details (``hold``), the cards stay where they are."""
        self._count_tips()
        self._show_tools()
        found = ordered(self.verdicts, self._names, self._tips, self.chosen, self.search.text())
        pages = max(1, -(-len(found) // PAGE_SIZE))
        self.page = min(max(self.page, 0), pages - 1)
        start = self.page * PAGE_SIZE
        ids = found[start : start + PAGE_SIZE]
        if hold and any(card.details_button.isChecked() for card in self.cards.values()):
            stay = [camera_id for camera_id in self._page_ids if camera_id in self.verdicts]
            ids = (stay + [camera_id for camera_id in ids if camera_id not in stay])[:PAGE_SIZE]
        self._page_ids = ids
        wanted = set(ids)
        for camera_id in set(self.cards) - wanted:
            card = self.cards.pop(camera_id)
            self.layout_.removeWidget(card)
            card.setParent(None)
            card.deleteLater()
        self.empty.setText("No camera matches." if self.verdicts else "No cameras configured.")
        self.empty.setVisible(not ids)
        self.pager.label.setText(f"{start + 1}–{start + len(ids)} of {len(found)} cameras")
        self.pager.show_page(self.page, pages)
        self.pager.setVisible(pages > 1)
        # One still waiting keeps its turn, now for this reading: a reading
        # every 2 s must not start over at the top each time.
        self._waiting = [camera_id for camera_id in self._waiting if camera_id in wanted]
        waiting = set(self._waiting)
        self._waiting += [camera_id for camera_id in ids if camera_id not in waiting]
        self._fill_cards(_CARDS_AT_ONCE)

    def _arrange(self) -> None:
        columns = 3 if self.width() >= 1020 else 2 if self.width() >= 680 else 1
        columns = max(1, min(columns, len(self.verdicts)))
        order = [camera_id for camera_id in self._page_ids if camera_id in self.cards]
        if columns == self._columns and order == self._order:
            return
        # Cards added below the others leave those where they are.
        kept = len(self._order) if columns == self._columns else 0
        if order[:kept] != self._order[:kept]:
            kept = 0
        self._columns, self._order = columns, order
        self.layout_.removeWidget(self.empty)
        for camera_id in order[kept:]:
            self.layout_.removeWidget(self.cards[camera_id])
        for index, camera_id in enumerate(order[kept:], start=kept):
            self.layout_.addWidget(
                self.cards[camera_id], index // columns, index % columns, Qt.AlignmentFlag.AlignTop
            )
        self.layout_.addWidget(self.empty, (len(order) + columns - 1) // columns, 0)
        for column in range(3):
            self.layout_.setColumnStretch(column, 1 if column < columns else 0)
            self.layout_.setColumnMinimumWidth(column, 0)

    def resizeEvent(self, event: QResizeEvent) -> None:
        super().resizeEvent(event)
        self._arrange()

    def _dismissals_known(self) -> None:
        if not self.dismissals.loaded:
            return
        self._dismissals_timer.stop()
        for card in self.cards.values():
            card.show_suggestions()
        self._count_tips()
        self._show_tools()

    def update_snapshot(
        self,
        health: list[dict[str, Any]],
        streams: object,
        names: dict[str, str],
        *,
        plugin_consumers: object = None,
        decoder: object = None,
        restream: RestreamStatus | None = None,
        stream_health: object = None,
    ) -> None:
        """Merge measured sources; plugin names are desktop-only active binding reports.

        ``decoder``: what decodes the video wall (``video_acceleration.label``).
        ``stream_health``: the backend's stream health check (``stream_health``),
        parsed fail-closed; ``None`` (an older backend) shows none."""
        by_health = {str(row["camera_id"]): row for row in health if row.get("camera_id")}
        checks = parse_stream_health(stream_health)
        by_stream: dict[str, list[dict[str, Any]]] = {}
        if isinstance(streams, list):
            for row in streams:
                if isinstance(row, dict) and row.get("camera_id"):
                    by_stream.setdefault(str(row["camera_id"]), []).append(row)
        by_plugin: dict[str, dict[str, list[dict[str, Any]]]] = {}
        if isinstance(plugin_consumers, list):
            for row in plugin_consumers:
                if not isinstance(row, dict) or not isinstance(row.get("name"), str):
                    continue
                if row["name"].strip():
                    by_plugin.setdefault(str(row.get("camera_id")), {}).setdefault(
                        str(row.get("stream")), []
                    ).append(row)
        ids = set(names) | set(by_health) | set(by_stream)
        reported = isinstance(streams, list)
        shown_decoder = decoder if isinstance(decoder, str) and decoder else None
        self._names, self._checks = dict(names), checks
        self.verdicts = {
            camera_id: camera_verdict(
                by_health.get(camera_id, {}).get("state"), checks.get(camera_id)
            )
            for camera_id in ids
        }

        def fill(camera_id: str) -> None:
            if camera_id not in self.cards:
                card = _CameraCard(self, camera_id, self.dismissals)
                card.details_toggled.connect(self._details_toggled)
                self.cards[camera_id] = card
            self.cards[camera_id].update_reading(
                names.get(camera_id, camera_id),
                by_health.get(camera_id),
                by_stream.get(camera_id, []),
                reported,
                by_plugin.get(camera_id, {}),
                shown_decoder,
                restream,
                stream_health=checks.get(camera_id),
                verdict=self.verdicts[camera_id],
                brief=len(ids) > _TOOLS_ABOVE,
            )

        self._fill = {camera_id: partial(fill, camera_id) for camera_id in ids}
        self._show_page()

    def _details_toggled(self) -> None:
        self.details_open.emit(any(card.details_button.isChecked() for card in self.cards.values()))

    def _fill_some(self) -> None:
        """As many cards as fit in one short turn: a new card takes all of
        it, dozens fit when only their values change."""
        started = time.monotonic()
        count = 0
        while count < len(self._waiting) and time.monotonic() - started < _CARDS_TURN_S:
            self._fill[self._waiting[count]]()
            count += 1
        self._filled(count)

    def _fill_cards(self, count: int) -> None:
        for camera_id in self._waiting[:count]:
            self._fill[camera_id]()
        self._filled(count)

    def _filled(self, count: int) -> None:
        del self._waiting[:count]
        self._arrange()
        if not self._waiting:
            self._fill_timer.stop()
        elif self.isVisible() and not self._fill_timer.isActive():
            self._fill_timer.start()

    def showEvent(self, event: QShowEvent) -> None:
        super().showEvent(event)
        if self._waiting:
            self._fill_timer.start()

    def hideEvent(self, event: QHideEvent) -> None:
        self._fill_timer.stop()  # nobody looks: go on when shown again
        super().hideEvent(event)
