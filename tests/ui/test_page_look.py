"""Pages and windows look like the rest of the app, in both themes.

Restreaming once had no style at all, Diagnostics kept the dark colours in the
light theme, and the Users window's tabs did not fit it.
"""

from __future__ import annotations

from collections.abc import Iterator

import pytest
from PySide6.QtCore import QEvent
from PySide6.QtGui import QColor, QIcon, QPixmap
from PySide6.QtWidgets import (
    QApplication,
    QDialogButtonBox,
    QLabel,
    QScrollArea,
    QTabWidget,
    QWidget,
)

from neurowatch import theme
from neurowatch.dialogs.alert_editors import RuleDialog
from neurowatch.models.alerts import Rule
from neurowatch.widgets.form_parts import SectionMenu
from neurowatch.widgets.performance_page import PerformancePage
from neurowatch.widgets.restream_page import RestreamPage
from neurowatch.widgets.status_bar_widget import StatusBarWidget


@pytest.fixture
def use_theme(qapp: QApplication) -> Iterator[object]:
    # Dialogs that earlier tests closed wait for an event loop to delete them;
    # a theme change would restyle every one of them (seconds each).
    QApplication.sendPostedEvents(None, QEvent.Type.DeferredDelete)
    sheet, previous = qapp.styleSheet(), qapp.property("nwThemeStylesheet")
    yield lambda name: theme.apply_app_theme(qapp, name)
    theme.apply_app_theme(qapp, "dark")
    qapp.setStyleSheet(sheet)
    qapp.setProperty("nwThemeStylesheet", previous)


def _shown(qtbot, page: QWidget, width: int = 1100) -> QWidget:
    """``page`` inside a root painted black, as the main window's is."""
    root = QWidget()
    qtbot.addWidget(root)
    root.setStyleSheet("background-color: #000000;")
    page.setParent(root)
    root.resize(width, 800)
    page.setGeometry(0, 0, width, 800)
    root.show()
    QApplication.processEvents()
    return root


def _page(kind: str) -> QWidget:
    if kind == "restream":
        return RestreamPage(rpc=lambda *_a: {}, can_edit=lambda: True)
    return PerformancePage(client_factory=lambda: None)


@pytest.mark.parametrize("kind", ["restream", "diagnostics"])
@pytest.mark.parametrize("name", ["dark", "light"])
def test_a_page_has_the_themes_background_and_cards(qtbot, use_theme, kind, name) -> None:
    use_theme(name)
    page = _page(kind)
    root = _shown(qtbot, page)
    assert root.isVisible()
    c = theme.form_colors(name)
    image = page.grab().toImage()
    assert image.pixelColor(4, 4) == QColor(c.window)
    card = next(w for w in page.findChildren(QWidget, "settingsCard") if w.isVisible())
    assert card.grab().toImage().pixelColor(card.width() // 2, 6) == QColor(c.surface_raised)
    # A label shows the card behind it, not a block of the window's colour.
    label = next(w for w in card.findChildren(QLabel) if w.objectName() == "cardTitle")
    corner = label.mapTo(page, label.rect().topRight())
    assert image.pixelColor(corner.x() - 1, corner.y()) == QColor(c.surface_raised)


@pytest.mark.parametrize("kind", ["restream", "diagnostics"])
def test_a_page_follows_a_theme_change(qtbot, use_theme, kind) -> None:
    use_theme("dark")
    page = _page(kind)
    root = _shown(qtbot, page)
    assert root.isVisible()
    use_theme("light")
    window = QColor(theme.form_colors("light").window)
    qtbot.waitUntil(lambda: page.grab().toImage().pixelColor(4, 4) == window)


def test_restreaming_uses_a_wide_window_without_stretching_a_narrow_one(qtbot) -> None:
    page = RestreamPage(rpc=lambda *_a: {}, can_edit=lambda: True)
    root = _shown(qtbot, page)
    assert page._streams_column.y() > page._settings_column.y()
    assert page.host_edit.width() == 320
    root.resize(2400, 800)
    page.setGeometry(0, 0, 2400, 800)
    QApplication.processEvents()
    assert page._streams_column.y() == page._settings_column.y()
    assert page._streams_column.x() > 1000
    assert page.host_edit.width() == 320


def test_a_button_box_has_no_desktop_icons_or_underlined_letters(qtbot) -> None:
    box = QDialogButtonBox(QDialogButtonBox.StandardButton.Close)
    qtbot.addWidget(box)
    close = box.button(QDialogButtonBox.StandardButton.Close)
    picture = QPixmap(16, 16)
    picture.fill(QColor("red"))
    close.setIcon(QIcon(picture))
    close.setText("&Close")
    theme.style_button_box(box)
    assert close.icon().isNull()
    assert close.text() == "Close"


def test_a_section_menu_opens_pages_also_those_added_later(qtbot) -> None:
    tabs = QTabWidget()
    menu = SectionMenu(tabs, "Sections")
    for widget in (tabs, menu):
        qtbot.addWidget(widget)
        widget.show()
    menu.add_page(QWidget(), "First")
    assert menu.currentRow() == 0
    menu.add_page(QWidget(), "Second")
    assert not tabs.tabBar().isVisible()
    menu.setCurrentRow(1)
    assert tabs.currentIndex() == 1
    tabs.setCurrentIndex(0)
    assert menu.currentRow() == 0


def test_the_alert_rule_window_is_not_cut_off_sideways(qtbot) -> None:
    rule = Rule(id="r", name="Night", kinds=["camera_offline"], channels=[])
    dialog = RuleDialog(rule, [("cam-1", "Front Door")], [])
    qtbot.addWidget(dialog)
    dialog.show()
    QApplication.processEvents()
    scroll = dialog.findChildren(QScrollArea)[0]
    assert scroll.horizontalScrollBar().maximum() == 0


def test_the_status_bar_has_no_strip_of_the_windows_colour(qtbot) -> None:
    bar = StatusBarWidget()
    root = _shown(qtbot, bar)
    root.setStyleSheet("background-color: #ffffff;")
    QApplication.processEvents()
    middle = bar._spacer.geometry().center()
    assert bar.grab().toImage().pixelColor(middle).lightness() < 60
