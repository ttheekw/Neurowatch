"""The Layouts menu: saved wall layouts, alarm views, and Ctrl+1 to Ctrl+9.

One menu, shared by the toolbar's Layouts button and the compact view's
strip, rebuilt each time it opens from ``wall-layouts.json``
(``models.wall_layouts``). It lists the layouts (the one applied or saved
last ticked), saves the wall under a new name or over the current layout,
renames and deletes layouts, and switches alarm views on or off with their
kinds (``models.alarm_view``).

Applying and capturing a layout belong to the main window: this menu asks
for them (``apply_requested``, ``capture_requested``) and stores what it gets
(``store``). Ctrl+1 to Ctrl+9 are shortcuts of the main window and of every
extra window (``install_shortcuts``); they do nothing while a text field has
the keyboard focus, so typing is never taken for a layout.

Only operators and admins manage layouts (``apply_role``); without sign-in
everyone may.
"""

from __future__ import annotations

import logging
from dataclasses import replace
from pathlib import Path

from PySide6.QtCore import QObject, Qt, Signal
from PySide6.QtGui import QAction, QKeySequence, QShortcut
from PySide6.QtWidgets import (
    QAbstractSpinBox,
    QApplication,
    QComboBox,
    QLineEdit,
    QMenu,
    QPlainTextEdit,
    QTextEdit,
    QWidget,
)
from shiboken6 import Shiboken

from neurowatch.dialogs.confirm import confirm_action
from neurowatch.dialogs.layout_name_dialog import ask_layout_name
from neurowatch.dialogs.message import show_message
from neurowatch.ipc.auth import may
from neurowatch.models.alarm_view import ALARM_KIND_LABELS, ALARM_KINDS, AlarmViewSettings
from neurowatch.models.wall_layouts import (
    READ_ONLY_NOTE,
    LayoutNameError,
    WallLayout,
    WallLayoutsFile,
    layouts_path,
    load_layouts,
    save_layouts,
    with_alarm,
    with_current,
    with_deleted,
    with_renamed,
    with_replaced,
    with_saved,
)
from neurowatch.theme import themed_menu

logger = logging.getLogger(__name__)

#: Layouts with a shortcut: Ctrl+1 to Ctrl+9.
SHORTCUT_COUNT = 9
ALARM_TIP = (
    "Show a camera alone in its window when an event of a chosen kind starts there;"
    " the window goes back about 30 s after the event ends. Any click or key in"
    " that window keeps what it shows."
)


def text_entry_has_focus() -> bool:
    """Whether the keyboard focus is in a field the user types into."""
    widget = QApplication.focusWidget()
    if isinstance(widget, QLineEdit | QTextEdit | QPlainTextEdit | QAbstractSpinBox):
        return True
    return isinstance(widget, QComboBox) and widget.isEditable()


def _menu_text(name: str) -> str:
    """``name`` as a menu shows it (an ``&`` is not a mnemonic)."""
    return name.replace("&", "&&")


