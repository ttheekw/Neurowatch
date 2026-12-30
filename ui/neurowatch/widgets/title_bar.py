"""Custom frameless title bar — logo, tab navigation, window controls."""

from __future__ import annotations

import logging
from collections.abc import Callable

from PySide6.QtCore import QPoint, QRectF, QSize, Qt, Signal
from PySide6.QtGui import QColor, QFont, QFontMetrics, QMouseEvent, QPainter, QPaintEvent
from PySide6.QtWidgets import (
    QHBoxLayout,
    QLabel,
    QMenu,
    QPushButton,
    QSizePolicy,
    QWidget,
)

from neurowatch.models.license import LICENSE_MENU_UNKNOWN
from neurowatch.theme import app_icon, themed_menu
from neurowatch.widgets.chrome_glyphs import GlyphButton

logger = logging.getLogger(__name__)

_HEIGHT = 38
_BG = "#0e0e18"
_ACCENT = "#4e9af1"
_TEXT = "#c8c8dc"
_TAB_ACTIVE_BG = "#1a2440"
_TAB_HOVER_BG = "#1a2233"
_GLYPH = "#a0a0b8"
_GLYPH_ACTIVE = "#ffffff"
#: Logo size in the bar; every text size here is in pixels too.
_LOGO = 18


def _glyph_color(active: bool) -> str:
    return _GLYPH_ACTIVE if active else _GLYPH


# No state changes a border width, so focus or activation only changes
# colours and never shifts a label or resizes a button. Keyboard focus (mouse
# clicks do not take focus) shows as a tint and an underlined label.
_TAB_STYLE = """
QPushButton {{
    background: transparent;
    color: {fg};
    border: none;
    /* The transparent top line balances the underline: text stays centred. */
    border-top: 2px solid transparent;
    border-bottom: 2px solid {border};
    padding: 0 {right}px 0 18px;
    font-size: 13px;
}}
QPushButton:hover {{ background: {hover}; }}
QPushButton:focus {{ background: {hover}; text-decoration: underline; }}
"""
_WIN_BTN = """
QPushButton {
    background: transparent; color: #a0a0b8;
    border: none; font-size: 13px;
}
QPushButton:hover, QPushButton:focus { background: #2a2a40; color: white; }
QPushButton#close:hover, QPushButton#close:focus { background: #c0392b; color: white; }
"""
_PANELS_BTN = """
QPushButton {
    background: transparent; color: #a0a0b8;
    border: none; font-size: 12px; padding: 0 12px;
}
QPushButton:hover, QPushButton:focus { background: #2a2a40; color: white; }
"""

TABS = ("live", "playback", "events", "floorplans", "smart", "plugins", "settings")
#: Views opened from the ≡ menu rather than a tab of their own.
MENU_VIEWS = ("diagnostics", "restreaming")
#: Tab names that are not just the key capitalized.
_TAB_LABELS = {"floorplans": "Floor plans", "smart": "SMARTV"}


def tab_label(key: str) -> str:
    """The name shown on a tab."""
    return _TAB_LABELS.get(key, key.capitalize())


#: The count of new things on a tab: orange, so it is noticed from any tab.
_BADGE_BG = "#f59e0b"
_BADGE_TEXT = "#1a1206"
_BADGE_HEIGHT = 16
_TAB_PADDING = 18
_BADGE_GAP = 6
_BADGE_MOST = 99


