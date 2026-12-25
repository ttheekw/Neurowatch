"""Building blocks for settings pages: titled cards, segmented choices and
option cards. Styled by the dialog theme (``settingsCard``, ``segmented``,
``optionCard``)."""

from __future__ import annotations

from collections.abc import Iterable

from PySide6.QtCore import QPointF, QSize, Qt, QVariantAnimation, Signal
from PySide6.QtGui import (
    QColor,
    QIcon,
    QMouseEvent,
    QPainter,
    QPaintEvent,
    QPen,
    QPixmap,
    QResizeEvent,
)
from PySide6.QtWidgets import (
    QButtonGroup,
    QCheckBox,
    QFormLayout,
    QFrame,
    QHBoxLayout,
    QLabel,
    QListWidget,
    QListWidgetItem,
    QPushButton,
    QSizePolicy,
    QTabWidget,
    QVBoxLayout,
    QWidget,
)

from neurowatch.theme import active_colors, set_label_role
from neurowatch.utils.reveal import in_one_step, reveal


def settings_card(
    title: str, subtitle: str = "", parent: QWidget | None = None
) -> tuple[QFrame, QVBoxLayout, QHBoxLayout]:
    """A titled card: returns it, its body layout and its heading row (for
    a button beside the title)."""
    card = QFrame(parent)
    card.setObjectName("settingsCard")
    layout = QVBoxLayout(card)
    layout.setContentsMargins(16, 14, 16, 16)
    layout.setSpacing(10)
    heading = QHBoxLayout()
    heading.setSpacing(8)
    titles = QVBoxLayout()
    titles.setSpacing(2)
    label = QLabel(title)
    label.setObjectName("cardTitle")
    titles.addWidget(label)
    if subtitle:
        hint = QLabel(subtitle)
        hint.setWordWrap(True)
        set_label_role(hint, "hint")
        titles.addWidget(hint)
    heading.addLayout(titles, 1)
    layout.addLayout(heading)
    return card, layout, heading


def settings_form(card: QVBoxLayout) -> QFormLayout:
    """The labels and fields of a card (``card``: its body layout)."""
    form = QFormLayout()
    form.setHorizontalSpacing(12)
    form.setVerticalSpacing(10)
    form.setFieldGrowthPolicy(QFormLayout.FieldGrowthPolicy.ExpandingFieldsGrow)
    card.addLayout(form)
    return form


class SectionMenu(QListWidget):
    """The Settings window's side menu, for the pages of a ``QTabWidget``
    whose tab bar it replaces. It lists tabs added later too."""

    ROW_HEIGHT = 38

    def __init__(self, tabs: QTabWidget, name: str, parent: QWidget | None = None) -> None:
        super().__init__(parent)
        self.setObjectName("settingsNav")
        self.setAccessibleName(name)
        self._tabs = tabs
        tabs.setObjectName("sectionPages")
        tabs.tabBar().hide()
        tabs.currentChanged.connect(self._follow)
        self.currentRowChanged.connect(self._open)

    def add_page(self, page: QWidget, title: str) -> int:
        """Add a page at the end; returns its index."""
        index = self._tabs.addTab(page, title)
        self._tabs.tabBar().hide()  # adding a tab can show it again
        item = QListWidgetItem(title)
        item.setSizeHint(QSize(0, self.ROW_HEIGHT))
        self.addItem(item)
        self._follow(self._tabs.currentIndex())
        return index

    def _follow(self, index: int) -> None:
        if index != self.currentRow():
            self.setCurrentRow(index)

    def _open(self, row: int) -> None:
        if 0 <= row < self._tabs.count():
            self._tabs.setCurrentIndex(row)


class Chevron(QWidget):
    """The arrow of something that opens: down while closed, up while open,
    turning between them."""

    TURN_MS = 160

    def __init__(self, parent: QWidget | None = None) -> None:
        super().__init__(parent)
        self.setFixedSize(16, 16)
        self.setAttribute(Qt.WidgetAttribute.WA_TransparentForMouseEvents, True)
        self._angle = 0.0
        self._turn = QVariantAnimation(self)
        self._turn.setDuration(self.TURN_MS)
        self._turn.valueChanged.connect(self._turned)

    def set_open(self, on: bool) -> None:
        self._turn.stop()
        target = 180.0 if on else 0.0
        if not self.isVisible():
            self._turned(target)
            return
        self._turn.setStartValue(self._angle)
        self._turn.setEndValue(target)
        self._turn.start()

    def _turned(self, angle: object) -> None:
        self._angle = float(angle)  # type: ignore[arg-type]
        self.update()

    def paintEvent(self, event: QPaintEvent) -> None:
        painter = QPainter(self)
        paint_chevron(painter, self.width(), self._angle, active_colors().text_muted)
        painter.end()


