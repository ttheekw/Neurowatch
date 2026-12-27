"""Random use of the real main window, the same every time for one seed.

A walk is a list of steps such as ``pick_grid:1234``: an action, and the number
that decides everything random in it (which tile, which grid). Actions go
through the real controls: mouse and key events, buttons, menus, dialogs. After
every step ``problems`` checks what must be true of the video wall whatever was
done. A failing walk is shortened to the fewest steps that still fail.

Used by ``test_wall_walk.py`` (a recorder made here, seconds) and by
``tests/core/test_r12_wall_walk.py`` (the real recorder and cameras).
"""

from __future__ import annotations

import random
import re
import sys
import time
import traceback
from collections.abc import Callable, Sequence
from contextlib import suppress
from typing import Any

from PySide6.QtCore import QEvent, QMimeData, QPoint, QPointF, Qt, QTimer
from PySide6.QtGui import QAction, QDropEvent
from PySide6.QtTest import QTest
from PySide6.QtWidgets import QAbstractButton, QApplication, QDialog, QMenu, QWidget
from shiboken6 import Shiboken

import neurowatch.main as main_module
from neurowatch.dialogs.new_window_dialog import NewWindowDialog
from neurowatch.main import MainWindow
from neurowatch.models.smart_tile import is_smart
from neurowatch.models.wall_layout import GRID_PRESETS, Placement
from neurowatch.widgets import layouts_menu as layouts_menu_module
from neurowatch.widgets.cell_widget import CAMERA_MIME_PREFIX, CellWidget
from neurowatch.widgets.detached_wall import DetachedWallWindow
from neurowatch.widgets.video_wall import VideoWallWidget

Step = str
Action = Callable[["Walk", random.Random], object]
ACTIONS: dict[str, Action] = {}
#: Menu entries that open a dialog of their own, or leave the app.
_NOT_PICKED = (
    "Edit",
    "Find",
    "PTZ",
    "Picture Health",
    "Add Bookmark",
    "Talk",
    "Copy URL",
)
#: Extra windows at once, and cameras left when one is removed.
_MOST_WINDOWS = 3
_FEWEST_CAMERAS = 3


def action(function: Action) -> Action:
    ACTIONS[function.__name__.strip("_")] = function
    return function