class _TabButton(QPushButton):
    """A tab's name, with an orange count beside it while something is new."""

    def __init__(self, text: str) -> None:
        super().__init__(text)
        self.badge = 0

    def badge_text(self) -> str:
        """What the orange pill says; empty without one."""
        if self.badge <= 0:
            return ""
        return f"{_BADGE_MOST}+" if self.badge > _BADGE_MOST else str(self.badge)

    def _badge_font(self) -> QFont:
        font = QFont(self.font())
        font.setPixelSize(11)
        font.setWeight(QFont.Weight.Bold)
        return font

    def badge_width(self) -> int:
        text = self.badge_text()
        if not text:
            return 0
        return max(_BADGE_HEIGHT, QFontMetrics(self._badge_font()).horizontalAdvance(text) + 10)

    def right_padding(self) -> int:
        """Room right of the name: the pill's, while there is one."""
        width = self.badge_width()
        return _TAB_PADDING + (width + _BADGE_GAP if width else 0)

    def paintEvent(self, event: QPaintEvent) -> None:
        super().paintEvent(event)
        width = self.badge_width()
        if not width:
            return
        pill = QRectF(
            self.width() - _TAB_PADDING - width,
            (self.height() - _BADGE_HEIGHT) / 2,
            width,
            _BADGE_HEIGHT,
        )
        painter = QPainter(self)
        painter.setRenderHint(QPainter.RenderHint.Antialiasing)
        painter.setPen(Qt.PenStyle.NoPen)
        painter.setBrush(QColor(_BADGE_BG))
        painter.drawRoundedRect(pill, _BADGE_HEIGHT / 2, _BADGE_HEIGHT / 2)
        painter.setPen(QColor(_BADGE_TEXT))
        painter.setFont(self._badge_font())
        painter.drawText(pill, Qt.AlignmentFlag.AlignCenter, self.badge_text())
        painter.end()