def paint_chevron(painter: QPainter, size: int, angle: float, color: str) -> None:
    painter.setRenderHint(QPainter.RenderHint.Antialiasing)
    pen = QPen(QColor(color), 1.8)
    pen.setCapStyle(Qt.PenCapStyle.RoundCap)
    pen.setJoinStyle(Qt.PenJoinStyle.RoundJoin)
    painter.setPen(pen)
    painter.translate(size / 2, size / 2)
    painter.rotate(angle)
    painter.drawPolyline([QPointF(-4, -2), QPointF(0, 2), QPointF(4, -2)])


def chevron_icon(is_open: bool) -> QIcon:
    """The same arrow for a small button."""
    pixmap = QPixmap(48, 48)
    pixmap.setDevicePixelRatio(3)
    pixmap.fill(Qt.GlobalColor.transparent)
    painter = QPainter(pixmap)
    paint_chevron(painter, 16, 180 if is_open else 0, active_colors().text_muted)
    painter.end()
    return QIcon(pixmap)


class ElidedLabel(QLabel):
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


class Fold(QFrame):
    """A section that opens from its heading. Closed, its heading still says
    what is inside (``about``: "Ends after · Minimum duration") and whether
    any of it was changed (``set_summary``). Opened by the user, it scrolls
    into view. ``card`` draws it as a settings card, else as a part of one."""

    toggled = Signal(bool)

    def __init__(
        self,
        title: str,
        *,
        card: bool = True,
        about: str = "",
        parent: QWidget | None = None,
    ) -> None:
        super().__init__(parent)
        self.setObjectName("foldCard" if card else "foldPart")
        layout = QVBoxLayout(self)
        layout.setContentsMargins(1, 1, 1, 1)
        layout.setSpacing(0)
        self.header = QPushButton()
        self.header.setObjectName("foldHeader")
        self.header.setCheckable(True)
        self.header.setCursor(Qt.CursorShape.PointingHandCursor)
        row = QHBoxLayout(self.header)
        row.setContentsMargins(16, 6, 14, 6)
        row.setSpacing(12)
        self._arrow = Chevron()
        self._title = QLabel(title)
        self._title.setObjectName("cardTitle" if card else "foldTitle")
        self._about = ElidedLabel()
        set_label_role(self._about, "hint")
        self._summary = QLabel()
        self._summary.setObjectName("foldSummary")
        titles = QVBoxLayout()
        titles.setSpacing(1)
        titles.addStretch(1)
        titles.addWidget(self._title)
        titles.addWidget(self._about)
        titles.addStretch(1)
        self.set_about(about)
        row.addLayout(titles, 1)
        row.addWidget(self._summary, 0, Qt.AlignmentFlag.AlignVCenter)
        row.addWidget(self._arrow)
        for label in (self._title, self._about, self._summary):
            label.setAttribute(Qt.WidgetAttribute.WA_TransparentForMouseEvents, True)
        layout.addWidget(self.header)
        self._content = QFrame()
        self._content.setObjectName("foldContent")
        self.body = QVBoxLayout(self._content)
        self.body.setContentsMargins(16, 14, 16, 16)
        self.body.setSpacing(12)
        self._content.hide()
        layout.addWidget(self._content)
        self.header.toggled.connect(self._toggle)
        self.header.clicked.connect(self._clicked)
        self.set_summary("")

    @property
    def is_open(self) -> bool:
        return self.header.isChecked()

    def set_open(self, on: bool) -> None:
        self.header.setChecked(on)

    def about(self) -> str:
        return self._about.full_text()

    def set_about(self, text: str) -> None:
        self._about.set_full_text(text)
        self._about.setVisible(bool(text))
        about = "true" if text else "false"
        if self.header.property("about") != about:
            # The stylesheet gives the heading its height.
            self.header.setProperty("about", about)
            self.header.style().unpolish(self.header)
            self.header.style().polish(self.header)

    def summary(self) -> str:
        return self._summary.text()

    def set_summary(self, text: str) -> None:
        self._summary.setText(text)
        self._summary.setVisible(bool(text))
        changed = "true" if text.startswith("Changed") else "false"
        if self._summary.property("changed") != changed:
            self._summary.setProperty("changed", changed)
            self._summary.style().unpolish(self._summary)
            self._summary.style().polish(self._summary)
        parts = (self._title.text(), text)
        self.header.setAccessibleName(". ".join(p for p in parts if p))

    def _toggle(self, on: bool) -> None:
        self._arrow.set_open(on)
        with in_one_step(self):
            self._content.setVisible(on)
            self.toggled.emit(on)

    def _clicked(self, on: bool) -> None:
        if on:
            reveal(self)


