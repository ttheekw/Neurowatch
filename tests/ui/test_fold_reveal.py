"""Opening a folded part of a settings form scrolls it into view."""

from __future__ import annotations

from PySide6.QtCore import QEvent, QObject, QPoint, Qt
from PySide6.QtWidgets import QAbstractSlider, QFrame, QLabel, QScrollArea, QVBoxLayout, QWidget

from neurowatch.utils.reveal import (
    DURATION_MS,
    MARGIN,
    keep_scroll_bar_space,
    reveal,
    scroll_target,
)
from neurowatch.widgets.choice_list import FieldGrid
from neurowatch.widgets.form_parts import Fold


def test_it_scrolls_no_further_than_needed_and_keeps_the_top_in_view():
    assert scroll_target(100, 400, top=150, height=200) == 100  # in view already
    assert scroll_target(0, 400, top=380, height=100) == 380 + 100 + MARGIN - 400
    assert scroll_target(0, 400, top=380, height=900) == 380 - MARGIN  # taller: its top
    assert scroll_target(500, 400, top=200, height=100) == 200 - MARGIN  # above


def _page(qtbot) -> tuple[QScrollArea, Fold]:
    area = QScrollArea()
    qtbot.addWidget(area)
    area.setWidgetResizable(True)
    page = QWidget()
    layout = QVBoxLayout(page)
    above = QFrame()
    above.setFixedHeight(360)
    layout.addWidget(above)
    fold = Fold("Event timing", about="Ends after")
    content = QLabel("Ends after")
    content.setFixedHeight(200)
    fold.body.addWidget(content)
    layout.addWidget(fold)
    area.setWidget(page)
    area.resize(500, 430)
    area.show()
    qtbot.waitExposed(area)
    return area, fold


def test_a_section_the_user_opens_is_scrolled_into_view(qtbot):
    area, fold = _page(qtbot)

    def bottom() -> int:
        return fold.mapTo(area.viewport(), QPoint(0, fold.height())).y()

    qtbot.mouseClick(fold.header, Qt.MouseButton.LeftButton)
    assert fold.is_open
    qtbot.waitUntil(
        lambda: area.verticalScrollBar().value() > 0 and bottom() <= area.viewport().height(),
        timeout=3000,
    )
    assert fold.mapTo(area.viewport(), QPoint(0, 0)).y() >= 0


def test_the_user_can_scroll_after_a_section_was_shown(qtbot):
    """The scroll bar kept calling an animation Qt had deleted: every wheel
    step after the first opened section raised RuntimeError."""
    area, fold = _page(qtbot)
    bar = area.verticalScrollBar()
    fold.set_open(True)
    with qtbot.captureExceptions() as raised:
        for _ in range(2):  # and it still scrolls the second time
            bar.setValue(0)
            reveal(fold)
            qtbot.waitUntil(lambda: bar.value() > 0, timeout=3000)
            qtbot.wait(DURATION_MS + 100)
            shown = bar.value()
            bar.triggerAction(QAbstractSlider.SliderAction.SliderSingleStepSub)
            bar.sliderPressed.emit()
            qtbot.wait(20)
            assert bar.value() < shown
    assert raised == []
    assert len(bar.children()) == 1


def test_a_section_opened_by_the_form_moves_nothing(qtbot):
    area, fold = _page(qtbot)
    fold.set_open(True)
    qtbot.wait(300)
    assert area.verticalScrollBar().value() == 0


def test_the_heading_says_what_is_inside_and_whether_it_was_changed(qtbot):
    _area, fold = _page(qtbot)
    fold.set_summary("Changed: Ends after")
    assert fold.about() == "Ends after"
    assert fold.header.accessibleName() == "Event timing. Changed: Ends after"


def test_a_section_opens_and_closes_in_one_step(qtbot):
    """It was painted too tall first, then at its height: all that is below
    it jumped twice, which showed as a flicker."""
    area, fold = _page(qtbot)
    grid = FieldGrid(cell_width=100, max_columns=2)
    for index in range(4):
        text = QLabel(f"Setting {index}: " + "what it does, in a wrapped line. " * 4)
        text.setWordWrap(True)
        grid.add(text)
    fold.body.addWidget(grid)
    below = QLabel("Below")
    area.widget().layout().addWidget(below)
    qtbot.wait(50)
    painted: list[tuple[int, int]] = []

    class Paints(QObject):
        def eventFilter(self, watched, event):  # noqa: N802
            if event.type() == QEvent.Type.Paint:
                painted.append((fold.height(), below.mapTo(area.widget(), QPoint()).y()))
            return False

    paints = Paints()
    area.viewport().installEventFilter(paints)
    fold.installEventFilter(paints)
    closed = fold.height()
    for on in (True, False):
        painted.clear()
        fold.set_open(on)
        qtbot.wait(100)
        assert len(set(painted)) == 1, painted
        assert (fold.height() > closed) is on
    assert area.updatesEnabled()


def test_the_page_keeps_its_width_when_it_starts_to_scroll(qtbot):
    area, fold = _page(qtbot)
    keep_scroll_bar_space(area)
    area.resize(500, 500)
    qtbot.wait(50)
    bar = area.verticalScrollBar()
    width = area.widget().width()
    assert bar.maximum() == 0 and not bar.isEnabled()
    fold.set_open(True)
    qtbot.wait(50)
    assert bar.maximum() > 0 and bar.isEnabled()
    assert area.widget().width() == width