class Walk:
    """One main window being used. ``host`` is the recorder's side of it:
    ``settle(walk)`` after each step, ``problems(walk)`` of its own, and
    ``extra`` actions only it can do."""

    def __init__(self, win: MainWindow, host: Any) -> None:
        self.host = host
        self.use(win)
        self.errors: list[str] = []
        self.done: list[str] = []
        #: The tile an outgoing drag carries, as the desktop would.
        self.carried: str | None = None
        self.rng = random.Random(0)
        #: The cameras the main window held after the step before.
        self._main_held: set[str] = set()
        #: Menus Qt itself opened (a button's arrow), as "button: tooltip".
        self.menus_opened: list[str] = []
        self._menu_closer = QTimer()
        self._menu_closer.setInterval(30)
        self._menu_closer.timeout.connect(self._close_open_menu)

    def _close_open_menu(self) -> None:
        """A menu that a button opens waits inside Qt for a choice, and nobody
        else is there to make one."""
        popup = QApplication.activePopupWidget()
        if popup is None:
            return
        of = popup.parentWidget()
        if isinstance(of, QAbstractButton):
            self.menus_opened.append(f"{of.text()}: {of.toolTip()} {of.size().toTuple()}")
        popup.close()

    def use(self, win: MainWindow) -> None:
        """Its clocks never strike by themselves: a slow machine must not see
        another page than a fast one. ``page_clock`` and others do it."""
        self.win = win
        for timer in (
            win._autoscroll_timer,
            win._prewarm_timer,
            win._hover_warm_timer,
            win._browse_warm_timer,
            win._fullscreen_hide_timer,
            win._proximity_timer,
        ):
            timer.blockSignals(True)

    # -- what is on screen ----------------------------------------------------

    @property
    def walls(self) -> list[VideoWallWidget]:
        return [self.win._wall, *(w.wall for w in self.win._detached)]

    def wall_on_screen(self, wall: VideoWallWidget) -> bool:
        return wall.isVisible() and not wall.window().isMinimized()

    def shown_walls(self) -> list[VideoWallWidget]:
        return [wall for wall in self.walls if self.wall_on_screen(wall)]

    def cells(self, wall: VideoWallWidget, *, empty: bool = False) -> list[CellWidget]:
        return [c for c in wall._cells if c.isVisible() and (empty or c.tile_id is not None)]

    # -- doing things as a person does ----------------------------------------

    def mouse(self, kind: str, widget: QWidget, at: QPoint, button=Qt.MouseButton.LeftButton):
        """Through the window, so Qt decides which widget is hit."""
        window = widget.window()
        handle = window.windowHandle()
        if handle is None:
            return
        point = widget.mapTo(window, at)
        getattr(QTest, kind)(handle, button, Qt.KeyboardModifier.NoModifier, point)
        QApplication.processEvents()

    def press_button(self, button: QAbstractButton) -> bool:
        if not button.isVisible() or not button.isEnabled():
            return False
        self.mouse("mouseClick", button, button.rect().center())
        return True

    def key(self, window: QWidget, key: Qt.Key, modifier=Qt.KeyboardModifier.NoModifier) -> None:
        QTest.keyClick(window, key, modifier)

    def pick_from(self, menu: QMenu) -> None:
        """Choose an entry, as ``QMenu.exec`` would let a person."""
        # Not through ``QAction.menu()``: PySide deletes the submenu with it.
        menus = [menu, *menu.findChildren(QMenu)]
        titles = {id(entry) for of in menus[1:] for entry in [of.menuAction()]}
        entries: list[QAction] = [
            entry
            for of in menus
            for entry in of.actions()
            if entry.isEnabled() and entry.text() and id(entry) not in titles
        ]
        entries = [e for e in entries if not e.text().startswith(_NOT_PICKED)]
        cameras = len(self.win._cameras)
        if cameras <= _FEWEST_CAMERAS or not self.host.may_remove:
            entries = [e for e in entries if not e.text().startswith("Remove")]
        if entries:
            self.rng.choice(entries).trigger()

    def answer(self, dialog: QDialog) -> int:
        """New Window: which page, where to, which grid. Any other: Cancel."""
        if not isinstance(dialog, NewWindowDialog):
            dialog.reject()
            return dialog.result()
        for group in ("_group", "_destinations", "_grids"):
            buttons = [b for b in getattr(dialog, group).buttons() if b.isEnabled()]
            if buttons:
                self.rng.choice(buttons).click()
        if self.rng.random() < 0.15:
            dialog.reject()
        else:
            dialog.accept()
        return dialog.result()

    def drop(self, cam_id: str, cell: CellWidget) -> None:
        """What a drag from the camera list or another window ends with."""
        mime = QMimeData()
        mime.setText(f"{CAMERA_MIME_PREFIX}{cam_id}")
        event = QDropEvent(
            QPointF(cell.rect().center()),
            Qt.DropAction.MoveAction,
            mime,
            Qt.MouseButton.LeftButton,
            Qt.KeyboardModifier.NoModifier,
        )
        QApplication.sendEvent(cell, event)

    # -- a step ---------------------------------------------------------------

    def step(self, step: Step) -> list[str]:
        name, _, number = step.partition(":")
        self.rng = random.Random(int(number))
        self.done.append(step)
        try:
            (ACTIONS.get(name) or self.host.extra[name])(self, self.rng)
            self.settle()
        except Exception:
            self.errors.append(traceback.format_exc(limit=-6))
        found = [f"error in the app:\n{text}" for text in self.errors]
        self.errors.clear()
        return found or [*self.problems(), *self.host.problems(self)]

    def settle(self) -> None:
        """Until nothing more follows from the step."""
        until = time.monotonic() + 10
        while time.monotonic() < until:
            QApplication.processEvents()
            QApplication.sendPostedEvents(None, QEvent.Type.DeferredDelete)
            if not self.busy():
                break
            QTest.qWait(2)
        self.host.settle(self)
        # A strip that comes or goes takes Qt several rounds to lay out.
        before, same = "", 0
        while same < 3 and time.monotonic() < until + 10:
            QTest.qWait(1)
            now = self.state()
            before, same = now, same + 1 if now == before else 0

    def busy(self) -> bool:
        win = self.win
        workers = (win._positions_worker, win._wall_config_worker, win._reload_worker)
        return any(w is not None for w in workers) or any(
            wall._glide_timer.isActive() or wall._fill_timer.isActive() for wall in self.walls
        )

    # -- what must always be true ---------------------------------------------

    def problems(self) -> list[str]:
        win, found = self.win, []
        ours = {id(win), *(id(w) for w in win._detached)}
        for widget in QApplication.topLevelWidgets():
            if widget.isVisible() and id(widget) not in ours:
                if isinstance(widget, CellWidget | VideoWallWidget | DetachedWallWindow):
                    found.append(f"{type(widget).__name__} is a window of its own on the desktop")
        for number, wall in enumerate(self.walls):
            found += [f"{self._name(number)}: {text}" for text in self._wall_problems(wall)]
        found += self._camera_problems()
        found += self._request_problems()
        return found

    def _name(self, number: int) -> str:
        return "main window" if number == 0 else f"window {self.win._detached[number - 1].number}"

    def _wall_problems(self, wall: VideoWallWidget) -> list[str]:
        found = []
        loose = [c for c in wall._cells if c.parentWidget() is not wall]
        if loose:
            found.append(f"{len(loose)} tiles are not part of the wall")
        shown = [c for c in wall._cells if not c.isHidden()]
        tiles = [c.tile_id for c in shown if c.tile_id is not None]
        if len(tiles) != len(set(tiles)):
            found.append(f"a camera has two tiles: {tiles}")
        if tiles != wall._page_tile_ids():
            found.append(f"tiles show {tiles}, the page has {wall._page_tile_ids()}")
        if not wall.solo:
            grid = wall._rows * wall._cols
            if len(wall._cells) != grid:
                found.append(f"{len(wall._cells)} tiles for a grid of {grid}")
            if tiles == [] and wall._placement_list:
                found.append("an empty page is shown though there are cameras")
        if self.wall_on_screen(wall):
            area = wall.rect()
            outside = [c.tile_id for c in shown if not area.contains(c.geometry())]
            if outside:
                found.append(f"tiles reach outside the wall: {outside} in {area.size().toTuple()}")
            over = [
                (one.tile_id, two.tile_id)
                for i, one in enumerate(shown)
                for two in shown[i + 1 :]
                if one.geometry().intersects(two.geometry())
            ]
            if over and wall.smart_open is None:
                found.append(f"tiles lie over each other: {over[:3]} of {len(over)}")
        known = {cam.id for cam in wall._cameras}
        missing = known - set(wall._readers) - set(wall._native_surfaces)
        if missing:
            found.append(f"no video is read for {sorted(missing)}")
        extra = set(wall._readers) - known - {cam.id for cam in wall._guests}
        if extra:
            found.append(f"video is still read for {sorted(extra)}, not on this wall")
        return found

    def _camera_problems(self) -> list[str]:
        win, found = self.win, []
        cameras = [cam.id for cam in win._cameras]
        holders = [[cam.id for cam in wall._cameras] for wall in self.walls]
        held = [cam_id for ids in holders for cam_id in ids]
        if sorted(held) != sorted(cameras):
            found.append(f"cameras {sorted(cameras)} but the windows hold {sorted(held)}")
        # Moving tiles out leaves it one; removing its last camera may not.
        here = {p.cam_id for p in win._wall._placement_list}
        if not here and self._main_held & {*cameras, *win._smart_tiles}:
            found.append("the main window has no tile left")
        self._main_held = here
        for wall in self.walls:
            placed = [p.cam_id for p in wall._placement_list if not is_smart(p.cam_id)]
            if sorted(placed) != sorted(cam.id for cam in wall._cameras):
                found.append(f"placed {sorted(placed)}, not every camera of the wall")
        # A SMARTV is in one window, and the recorder is asked for those on screen.
        smart = [
            p.cam_id for wall in self.walls for p in wall._placement_list if is_smart(p.cam_id)
        ]
        if len(smart) != len(set(smart)):
            found.append(f"a SMARTV is in two windows: {sorted(smart)}")
        if win._smart_answered and set(smart) != set(win._smart_tiles):
            found.append(f"SMARTVs {sorted(win._smart_tiles)}, the windows hold {sorted(smart)}")
        views = {"main": ((), None)}
        for number, wall in enumerate(self.walls):
            shown = tuple(wall.smart_demand()), wall.smart_open
            if self.wall_on_screen(wall) and (number == 0 or shown != ((), None)):
                key = "main" if number == 0 else f"window-{win._detached[number - 1].number}"
                views[key] = shown
        if win._smart_watch._views != views:
            found.append(f"SMARTVs asked for: {win._smart_watch._views}, on screen: {views}")
        # The controls say what is shown.
        solo = win._wall.solo
        if solo != (win._pre_solo_grid is not None):
            found.append(f"one tile large: {solo}, the window thinks {win._pre_solo_grid}")
        if win._pre_solo_grid is not None and win._pre_solo_grid[:2] != self._grid(win._wall):
            found.append(f"closing the large tile would bring back {win._pre_solo_grid[:2]}")
        picked = win._toolbar._grid_combo.currentData()
        if tuple(picked) != self._grid(win._wall):
            found.append(f"the grid picker says {picked}, the wall is {self._grid(win._wall)}")
        for window in win._detached:
            if window.grid != self._grid(window.wall):
                found.append(f"window {window.number} says {window.grid}, its wall differs")
            if (window._pre_solo is not None) != window.wall.solo:
                found.append(f"window {window.number} disagrees with its wall on one tile large")
        return found

    @staticmethod
    def _grid(wall: VideoWallWidget) -> tuple[int, int]:
        return (wall._rows, wall._cols)

    def _request_problems(self) -> list[str]:
        """The recorder decodes exactly what is on screen (and what is being
        warmed for the next page)."""
        win = self.win
        asked = set(win._view_lease.cameras)
        shown = {
            cell.camera.id
            for wall in self.shown_walls()
            for cell in self.cells(wall)
            if cell.camera is not None and cell.camera.id not in wall._native_surfaces
        }
        warm = {*win._prewarm_main, *win._prewarm_windows, *win._hover_warm, *win._browse_warm}
        found = []
        if any(is_smart(i) for i in asked):
            found.append(f"a SMARTV is asked for as a camera: {sorted(asked)}")
        if shown - asked:
            found.append(f"on screen but not decoded: {sorted(shown - asked)}")
        if asked - shown - warm and not any(wall.smart_open for wall in self.walls):
            found.append(f"decoded but not on screen: {sorted(asked - shown - warm)}")
        return found

    def state(self) -> str:
        """Everything on screen in a line: two runs of a seed must agree."""
        parts = []
        for wall in self.walls:
            cells = [(c.tile_id, c.geometry().getRect()) for c in wall._cells if not c.isHidden()]
            parts.append(repr((self._grid(wall), wall.page, wall.solo, cells)))
        return " | ".join(parts)

    def arrangement(self) -> dict[str, object]:
        """What must be the same after the app was closed and opened again."""

        def tiles(placements: Sequence[Placement]) -> list[object]:
            return sorted((p.cam_id, p.page, *p.slot) for p in placements)

        wall = self.win._wall
        kept: dict[str, object] = {"main window": (self._grid(wall), tiles(wall.placements()))}
        for window in self.win._detached:
            kept[f"window {window.number}"] = (window.grid, tiles(window.wall.tile_placements()))
        return kept

    # -- standing in for the parts that wait for a person -----------------------

    def __enter__(self) -> Walk:
        self._saved = [
            (QMenu, "exec", QMenu.exec),
            (VideoWallWidget, "_start_drag_out", VideoWallWidget._start_drag_out),
            (main_module, "run_dialog", main_module.run_dialog),
            (main_module, "confirm_action", main_module.confirm_action),
            (main_module, "show_message", main_module.show_message),
            (layouts_menu_module, "ask_layout_name", layouts_menu_module.ask_layout_name),
            (layouts_menu_module, "confirm_action", layouts_menu_module.confirm_action),
            (layouts_menu_module, "show_message", layouts_menu_module.show_message),
            (sys, "excepthook", sys.excepthook),
        ]
        names = (f"Layout {n}" for n in range(1, 1000))
        for (where, name, _), new in zip(
            self._saved,
            (
                lambda menu, *_a, **_k: self.pick_from(menu),
                lambda _wall, cam_id, _pixmap: setattr(self, "carried", cam_id),
                self.answer,
                lambda *_a, **_k: True,
                lambda *_a, **_k: None,
                lambda *_a, **_k: next(names),
                lambda *_a, **_k: True,
                lambda *_a, **_k: None,
                lambda kind, error, trace: self.errors.append(
                    "".join(traceback.format_exception(kind, error, trace, limit=-6))
                ),
            ),
            strict=True,
        ):
            setattr(where, name, new)
        self._menu_closer.start()
        return self

    def __exit__(self, *_exc: object) -> None:
        self._menu_closer.stop()
        for where, name, original in self._saved:
            setattr(where, name, original)