class Segmented(QWidget):
    """One choice of a few, as joined buttons."""

    changed = Signal(object)

    def __init__(
        self, options: Iterable[tuple[str, object]], parent: QWidget | None = None
    ) -> None:
        super().__init__(parent)
        self.setObjectName("segmented")
        layout = QHBoxLayout(self)
        layout.setContentsMargins(0, 0, 0, 0)
        layout.setSpacing(0)
        self._group = QButtonGroup(self)
        self._group.setExclusive(True)
        self._values: list[object] = []
        options = list(options)
        for index, (text, value) in enumerate(options):
            button = QPushButton(text)
            button.setCheckable(True)
            button.setFocusPolicy(Qt.FocusPolicy.TabFocus)
            button.setProperty(
                "segment",
                "only"
                if len(options) == 1
                else "first"
                if index == 0
                else "last"
                if index == len(options) - 1
                else "middle",
            )
            self._group.addButton(button, index)
            self._values.append(value)
            layout.addWidget(button)
        layout.addStretch(1)
        self._group.idToggled.connect(self._toggled)
        if self._values:
            self.set_value(self._values[0])

    def buttons(self) -> list[QPushButton]:
        return [b for b in self._group.buttons() if isinstance(b, QPushButton)]

    def value(self) -> object:
        index = self._group.checkedId()
        return self._values[index] if 0 <= index < len(self._values) else None

    def set_value(self, value: object) -> None:
        if value in self._values:
            button = self._group.button(self._values.index(value))
            if button is not None:
                button.setChecked(True)

    def _toggled(self, index: int, checked: bool) -> None:
        if checked:
            self.changed.emit(self._values[index])


class OptionCard(QFrame):
    """A checkable card: a checkbox with a description and a status line.
    Clicking anywhere on the card toggles it."""

    def __init__(self, text: str, description: str, parent: QWidget | None = None) -> None:
        super().__init__(parent)
        self.setObjectName("optionCard")
        self.setCursor(Qt.CursorShape.PointingHandCursor)
        layout = QVBoxLayout(self)
        layout.setContentsMargins(14, 12, 14, 12)
        layout.setSpacing(6)
        self.checkbox = QCheckBox(text)
        layout.addWidget(self.checkbox)
        self.description = QLabel(description)
        self.description.setWordWrap(True)
        set_label_role(self.description, "hint")
        layout.addWidget(self.description)
        self.status = QLabel()
        self.status.setWordWrap(True)
        self.status.hide()
        layout.addWidget(self.status)
        layout.addStretch(1)
        self.checkbox.toggled.connect(self._sync)
        self._sync(self.checkbox.isChecked())

    def set_status(self, text: str, tone: str = "muted") -> None:
        self.status.setText(text)
        self.status.setProperty("tone", tone)
        self.status.style().unpolish(self.status)
        self.status.style().polish(self.status)
        self.status.setVisible(bool(text))

    def mouseReleaseEvent(self, event: QMouseEvent) -> None:
        if event.button() == Qt.MouseButton.LeftButton and self.isEnabled():
            self.checkbox.toggle()
        super().mouseReleaseEvent(event)

    def _sync(self, checked: bool) -> None:
        self.setProperty("checked", "true" if checked else "false")
        self.style().unpolish(self)
        self.style().polish(self)
