"""What of a long list is shown, with Previous and Next."""

from __future__ import annotations

from PySide6.QtCore import Signal
from PySide6.QtWidgets import QHBoxLayout, QLabel, QPushButton, QWidget

from neurowatch.theme import set_button_variant, set_label_role


class Pager(QWidget):
    """What of a long list is shown, with Previous and Next. Hidden until
    there is more than one page."""

    turned = Signal(int)  # -1 or 1

    def __init__(self, parent: QWidget | None = None) -> None:
        super().__init__(parent)
        layout = QHBoxLayout(self)
        layout.setContentsMargins(0, 0, 0, 0)
        layout.setSpacing(8)
        self.label = QLabel()
        set_label_role(self.label, "hint")
        layout.addWidget(self.label, 1)
        self.previous = QPushButton("Previous")
        self.next = QPushButton("Next")
        for button, step in ((self.previous, -1), (self.next, 1)):
            set_button_variant(button, "secondary")
            button.clicked.connect(lambda _c=False, by=step: self.turned.emit(by))
            layout.addWidget(button)
        self.hide()

    def show_page(self, page: int, pages: int) -> None:
        self.previous.setEnabled(page > 0)
        self.next.setEnabled(page < pages - 1)