# ---------------------------------------------------------------------------
# What a person does
# ---------------------------------------------------------------------------


def _live(walk: Walk) -> bool:
    """The main wall is there to click; brings it back when it is not."""
    if walk.win.isMinimized():
        walk.win.showNormal()
    if walk.win._content_stack.currentIndex() != 0:
        walk.win._title_bar.select_tab("live")
    walk.win._show_top_bars()  # the mouse at the top edge, in fullscreen
    QApplication.processEvents()
    return True


def _some_wall(walk: Walk, rng: random.Random) -> VideoWallWidget:
    _live(walk)
    return rng.choice(walk.shown_walls())


def _some_cell(walk: Walk, rng: random.Random, *, empty: bool = False) -> CellWidget | None:
    cells = walk.cells(_some_wall(walk, rng), empty=empty)
    return rng.choice(cells) if cells else None


@action
def pick_grid(walk: Walk, rng: random.Random) -> None:
    _live(walk)
    combo = walk.win._toolbar._grid_combo
    if not combo.isVisible():
        return
    index = rng.randrange(min(5, combo.count()))
    before = combo.currentIndex()
    combo.setCurrentIndex(index)
    if index != before:
        assert not walk.win._wall.solo, "a grid was picked and one tile is still large"


@action
def auto_fit(walk: Walk, _rng: random.Random) -> None:
    _live(walk)
    walk.press_button(walk.win._toolbar._autofit_btn)