class LayoutsMenu(QObject):
    """The saved layouts and the menu that manages them."""

    #: Apply the layout of this name.
    apply_requested = Signal(str)
    #: Save the wall now under this name; True: over the layout of that name.
    capture_requested = Signal(str, bool)
    #: Alarm views were switched on or off, or their kinds changed
    #: (``AlarmViewSettings``).
    alarm_settings_changed = Signal(object)
    #: Ctrl+1..Ctrl+9 (0-based index) in this window (the shortcut's window).
    shortcut_activated = Signal(int, object)

    def __init__(self, parent: QWidget, path: Path | None = None) -> None:
        super().__init__(parent)
        self._parent = parent
        self._path = path if path is not None else layouts_path()
        self._file = load_layouts(self._path)
        self._shortcuts: list[QShortcut] = []
        self._submenus: list[QMenu] = []
        self._menu = themed_menu(parent, "Layouts")
        self._menu.setToolTipsVisible(True)
        self._menu.aboutToShow.connect(self.rebuild)
        self.layout_actions: list[QAction] = []
        self.kind_actions: dict[str, QAction] = {}
        self.rebuild()

    # ------------------------------------------------------------------
    # The layouts
    # ------------------------------------------------------------------

    @property
    def file(self) -> WallLayoutsFile:
        return self._file

    @property
    def alarm(self) -> AlarmViewSettings:
        return self._file.alarm

    def layout(self, name: str) -> WallLayout | None:
        return self._file.get(name)

    def layout_at(self, index: int) -> WallLayout | None:
        """The layout Ctrl+``index + 1`` applies, if there is one."""
        layouts = self._file.layouts
        return layouts[index] if 0 <= index < min(len(layouts), SHORTCUT_COUNT) else None

    def store(self, layout: WallLayout, *, replace_existing: bool) -> bool:
        """Keep ``layout`` (the wall just captured): under a new name, or over
        the layout of its name. It becomes the current one."""
        if self._file.read_only:
            return False
        try:
            changed = (with_replaced if replace_existing else with_saved)(self._file, layout)
        except LayoutNameError as exc:
            show_message(self._parent, "Layouts", str(exc), kind="warning")
            return False
        if self._write(changed):
            logger.info("Wall layout saved: %s", layout.name)
            return True
        return False

    def mark_current(self, name: str | None) -> None:
        """``name`` was applied: tick it. Kept in the file when it can be."""
        changed = with_current(self._file, name)
        if changed == self._file:
            return
        if self._file.read_only:
            self._file = changed  # this session only: the file is not ours to write
            return
        self._write(changed, quiet=True)

    # ------------------------------------------------------------------
    # Menu, buttons and shortcuts
    # ------------------------------------------------------------------

    def menu(self) -> QMenu:
        return self._menu

    def install_shortcuts(self, window: QWidget) -> None:
        """Ctrl+1 to Ctrl+9 in ``window`` (the main window or an extra one).
        Shortcuts of windows closed since are dropped first."""
        self._shortcuts = [s for s in self._shortcuts if Shiboken.isValid(s)]
        allowed = may("operator")
        for index in range(SHORTCUT_COUNT):
            shortcut = QShortcut(QKeySequence(f"Ctrl+{index + 1}"), window)
            shortcut.setContext(Qt.ShortcutContext.WindowShortcut)
            shortcut.setEnabled(allowed)
            shortcut.activated.connect(lambda i=index, w=window: self._on_shortcut(i, w))
            self._shortcuts.append(shortcut)

    def apply_role(self) -> None:
        """After a sign-in: the shortcuts work for operators and admins only."""
        self._shortcuts = [s for s in self._shortcuts if Shiboken.isValid(s)]
        allowed = may("operator")
        for shortcut in self._shortcuts:
            shortcut.setEnabled(allowed)

    def _on_shortcut(self, index: int, window: QWidget) -> None:
        if text_entry_has_focus():
            return  # typing, not choosing a layout
        self.shortcut_activated.emit(index, window)

    def rebuild(self) -> None:
        """Fill the menu from the layouts as they are now."""
        menu = self._menu
        menu.clear()
        for submenu in self._submenus:
            submenu.deleteLater()
        self._submenus = []
        file = self._file

        self.layout_actions = []
        if not file.layouts:
            empty = menu.addAction("No saved layouts yet")
            empty.setEnabled(False)
        for index, layout in enumerate(file.layouts):
            text = _menu_text(layout.name)
            if index < SHORTCUT_COUNT:
                text += f"\tCtrl+{index + 1}"
            action = menu.addAction(text)
            action.setCheckable(True)
            action.setChecked(layout.name == file.current)
            action.triggered.connect(lambda _checked=False, n=layout.name: self._apply(n))
            self.layout_actions.append(action)
        menu.addSeparator()

        self.save_action = menu.addAction("Save Current Layout…")
        self.save_action.triggered.connect(self._save_new)
        current = file.current
        self.save_changes_action = menu.addAction(
            f"Save Changes to “{_menu_text(current)}”" if current else "Save Changes"
        )
        self.save_changes_action.setEnabled(current is not None)
        self.save_changes_action.triggered.connect(self._save_changes)
        self.rename_menu = self._submenu("Rename")
        self.delete_menu = self._submenu("Delete")
        for layout in file.layouts:
            rename = self.rename_menu.addAction(_menu_text(layout.name) + "…")
            rename.triggered.connect(lambda _checked=False, n=layout.name: self._rename(n))
            delete = self.delete_menu.addAction(_menu_text(layout.name) + "…")
            delete.triggered.connect(lambda _checked=False, n=layout.name: self._delete(n))
        for submenu in (self.rename_menu, self.delete_menu):
            submenu.menuAction().setEnabled(bool(file.layouts))
        menu.addSeparator()

        self.alarm_action = menu.addAction("Bring Alarms Forward")
        self.alarm_action.setCheckable(True)
        self.alarm_action.setChecked(file.alarm.enabled)
        self.alarm_action.setToolTip(ALARM_TIP)
        self.alarm_action.triggered.connect(self._set_alarm_enabled)
        self.kinds_menu = self._submenu("Alarm Kinds")
        self.kind_actions = {}
        for kind in ALARM_KINDS:
            action = self.kinds_menu.addAction(ALARM_KIND_LABELS[kind])
            action.setCheckable(True)
            action.setChecked(kind in file.alarm.kinds)
            action.triggered.connect(lambda checked, k=kind: self._set_alarm_kind(k, checked))
            self.kind_actions[kind] = action

        if file.read_only:
            for item in (
                self.save_action,
                self.save_changes_action,
                self.rename_menu.menuAction(),
                self.delete_menu.menuAction(),
                self.alarm_action,
                self.kinds_menu.menuAction(),
            ):
                item.setEnabled(False)
                item.setToolTip(READ_ONLY_NOTE)

    def _submenu(self, title: str) -> QMenu:
        submenu = themed_menu(self._menu, title)
        submenu.setToolTipsVisible(True)
        self._menu.addMenu(submenu)
        self._submenus.append(submenu)
        return submenu

    # ------------------------------------------------------------------
    # Menu actions
    # ------------------------------------------------------------------

    def _apply(self, name: str) -> None:
        # The tick follows on the next opening (``rebuild`` on aboutToShow):
        # rebuilding here would delete the action still sending this.
        self.apply_requested.emit(name)

    def _save_new(self) -> None:
        if self._file.read_only:
            return
        name = ask_layout_name(
            self._parent, title="Save Layout", action="Save", existing=self._file.names
        )
        if name is not None:
            self.capture_requested.emit(name, False)

    def _save_changes(self) -> None:
        if self._file.current is not None and not self._file.read_only:
            self.capture_requested.emit(self._file.current, True)

    def _rename(self, old: str) -> None:
        if self._file.read_only:
            return
        name = ask_layout_name(
            self._parent,
            title="Rename Layout",
            action="Rename",
            existing=self._file.names,
            renaming=old,
            initial=old,
        )
        if name is None:
            return
        try:
            changed = with_renamed(self._file, old, name)
        except LayoutNameError as exc:
            show_message(self._parent, "Layouts", str(exc), kind="warning")
            return
        self._write(changed)

    def _delete(self, name: str) -> None:
        if self._file.read_only:
            return
        if not confirm_action(
            self._parent,
            "Delete Layout",
            f"Delete the layout “{name}”?",
            confirm_text="Delete",
            destructive=True,
        ):
            return
        self._write(with_deleted(self._file, name))

    def _set_alarm_enabled(self, checked: bool) -> None:
        self._set_alarm(replace(self._file.alarm, enabled=bool(checked)))

    def _set_alarm_kind(self, kind: str, checked: bool) -> None:
        kinds = set(self._file.alarm.kinds)
        if checked:
            kinds.add(kind)
        else:
            kinds.discard(kind)
        self._set_alarm(replace(self._file.alarm, kinds=frozenset(kinds)))

    def _set_alarm(self, alarm: AlarmViewSettings) -> None:
        if self._file.read_only or not may("operator") or alarm == self._file.alarm:
            return
        if self._write(with_alarm(self._file, alarm)):
            self.alarm_settings_changed.emit(alarm)

    def _write(self, changed: WallLayoutsFile, *, quiet: bool = False) -> bool:
        """Save ``changed`` and use it; on failure keep what was there."""
        try:
            kept = save_layouts(self._path, changed)
        except OSError as exc:
            logger.warning("Could not save the wall layouts: %s", exc)
            if not quiet:
                show_message(
                    self._parent, "Layouts", f"Could not save the layouts: {exc}", kind="warning"
                )
            return False
        self._file = replace(changed, unreadable=False)
        if kept is not None:
            show_message(
                self._parent,
                "Layouts",
                "The layouts file could not be read, so a new one was started."
                f" The old file was kept as {kept.name} beside it.",
                kind="warning",
            )
        return True
