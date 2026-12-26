"""Labels and tooltips show their text as written.

Qt guesses the format of a label's or tooltip's text: anything that looks like
HTML is rendered as rich text. Names shown in the app come from outside it
(cameras found on the network, a linked portal, plugins, error text), and rich
text reads local files: a name of `<img src="/dev/zero">` used all the memory
and ended the app. `install` turns the guess off for the whole application; a
label that needs rich text asks for it with
`setTextFormat(Qt.TextFormat.RichText)`.
"""

from __future__ import annotations

from PySide6.QtWidgets import QApplication

#: Asked for by property, so anyone can see the application is covered.
_INSTALLED = "nwPlainText"

#: Qt applies it to every label still on its guess when it first styles it,
#: which is before it measures or paints the text. Tooltips are labels too, by
#: another name. A style rule and not an event filter: a filter written in
#: Python ran for every event of every widget, a third of the time a settings
#: window took to open, with the video wall standing still meanwhile.
RULE = """
QLabel[textFormat="AutoText"], QToolTip[textFormat="AutoText"] {
    qproperty-textFormat: PlainText;
}
"""


def install(app: QApplication) -> None:
    """Show every label's and tooltip's text as written, from now on."""
    if RULE not in app.styleSheet():
        app.setStyleSheet(RULE + app.styleSheet())
    app.setProperty(_INSTALLED, True)