@action
def turn_page(walk: Walk, rng: random.Random) -> None:
    _live(walk)
    bar = walk.win._toolbar
    walk.press_button(rng.choice([bar._prev_btn, bar._next_btn]))


@action
def auto_scroll(walk: Walk, rng: random.Random) -> None:
    _live(walk)
    walk.win._toolbar._autoscroll_spin.setValue(rng.choice([5, 10, 60]))
    walk.press_button(walk.win._toolbar._autoscroll_btn)


@action
def page_clock(walk: Walk, _rng: random.Random) -> None:
    """The time for the next page has come (if anything cycles)."""
    if walk.win._autoscroll_timer.isActive():
        walk.win._on_page_clock()


@action
def warm_next_page(walk: Walk, _rng: random.Random) -> None:
    if walk.win._prewarm_timer.isActive():
        walk.win._prewarm_timer.stop()
        walk.win._prewarm_next_pages()


@action
def click_tile(walk: Walk, rng: random.Random) -> None:
    cell = _some_cell(walk, rng)
    if cell is not None:
        walk.mouse("mouseClick", cell, cell.rect().center())


@action
def double_click_tile(walk: Walk, rng: random.Random) -> None:
    cell = _some_cell(walk, rng)
    if cell is not None:
        walk.mouse("mouseDClick", cell, cell.rect().center())


