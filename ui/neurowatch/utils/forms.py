"""Layout helpers for forms."""

from __future__ import annotations

from collections.abc import Callable

from PySide6.QtCore import QEvent, QModelIndex, QPersistentModelIndex, QSize, Qt
from PySide6.QtGui import QHelpEvent, QPainter, QPaintEvent, QResizeEvent
from PySide6.QtWidgets import (
    QCheckBox,
    QFormLayout,
    QLabel,
    QListView,
    QListWidget,
    QSizePolicy,
    QSpacerItem,
    QStackedWidget,
    QStyle,
    QStyledItemDelegate,
    QStyleOption,
    QStyleOptionViewItem,
    QToolTip,
    QWidget,
)

#: Between a label and its field in forms lined up with each other.
_LABEL_GAP = 12
#: What the theme keeps free around a list row's text.
_ROW_PADDING = 24


def align_labels(*forms: QFormLayout) -> None:
    """Give the labels of ``forms`` one width, so the fields of forms shown
    under each other start at the same place. Call it once the dialog has its
    theme: the width follows the label's font."""
    labels: list[QLabel] = []
    for form in forms:
        for row in range(form.rowCount()):
            item = form.itemAt(row, QFormLayout.ItemRole.LabelRole)
            label = item.widget() if item is not None else None
            if isinstance(label, QLabel):
                label.ensurePolished()
                labels.append(label)
    width = max((label.sizeHint().width() for label in labels), default=0)
    for label in labels:
        label.setMinimumWidth(width)
    # The style's own gap differs with what holds the form.
    for form in forms:
        form.setHorizontalSpacing(_LABEL_GAP)


class _WrappedRows(QStyledItemDelegate):
    """Rows as tall as their text wrapped to the list's width. Qt's own rows
    take the text's height unwrapped, and end a long line in "…"."""

    def __init__(self, view: QListWidget) -> None:
        super().__init__(view)
        self._view = view

    def sizeHint(
        self, option: QStyleOptionViewItem, index: QModelIndex | QPersistentModelIndex
    ) -> QSize:
        option.rect.setWidth(self._view.viewport().width() - _ROW_PADDING)
        size = super().sizeHint(option, index)
        size.setWidth(min(size.width(), self._view.viewport().width()))
        return size


def wrap_rows(view: QListWidget) -> None:
    """Show each row's whole text on as many lines as it needs, never a
    sideways scroll bar."""
    view.setWordWrap(True)
    view.setResizeMode(QListView.ResizeMode.Adjust)
    view.setHorizontalScrollBarPolicy(Qt.ScrollBarPolicy.ScrollBarAlwaysOff)
    view.setItemDelegate(_WrappedRows(view))


def name_box(name: str, widest: int = 170, parent: QWidget | None = None) -> QCheckBox:
    """A tick box named after a camera. A long name ends in "…" (its tooltip
    has all of it) and never makes the window wider."""
    box = QCheckBox(parent)
    shown = box.fontMetrics().elidedText(name, Qt.TextElideMode.ElideRight, widest)
    box.setText(shown)
    box.setAccessibleName(name)
    if shown != name:
        box.setToolTip(name)
    return box


class ShortLabel(QLabel):
    """One line that never widens its window: text without room ends in "…"
    (or keeps both ends, for a path) and its tooltip has all of it."""

    def __init__(
        self,
        elide: Qt.TextElideMode = Qt.TextElideMode.ElideRight,
        parent: QWidget | None = None,
    ) -> None:
        super().__init__(parent)
        self._elide = elide
        self.setTextFormat(Qt.TextFormat.PlainText)
        self.setSizePolicy(QSizePolicy.Policy.Ignored, QSizePolicy.Policy.Preferred)

    def shown_text(self) -> str:
        """The text as it fits now."""
        return self.fontMetrics().elidedText(self.text(), self._elide, self.contentsRect().width())

    def event(self, event: QEvent) -> bool:
        if (
            isinstance(event, QHelpEvent)
            and event.type() == QEvent.Type.ToolTip
            and not self.toolTip()
        ):
            if self.shown_text() != self.text():
                QToolTip.showText(event.globalPos(), self.text(), self)
                return True
        return super().event(event)

    def paintEvent(self, _event: QPaintEvent) -> None:
        painter = QPainter(self)
        option = QStyleOption()
        option.initFrom(self)
        self.style().drawPrimitive(QStyle.PrimitiveElement.PE_Widget, option, painter, self)
        self.style().drawItemText(
            painter,
            self.contentsRect(),
            int(self.alignment()),
            self.palette(),
            self.isEnabled(),
            self.shown_text(),
            self.foregroundRole(),
        )


class StatusLine(QLabel):
    """A wrapped line of text that takes no room while it has nothing to say."""

    def __init__(self) -> None:
        super().__init__()
        self.setWordWrap(True)
        self.hide()

    def setText(self, text: str) -> None:  # noqa: N802
        super().setText(text)
        # Before it is in a window, showing it would open one of its own.
        if self.parentWidget() is not None or not text:
            self.setVisible(bool(text))


class WholeLabel(QLabel):
    """Wrapped text that always has the height it needs: a crowded layout
    squeezes a plain wrapped label and cuts its last line."""

    def __init__(self, text: str = "") -> None:
        super().__init__(text)
        self.setWordWrap(True)

    def setText(self, text: str) -> None:  # noqa: N802
        super().setText(text)
        self._keep_height()

    def resizeEvent(self, event: QResizeEvent) -> None:
        super().resizeEvent(event)
        self._keep_height()

    def _keep_height(self) -> None:
        # Only a changed height: setting one lays the window out again.
        height = self.heightForWidth(self.width())
        if height != self.minimumHeight():
            self.setMinimumHeight(height)


class PageGap(QSpacerItem):
    """What the shown page of ``stack`` is shorter than its tallest one. Put
    it last in the layout: changing the page then neither moves the window nor
    leaves an empty space between the page and what follows it."""

    def __init__(self, stack: QStackedWidget) -> None:
        super().__init__(0, 0, QSizePolicy.Policy.Minimum, QSizePolicy.Policy.Expanding)
        self._stack = stack
        stack.currentChanged.connect(lambda _index: self._sync())
        self._sync()

    def _pages(self) -> list[QWidget]:
        pages = (self._stack.widget(index) for index in range(self._stack.count()))
        return [page for page in pages if page is not None]

    def _sync(self) -> None:
        """Only the shown page asks its stack for height."""
        shown = self._stack.currentWidget()
        for page in self._pages():
            policy = page.sizePolicy()
            policy.setVerticalPolicy(
                QSizePolicy.Policy.Preferred if page is shown else QSizePolicy.Policy.Ignored
            )
            page.setSizePolicy(policy)

    def _missing(self, height: Callable[[QWidget], int]) -> QSize:
        shown = self._stack.currentWidget()
        tallest = max((height(page) for page in self._pages()), default=0)
        return QSize(0, tallest - (height(shown) if shown is not None else 0))

    def sizeHint(self) -> QSize:
        return self._missing(lambda page: page.sizeHint().height())

    def minimumSize(self) -> QSize:  # noqa: N802
        return self._missing(lambda page: page.minimumSizeHint().height())