class TitleBar(QWidget):
    """Draggable title bar with tab navigation and window controls."""

    # "live" | "playback" | "events" | "floorplans" | "plugins" | "diagnostics"
    # and "restreaming" (≡ menu) | "settings"
    tab_changed = Signal(str)
    export_config_requested = Signal()
    export_video_requested = Signal()
    import_config_requested = Signal()
    settings_requested = Signal()
    # ≡ → License → Manage License…: Settings, opened on its License page.
    license_requested = Signal()
    alerts_requested = Signal()
    # "Test My System…": check that every camera recorded (admin).
    test_system_requested = Signal()
    users_requested = Signal()
    audit_log_requested = Signal()
    change_password_requested = Signal()
    two_step_requested = Signal()
    sign_out_requested = Signal()
    about_requested = Signal()
    # "Hide panels": show only the wall under a slim strip (compact view).
    hide_panels_requested = Signal()

    def __init__(self, parent: QWidget | None = None) -> None:
        super().__init__(parent)
        self.setFixedHeight(_HEIGHT)
        self.setAttribute(Qt.WidgetAttribute.WA_StyledBackground)
        self.setStyleSheet(f"background-color: {_BG};")

        self._drag_pos: QPoint | None = None
        self._native_drag_active = False
        self._current_tab = "live"
        # Extra ≡ menu entries (text, callback, role needed or None).
        self._extra_actions: list[tuple[str, Callable[[], object], str | None]] = []
        # The ≡ → License line: set from a status already read in the
        # background (``set_license_status``), never asked for on opening.
        self._license_status = LICENSE_MENU_UNKNOWN

        layout = QHBoxLayout(self)
        layout.setContentsMargins(12, 0, 0, 0)
        layout.setSpacing(0)

        self._menu_btn = GlyphButton("menu", _glyph_color)
        self._menu_btn.setFixedSize(32, _HEIGHT)
        self._menu_btn.setStyleSheet(_WIN_BTN)
        # Keyboard focus only: a mouse click must not leave a focus box behind.
        self._menu_btn.setFocusPolicy(Qt.FocusPolicy.TabFocus)
        self._menu_btn.setToolTip("File Menu")
        self._menu_btn.setAccessibleName("Application menu")
        self._menu_btn.clicked.connect(self._show_file_menu)
        layout.addWidget(self._menu_btn)

        # Logo: the app's own mark, then its name.
        layout.addSpacing(4)
        mark = QLabel()
        mark.setFixedSize(_LOGO, _LOGO)
        mark.setPixmap(app_icon().pixmap(QSize(_LOGO, _LOGO)))
        mark.setAccessibleName("NeuroWatch logo")
        layout.addWidget(mark)
        layout.addSpacing(7)
        logo = QLabel("NeuroWatch")
        logo.setStyleSheet(f"color: {_ACCENT}; font-size: 14px; font-weight: 700;")
        layout.addWidget(logo)
        layout.addSpacing(14)

        self._site_label = QLabel("My Site")
        self._site_label.setStyleSheet(f"color: {_TEXT}; font-size: 12px; padding-right: 8px;")
        layout.addWidget(self._site_label)

        # Tab buttons
        self._tab_btns: dict[str, _TabButton] = {}
        for key in TABS:
            tab = _TabButton(tab_label(key))
            tab.setFixedHeight(_HEIGHT)
            tab.setCursor(Qt.CursorShape.PointingHandCursor)
            tab.setAccessibleName(f"{tab_label(key)} tab")
            tab.setFocusPolicy(Qt.FocusPolicy.TabFocus)
            tab.clicked.connect(lambda _c, k=key: self._activate(k))
            layout.addWidget(tab)
            self._tab_btns[key] = tab

        self._update_tab_styles()

        # Flexible spacer
        spacer = QWidget()
        spacer.setSizePolicy(QSizePolicy.Policy.Expanding, QSizePolicy.Policy.Preferred)
        layout.addWidget(spacer)

        self._hide_panels_btn = QPushButton("Hide panels")
        self._hide_panels_btn.setFixedHeight(_HEIGHT)
        self._hide_panels_btn.setStyleSheet(_PANELS_BTN)
        self._hide_panels_btn.setFocusPolicy(Qt.FocusPolicy.TabFocus)
        self._hide_panels_btn.setCursor(Qt.CursorShape.PointingHandCursor)
        self._hide_panels_btn.setToolTip(
            "Hide this bar, the toolbar and the camera list (Ctrl+Shift+H)"
        )
        self._hide_panels_btn.setAccessibleName("Hide panels")
        self._hide_panels_btn.clicked.connect(self.hide_panels_requested)
        layout.addWidget(self._hide_panels_btn)

        # Window controls
        layout.setSpacing(0)
        self._max_btn: GlyphButton | None = None
        for name, glyph, obj_name in [
            ("min", "minimize", "min"),
            ("max", "maximize", "max"),
            ("close", "close", "close"),
        ]:
            btn = GlyphButton(glyph, _glyph_color)
            btn.setObjectName(obj_name)
            btn.setFixedSize(42, _HEIGHT)
            btn.setStyleSheet(_WIN_BTN)
            btn.setFocusPolicy(Qt.FocusPolicy.TabFocus)
            btn.setCursor(Qt.CursorShape.PointingHandCursor)
            if name == "min":
                btn.setToolTip("Minimise")
            elif name == "max":
                btn.setToolTip("Maximise / Restore")
            else:
                btn.setToolTip("Close")
            btn.setAccessibleName(btn.toolTip())
            layout.addWidget(btn)
            if name == "max":
                self._max_btn = btn
            if name == "min":
                btn.clicked.connect(self._minimize)
            elif name == "max":
                btn.clicked.connect(self._toggle_maximize)
            else:
                btn.clicked.connect(lambda: self.window().close())

    # ------------------------------------------------------------------
    # Drag to move
    # ------------------------------------------------------------------

    def mousePressEvent(self, event: QMouseEvent) -> None:
        if event.button() == Qt.MouseButton.LeftButton:
            self._drag_pos = event.globalPosition().toPoint()
            self._native_drag_active = self._start_system_move()
            event.accept()
            return
        super().mousePressEvent(event)

    def mouseMoveEvent(self, event: QMouseEvent) -> None:
        if self._drag_pos and (event.buttons() & Qt.MouseButton.LeftButton):
            if self._native_drag_active:
                event.accept()
                return
            win = self.window()
            if win.isFullScreen() or win.isMaximized():
                win.showNormal()
                exit_fullscreen = getattr(win, "_exit_fullscreen_mode", None)
                if callable(exit_fullscreen):
                    exit_fullscreen()
                self._drag_pos = event.globalPosition().toPoint()
                # Some compositors only permit a native move after the window
                # has left its fullscreen/maximized state.
                self._native_drag_active = self._start_system_move()
                event.accept()
                return
            delta = event.globalPosition().toPoint() - self._drag_pos
            win.move(win.pos() + delta)
            self._drag_pos = event.globalPosition().toPoint()
            event.accept()
            return
        super().mouseMoveEvent(event)

    def mouseReleaseEvent(self, event: QMouseEvent) -> None:
        self._drag_pos = None
        self._native_drag_active = False
        super().mouseReleaseEvent(event)

    def mouseDoubleClickEvent(self, event: QMouseEvent) -> None:
        self._toggle_maximize()

    # ------------------------------------------------------------------

    def _start_system_move(self) -> bool:
        """Ask the desktop compositor to move this frameless window."""
        win = self.window()
        if win.isFullScreen():
            return False
        handle = win.windowHandle()
        if handle is None:
            return False
        try:
            return bool(handle.startSystemMove())
        except (AttributeError, RuntimeError):
            return False

    def _minimize(self) -> None:
        win = self.window()
        if win.isFullScreen():
            # A minimized fullscreen window normally restores back to
            # fullscreen, where desktop window managers deliberately disable
            # moving. Restore first so taskbar activation returns a movable
            # normal window.
            win.showNormal()
            exit_fullscreen = getattr(win, "_exit_fullscreen_mode", None)
            if callable(exit_fullscreen):
                exit_fullscreen()
        win.showMinimized()

    def sync_window_state(self) -> None:
        """Show restore while the window is maximized or fullscreen."""
        win = self.window()
        if self._max_btn is not None:
            self._max_btn.set_glyph(
                "restore" if win.isMaximized() or win.isFullScreen() else "maximize"
            )

    def _toggle_maximize(self) -> None:
        win = self.window()
        if win.isFullScreen():
            win.showNormal()
            exit_fullscreen = getattr(win, "_exit_fullscreen_mode", None)
            if callable(exit_fullscreen):
                exit_fullscreen()
        elif win.isMaximized():
            win.showNormal()
        else:
            win.showMaximized()

    def select_tab(self, key: str) -> None:
        """Switch to a tab as if it was clicked."""
        self._activate(key)

    def _activate(self, key: str) -> None:
        # "settings" opens a dialog — don't change the active tab highlight.
        if key == "settings":
            self.tab_changed.emit(key)
            return
        if key == self._current_tab:
            return
        self._current_tab = key
        self._update_tab_styles()
        self.tab_changed.emit(key)

    def show_tab(self, key: str) -> None:
        """Switch to tab ``key`` as if it were clicked."""
        self._activate(key)

    def set_tab_badge(self, key: str, count: int) -> None:
        """An orange count after a tab's name; 0 shows the name only."""
        btn = self._tab_btns.get(key)
        if btn is None:
            return
        name = tab_label(key)
        btn.setAccessibleName(f"{name} tab, {count} new" if count > 0 else f"{name} tab")
        shown = btn.badge_text()
        btn.badge = max(0, count)
        if btn.badge_text() != shown:
            self._style_tab(key)
            btn.update()

    def set_site_name(self, name: str) -> None:
        self._site_label.setText(name or "My Site")

    def set_license_status(self, text: str) -> None:
        """The license line the ≡ menu shows next time it opens. Only stores
        the text: the menu asks the recorder nothing."""
        if isinstance(text, str) and text.strip():
            self._license_status = text
        else:
            self._license_status = LICENSE_MENU_UNKNOWN

    def license_status(self) -> str:
        return self._license_status

    def add_menu_action(
        self, text: str, callback: Callable[[], object], role: str | None = None
    ) -> None:
        """Add an entry to the ≡ menu, after Settings; with ``role``, only for
        accounts that may act as it (``may(role)``)."""
        self._extra_actions.append((text, callback, role))

    def _show_file_menu(self) -> None:
        menu = self._build_file_menu()
        menu.exec(self._menu_btn.mapToGlobal(self._menu_btn.rect().bottomLeft()))
        menu.deleteLater()

    def _build_file_menu(self) -> QMenu:
        from neurowatch.ipc.auth import current_user, may

        # Only what the signed-in account may do (everything without sign-in).
        admin, operator = may("admin"), may("operator")
        menu = themed_menu(self)
        if admin:
            menu.addAction("Export Config…", lambda: self.export_config_requested.emit())
        if operator:
            menu.addAction("Export Video…", lambda: self.export_video_requested.emit())
        if admin:
            menu.addAction("Import Config…", lambda: self.import_config_requested.emit())
        menu.addSeparator()
        if admin:
            menu.addAction("Settings", lambda: self.settings_requested.emit())
            menu.addAction("Alert Notifications…", lambda: self.alerts_requested.emit())
            menu.addAction("Test My System…", lambda: self.test_system_requested.emit())
            menu.addAction("Users && Permissions…", lambda: self.users_requested.emit())
            menu.addAction("Audit Log…", lambda: self.audit_log_requested.emit())
        self._add_license_menu(menu, admin)
        menu.addAction("Diagnostics", lambda: self._activate("diagnostics"))
        # Everyone sees and copies the stream addresses; only administrators
        # change the settings (on the page itself).
        menu.addAction("Restreaming", lambda: self._activate("restreaming"))
        for text, callback, role in self._extra_actions:
            if role is None or may(role):
                menu.addAction(text, callback)
        menu.addSeparator()
        user = current_user()
        if user is not None:
            menu.addAction("Change Password…", lambda: self.change_password_requested.emit())
            menu.addAction("Two-Step Sign-In…", lambda: self.two_step_requested.emit())
            menu.addAction(
                f"Sign Out ({user.get('username', '')})", lambda: self.sign_out_requested.emit()
            )
        menu.addAction("About NeuroWatch", lambda: self.about_requested.emit())
        return menu

    def _add_license_menu(self, menu: QMenu, admin: bool) -> None:
        """≡ → License: the status line for everyone (like Diagnostics), and
        Manage License… for administrators (like Settings). It reads only the
        text kept by ``set_license_status``; any problem leaves the rest of
        the menu as it is."""
        try:
            # Owned by the ≡ menu (Qt deletes it with the menu); filled
            # before it is added, so a problem never leaves an empty entry.
            sub = QMenu("License", menu)
            sub.setObjectName("licenseMenu")
            status = sub.addAction(self._license_status or LICENSE_MENU_UNKNOWN)
            status.setObjectName("licenseStatusAction")
            status.setEnabled(False)  # information, not a command
            if admin:
                sub.addSeparator()
                sub.addAction("Manage License…", lambda: self.license_requested.emit())
            menu.addMenu(sub)
        except Exception:  # never let the license line break the menu
            logger.exception("The license menu could not be shown")

    def apply_role(self) -> None:
        """Settings and plugins are administrative; viewers still see plugin
        drawings on their wall and plugin events in Events."""
        from neurowatch.ipc.auth import may

        self._tab_btns["settings"].setVisible(may("admin"))
        self._tab_btns["plugins"].setVisible(may("admin"))

    def _update_tab_styles(self) -> None:
        for key in self._tab_btns:
            self._style_tab(key)

    def _style_tab(self, key: str) -> None:
        btn = self._tab_btns[key]
        active = key == self._current_tab
        btn.setStyleSheet(
            _TAB_STYLE.format(
                fg=_ACCENT if active else _TEXT,
                border=_ACCENT if active else "transparent",
                hover=_TAB_HOVER_BG,
                right=btn.right_padding(),
            )
        )