@action
def tile_menu(walk: Walk, rng: random.Random) -> None:
    cell = _some_cell(walk, rng)
    if cell is not None:
        QTest.mouseMove(cell)
        menu = (
            cell._build_smart_menu(cell.tile_id or "")
            if cell.smart is not None
            else cell._build_context_menu()
        )
        walk.pick_from(menu)
        menu.deleteLater()


def _drag(walk: Walk, cell: CellWidget, start: QPoint, end_in_wall: QPoint) -> None:
    wall = cell.parentWidget()
    assert isinstance(wall, VideoWallWidget)
    from_wall = cell.mapTo(wall, start)
    walk.mouse("mousePress", wall, from_wall)
    window = wall.window().windowHandle()
    for part in (0.3, 0.7, 1.0):
        point = from_wall + (end_in_wall - from_wall) * part
        QTest.mouseMove(window, wall.mapTo(wall.window(), point))
        QApplication.processEvents()
    walk.mouse("mouseRelease", wall, end_in_wall)


@action
def drag_tile(walk: Walk, rng: random.Random) -> None:
    """Onto another tile or an empty place of its wall."""
    cell = _some_cell(walk, rng)
    if cell is None:
        return
    wall = cell.parentWidget()
    assert isinstance(wall, VideoWallWidget)
    target = rng.choice(walk.cells(wall, empty=True))
    _drag(walk, cell, cell.rect().center(), target.geometry().center())


@action
def resize_tile(walk: Walk, rng: random.Random) -> None:
    """By its corner."""
    cell = _some_cell(walk, rng)
    if cell is None or not cell._can_resize():
        return
    wall = cell.parentWidget()
    assert isinstance(wall, VideoWallWidget)
    target = rng.choice(walk.cells(wall, empty=True))
    _drag(walk, cell, cell.grip_rect().center(), target.geometry().center())


@action
def drag_to_other_window(walk: Walk, rng: random.Random) -> None:
    cell = _some_cell(walk, rng)
    if cell is None:
        return
    wall = cell.parentWidget()
    others = [w for w in walk.shown_walls() if w is not wall]
    if not others:
        return
    walk.carried = None
    outside = QPoint(-wall.window().width(), -wall.window().height())
    _drag(walk, cell, cell.rect().center(), outside)
    if walk.carried is not None:
        targets = walk.cells(rng.choice(others), empty=True)
        if targets:
            walk.drop(walk.carried, rng.choice(targets))


@action
def camera_list(walk: Walk, rng: random.Random) -> None:
    """Drag a camera from the list onto the wall, or use its menu."""
    _live(walk)
    panel = walk.win._camera_panel
    if not panel.isVisible() or not walk.win._cameras:
        return
    camera = rng.choice(walk.win._cameras)
    if rng.random() < 0.5:
        cells = walk.cells(rng.choice(walk.shown_walls()), empty=True)
        if cells:
            walk.drop(camera.id, rng.choice(cells))
        return
    menu = panel._build_context_menu(camera)
    walk.pick_from(menu)
    menu.deleteLater()


@action
def new_window(walk: Walk, _rng: random.Random) -> None:
    """It needs a second page: a smaller grid first when there is none."""
    _live(walk)
    win = walk.win
    if len(win._detached) >= _MOST_WINDOWS or not win._toolbar.isVisible():
        return
    if win._wall.solo:
        walk.key(win, Qt.Key.Key_Escape)
    combo = win._toolbar._grid_combo
    if win._wall.page_count == 1 and combo.currentIndex() > 0:
        combo.setCurrentIndex(min(1, combo.currentIndex() - 1))
        walk.settle()
    walk.press_button(win._toolbar._new_window_btn)


@action
def window_controls(walk: Walk, rng: random.Random) -> None:
    if not walk.win._detached:
        return
    window = rng.choice(walk.win._detached)
    controls = window._controls
    buttons = [
        controls.add_page,
        controls.previous,
        controls.next,
        controls.cycle,
        controls.return_page,
    ]
    choice = rng.randrange(len(buttons) + 2)
    if choice < len(buttons):
        walk.press_button(buttons[choice])
    elif choice == len(buttons) and controls.grid.isEnabled():
        rng.choice(controls.grid_menu.actions()[:5]).trigger()
    else:
        window.resize(rng.randrange(560, 1200), rng.randrange(320, 800))


@action
def close_window(walk: Walk, rng: random.Random) -> None:
    if walk.win._detached:
        rng.choice(walk.win._detached).close()


@action
def press_key(walk: Walk, rng: random.Random) -> None:
    keys = Qt.Key
    key = rng.choice(
        [
            keys.Key_Escape,
            keys.Key_Escape,
            keys.Key_F11,
            keys.Key_PageUp,
            keys.Key_PageDown,
            keys.Key_Home,
            keys.Key_End,
        ]
    )
    _live(walk)
    walk.key(rng.choice([walk.win, *walk.win._detached]), key)


@action
def hide_panels(walk: Walk, _rng: random.Random) -> None:
    both = Qt.KeyboardModifier.ControlModifier | Qt.KeyboardModifier.ShiftModifier
    walk.key(walk.win, Qt.Key.Key_H, both)


@action
def fullscreen_bars_hide(walk: Walk, _rng: random.Random) -> None:
    """The mouse was still for a while."""
    walk.win._hide_fullscreen_bars()


@action
def other_tab(walk: Walk, rng: random.Random) -> None:
    if not walk.win._compact and not walk.win.isMinimized():
        walk.win._title_bar.select_tab(rng.choice(["playback", "events", "plugins", "smart"]))


@action
def minimize_or_resize(walk: Walk, rng: random.Random) -> None:
    if rng.random() < 0.3:
        walk.win.showMinimized()
    elif not walk.win.isFullScreen():
        walk.win.showNormal()
        walk.win.resize(rng.randrange(1000, 1900), rng.randrange(600, 1000))


@action
def layouts(walk: Walk, rng: random.Random) -> None:
    """Save the wall as a layout, or apply, overwrite or delete one."""
    _live(walk)
    menu = walk.win._layouts_menu
    menu.rebuild()
    saved = list(menu.layout_actions)
    if not saved or (rng.random() < 0.35 and len(saved) < 4):
        menu.save_action.trigger()
    elif rng.random() < 0.75:
        rng.choice(saved).trigger()
    elif rng.random() < 0.5:
        menu.save_changes_action.trigger()
    else:
        rng.choice(menu.delete_menu.actions()).trigger()


@action
def alarm(walk: Walk, rng: random.Random) -> None:
    """An alarm brings a camera forward, and it goes back."""
    win = walk.win
    if not win._cameras:
        return
    camera = rng.choice(win._cameras).id
    holder = win.alarm_holder(camera)
    if holder is None:
        return
    previous = win.alarm_show(holder, camera)
    walk.settle()
    walk.errors += walk.problems()
    if rng.random() < 0.7:
        win.alarm_restore(holder, camera, previous)


def _smart_ids(arrangement: dict[str, Any]) -> set[str]:
    return {t[0] for _grid, tiles in arrangement.values() for t in tiles if is_smart(t[0])}


def _with_smart(arrangement: dict[str, Any], smart: set[str]) -> dict[str, Any]:
    """Without the other SMARTVs, nor an extra window that held nothing else."""
    kept = {
        where: (grid, [t for t in tiles if not is_smart(t[0]) or t[0] in smart])
        for where, (grid, tiles) in arrangement.items()
    }
    return {w: shown for w, shown in kept.items() if shown[1] or w == "main window"}


@action
def every_camera_leaves(walk: Walk, rng: random.Random) -> None:
    """The cameras go to another window one by one, as far as they may: only
    a SMARTV may be left here, or else one camera."""
    win = walk.win
    if not win._detached:
        return
    _live(walk)
    window = rng.choice(win._detached)
    for camera in [cam.id for cam in win._main_wall_cameras()]:
        if len(win._wall.tile_placements()) > 1:
            win._move_camera(camera, window)


@action
def tiles_or_one_video(walk: Walk, _rng: random.Random) -> None:
    """The other choice for a SMARTV opened large from now on."""
    ui = walk.win._config.setdefault("ui", {})
    ui["smartv_large"] = "tiles" if ui.get("smartv_large") == "video" else "video"
    for wall in walk.walls:
        wall.set_large_video(ui["smartv_large"] == "video")


@action
def close_and_open_the_app(walk: Walk, _rng: random.Random) -> None:
    before = walk.arrangement()
    close(walk.win)
    walk.use(walk.host.open_app())
    walk.settle()
    if getattr(walk.host, "away", False):
        # Without an answer about SMARTVs the extra windows are whole already
        # (a card in its place); the main window is once there is one.
        now = walk.arrangement()
        for where in before.keys() - {"main window"}:
            assert before[where] == now.get(where), f"{where} was {before[where]}, now {now}"
        walk.host.away = False
        walk.settle()
        # One switched on or off meanwhile comes or goes with the answer.
        after = walk.arrangement()
        both = _smart_ids(before) & _smart_ids(after)
        before, after = _with_smart(before, both), _with_smart(after, both)
    else:
        after = walk.arrangement()
    for where in {**before, **after}:
        was, now = before.get(where), after.get(where)
        assert was == now, f"the app opened with another wall: {where} was {was}, now {now}"


# ---------------------------------------------------------------------------
# Walks
# ---------------------------------------------------------------------------


#: Chosen more often than the others: what most of the rest builds on.
_OFTEN = {"new_window": 3, "smart_large": 2, "pick_grid": 2, "drag_to_other_window": 2}


def make_steps(seed: int, count: int, extra: Sequence[str] = ()) -> list[Step]:
    rng = random.Random(seed)
    names = [n for name in sorted([*ACTIONS, *extra]) for n in [name] * _OFTEN.get(name, 1)]
    return [f"{rng.choice(names)}:{rng.randrange(10_000)}" for _ in range(count)]


def run(walk: Walk, steps: Sequence[Step]) -> tuple[int, list[str], list[str]]:
    """(steps done, what is wrong after the last, the states on the way)"""
    states: list[str] = []
    for number, step in enumerate(steps, 1):
        found = walk.step(step)
        states.append(walk.state())
        if found:
            return number, found, states
    return len(steps), [], states


def kind(problem: str) -> str:
    """What is wrong, without which camera or window: a shortened walk must
    fail the same way."""
    if problem.startswith("error in the app"):
        return problem.strip().splitlines()[-1][:60]
    text = re.sub(r"^(main window|window \d+): ", "", problem)
    return re.split(r"[\[{(:]| cam-", text)[0]


def shorten(
    steps: Sequence[Step], fails: Callable[[Sequence[Step]], bool], budget_s: float = 60
) -> list[Step]:
    """The fewest of ``steps`` that still fail, leaving out ever smaller parts."""
    kept, part = list(steps), max(1, len(steps) // 2)
    until = time.monotonic() + budget_s
    while time.monotonic() < until:
        at, removed = 0, False
        while at < len(kept) and time.monotonic() < until:
            without = kept[:at] + kept[at + part :]
            if without and fails(without):
                kept, removed = without, True
            else:
                at += part
        if part == 1 and not removed:
            break
        part = max(1, part // 2)
    return kept


def close(win: MainWindow) -> None:
    for window in list(win._detached):
        window.animate_close = False
    win.close()
    with suppress(RuntimeError):
        if Shiboken.isValid(win):
            win.deleteLater()
    QApplication.sendPostedEvents(None, QEvent.Type.DeferredDelete)


__all__ = ["ACTIONS", "GRID_PRESETS", "Walk", "close", "kind", "make_steps", "run", "shorten"]
