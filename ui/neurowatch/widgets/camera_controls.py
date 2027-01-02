"""What can be done with the tile picked on the wall, in one small box: move
and zoom the camera, its saved views, its sound, and talking through it; for a
SMARTV, Play and Stop.

``CameraControls`` sits under the camera list. Where there is no camera list
(the compact view, an extra window), a ``ControlsOverlay`` shows one over the
video while the mouse moves. Both are apart from the wall: no tile is changed
or made again for them.
"""

from __future__ import annotations

import logging
import time
import uuid
from collections.abc import Callable
from dataclasses import dataclass
from typing import Any

from PySide6.QtCore import QEvent, QObject, QPoint, Qt, QTimer, Signal
from PySide6.QtGui import QCursor, QHideEvent
from PySide6.QtWidgets import (
    QGridLayout,
    QHBoxLayout,
    QLabel,
    QMenu,
    QPushButton,
    QSizePolicy,
    QSlider,
    QVBoxLayout,
    QWidget,
)

from neurowatch.ipc.auth import may
from neurowatch.ipc.ptz_worker import PtzWorker
from neurowatch.ipc.talk_worker import TalkWorker
from neurowatch.theme import themed_menu
from neurowatch.utils.threads import retire
from neurowatch.widgets.cell_widget import AUDIO_NONE, AUDIO_ON

logger = logging.getLogger(__name__)

#: A press shorter than this is a tap: talking goes on until the next one.
HOLD_S = 0.35
#: The box over the video goes this long after the mouse last moved.
OVERLAY_SHOWN_S = 2.5
_OVERLAY_POLL_MS = 150
_OVERLAY_WIDTH = 210
_OVERLAY_MARGIN = 12

#: Rows of the pad: text, name, pan, tilt.
_PAD = (
    (0, 1, "▲", "Tilt up", 0, 1),
    (1, 0, "◀", "Pan left", -1, 0),
    (1, 2, "▶", "Pan right", 1, 0),
    (2, 1, "▼", "Tilt down", 0, -1),
)

_STYLE = """
QWidget#cameraControls { background: #0d0d1a; border-top: 1px solid #1a1a30; }
QWidget#cameraControls[over="true"] {
    background: rgba(13, 13, 26, 215); border: 1px solid #2a2a48; border-radius: 8px;
}
QWidget#controlsPart { background: transparent; border: none; }
QWidget#cameraControls QLabel {
    color: #8a8aa4; font-size: 10px; background: transparent; border: none;
}
QWidget#cameraControls QLabel#controlsName { color: #c0c0d4; font-size: 11px; font-weight: bold; }
QWidget#cameraControls QPushButton {
    background: #1a1a2e; color: #c0c0d4; border: 1px solid #2c2c4a;
    border-radius: 4px; padding: 5px 8px; font-size: 11px;
}
QWidget#cameraControls QPushButton:hover { background: #26264a; }
QWidget#cameraControls QPushButton:pressed { background: #1d3a6e; border-color: #4e9af1; }
QWidget#cameraControls QPushButton:disabled { color: #505068; }
QWidget#cameraControls QPushButton[pad="true"] { font-size: 14px; padding: 0; }
QWidget#cameraControls QPushButton[on="true"] {
    background: #14532d; color: #bbf7d0; border-color: #22c55e;
}
QWidget#cameraControls QPushButton[talking="true"] {
    background: #7f1d1d; color: #fee2e2; border-color: #ef4444;
}
QWidget#cameraControls QPushButton#controlsClose {
    background: transparent; border: none; padding: 0 4px; font-size: 13px;
}
QWidget#cameraControls QSlider { background: transparent; border: none; }
QWidget#cameraControls QSlider::groove:horizontal {
    height: 4px; background: #2c2c4a; border-radius: 2px;
}
QWidget#cameraControls QSlider::handle:horizontal {
    width: 12px; margin: -5px 0; border-radius: 6px; background: #4e9af1;
}
"""


@dataclass(frozen=True)
class ControlsTarget:
    """The tile the controls are for: a camera, or a SMARTV (``smart``)."""

    tile_id: str
    name: str
    smart: bool = False
    #: A SMARTV set to Play in its tile.
    play: bool = False


class CameraControls(QWidget):
    #: Hear this camera, or stop (cam_id): as the tile's speaker.
    listen_toggled = Signal(str)
    play_requested = Signal(str, bool)  # a SMARTV's tile id, on
    #: Its window with everything about saved views (cam_id).
    views_requested = Signal(str)
    close_requested = Signal()
    #: What it offers changed, so its size may have, too.
    changed = Signal()

    def __init__(
        self,
        endpoint: Callable[[], str],
        parent: QWidget | None = None,
        *,
        over_video: bool = False,
    ) -> None:
        super().__init__(parent)
        self.setObjectName("cameraControls")
        self.setProperty("over", over_video)
        self.setAttribute(Qt.WidgetAttribute.WA_StyledBackground)
        self.setStyleSheet(_STYLE)
        self._endpoint = endpoint
        self._target: ControlsTarget | None = None
        self._operator = False
        self._sound = AUDIO_NONE
        self._caps: dict[str, Any] = {}
        self._asking = False
        self._problem = ""
        self._presets: list[dict[str, Any]] = []
        self._moving = False
        self._menu_open = False
        self._views_menu: QMenu | None = None
        self._ptz: PtzWorker | None = None
        self._talk: TalkWorker | None = None
        self._talking = False
        self._talk_pressed_at: float | None = None
        self._talk_ends = False
        #: "yes", "no" or "unknown": has the camera a speaker? Empty until the
        #: recorder answered, so Talk never shows and then goes away.
        self._speaker = ""

        layout = QVBoxLayout(self)
        layout.setContentsMargins(8, 6, 8, 8)
        layout.setSpacing(6)
        head = QHBoxLayout()
        head.setSpacing(4)
        self.name = QLabel()
        self.name.setObjectName("controlsName")
        self.name.setTextFormat(Qt.TextFormat.PlainText)
        self.name.setSizePolicy(QSizePolicy.Policy.Ignored, QSizePolicy.Policy.Preferred)
        head.addWidget(self.name, 1)
        self.close_button = self._button("×", "Close these controls")
        self.close_button.setObjectName("controlsClose")
        self.close_button.clicked.connect(self.close_requested)
        self.close_button.setVisible(not over_video)
        head.addWidget(self.close_button)
        layout.addLayout(head)

        self.pad = QWidget()
        self.pad.setObjectName("controlsPart")
        pad = QGridLayout(self.pad)
        pad.setContentsMargins(0, 0, 0, 0)
        pad.setSpacing(4)
        self.directions: dict[str, QPushButton] = {}
        for row, column, text, label, pan, tilt in _PAD:
            button = self._hold_button(text, label, pan, tilt, 0)
            pad.addWidget(button, row, column)
            self.directions[label] = button
        self.home = self._button("⌂", "Home position")
        self.home.setProperty("pad", True)
        self.home.setFixedSize(42, 34)
        self.home.clicked.connect(lambda: self._command("ptz.home"))
        pad.addWidget(self.home, 1, 1)
        pad.setColumnStretch(3, 1)
        self.zoom_in = self._hold_button("+", "Zoom in", 0, 0, 1)
        self.zoom_out = self._hold_button("-", "Zoom out", 0, 0, -1)
        pad.addWidget(self.zoom_in, 0, 4)
        pad.addWidget(self.zoom_out, 2, 4)
        layout.addWidget(self.pad)

        self.speed_row = QWidget()
        self.speed_row.setObjectName("controlsPart")
        speed = QHBoxLayout(self.speed_row)
        speed.setContentsMargins(0, 0, 0, 0)
        speed.addWidget(QLabel("Speed"))
        self.speed = QSlider(Qt.Orientation.Horizontal)
        self.speed.setRange(1, 10)
        self.speed.setValue(5)
        self.speed.setFocusPolicy(Qt.FocusPolicy.TabFocus)
        self.speed.setAccessibleName("Camera speed")
        speed.addWidget(self.speed, 1)
        layout.addWidget(self.speed_row)

        self.views = self._button("Saved views  ▾", "Go to a view saved on the camera")
        self.views.clicked.connect(self._open_views)
        layout.addWidget(self.views)

        actions = QHBoxLayout()
        actions.setSpacing(4)
        self.sound = self._button("Sound", "Hear this camera")
        self.sound.clicked.connect(self._toggle_sound)
        actions.addWidget(self.sound, 1)
        self.talk = self._button(
            "Talk",
            "Talk through the camera's speaker: click to start and click to stop, "
            "or hold while you speak",
        )
        self.talk.pressed.connect(self._talk_down)
        self.talk.released.connect(self._talk_up)
        actions.addWidget(self.talk, 1)
        self.play = self._button("Play", "Play this SMARTV in its tile")
        self.play.clicked.connect(self._toggle_play)
        actions.addWidget(self.play, 1)
        layout.addLayout(actions)

        self.note = QLabel()
        self.note.setTextFormat(Qt.TextFormat.PlainText)
        self.note.setWordWrap(True)
        layout.addWidget(self.note)
        self._show()

    # ------------------------------------------------------------------
    # What it is for
    # ------------------------------------------------------------------

    @property
    def target(self) -> ControlsTarget | None:
        return self._target

    def set_target(self, target: ControlsTarget | None) -> None:
        previous, self._target = self._target, target
        was_operator, self._operator = self._operator, may("operator")
        if target == previous and was_operator == self._operator:
            return
        if (
            target is None
            or previous is None
            or target.tile_id != previous.tile_id
            or was_operator != self._operator  # somebody else signed in
        ):
            self._let_go()
            self._sound = AUDIO_NONE
            self._speaker = ""
            if target is not None and not target.smart and may("operator"):
                self._ptz = PtzWorker(self._endpoint() or None, target.tile_id, str(uuid.uuid4()))
                self._ptz.result.connect(self._result)
                self._ptz.start()
                self._ask_speaker()  # first: answered from memory, at once
                self._ask()
        self._show()

    def ask_again(self) -> None:
        """The tile was picked once more: ask a camera that did not answer."""
        if self._ptz is not None and self._problem and not self._caps and not self._asking:
            self._ask()
            self._show()

    def refresh_views(self) -> None:
        """Its saved views may have been changed elsewhere."""
        if self._ptz is not None and self._caps.get("presets"):
            self._ptz.command("ptz.presets")

    def set_sound(self, state: str) -> None:
        """As the tile's speaker: ``AUDIO_NONE``, ``AUDIO_AVAILABLE`` or ``AUDIO_ON``."""
        if state != self._sound:
            self._sound = state
            self._show()

    @property
    def movable(self) -> bool:
        return bool(self._caps.get("pan_tilt") or self._caps.get("zoom"))

    @property
    def useful(self) -> bool:
        """There is something to show over the video. A talk button alone is
        not: the recorder may not know yet whether the camera has a speaker."""
        if self._target is None:
            return False
        if self._target.smart:
            return may("operator")
        return self.movable or self._sound != AUDIO_NONE

    @property
    def engaged(self) -> bool:
        """In use right now: it must not hide."""
        return self._moving or self._menu_open or self._talk_pressed_at is not None or self._talking

    def shutdown(self) -> None:
        self._target = None
        self._let_go()

    # ------------------------------------------------------------------
    # Look
    # ------------------------------------------------------------------

    def _button(self, text: str, tip: str) -> QPushButton:
        button = QPushButton(text)
        button.setToolTip(tip)
        button.setAccessibleName(tip.split(":")[0])
        # A click leaves the keyboard with the wall (Esc, F11, layouts).
        button.setFocusPolicy(Qt.FocusPolicy.TabFocus)
        return button

    def _hold_button(self, text: str, label: str, pan: int, tilt: int, zoom: int) -> QPushButton:
        button = self._button(text, label)
        button.setToolTip(f"{label}: hold to move")
        button.setProperty("pad", True)
        button.setFixedSize(42, 34)
        button.pressed.connect(lambda: self._move(pan, tilt, zoom))
        button.released.connect(self._halt)
        return button

    def _show(self) -> None:
        target = self._target
        camera = target is not None and not target.smart
        operator = may("operator")
        self.name.setText(target.name if target else "")
        self.name.setToolTip(target.name if target else "")
        self.pad.setVisible(camera and self.movable)
        self.speed_row.setVisible(camera and self.movable)
        for button in self.directions.values():
            button.setEnabled(bool(self._caps.get("pan_tilt")))
        self.home.setEnabled(bool(self._caps.get("home")))
        self.zoom_in.setEnabled(bool(self._caps.get("zoom")))
        self.zoom_out.setEnabled(bool(self._caps.get("zoom")))
        self.views.setVisible(camera and self.movable and bool(self._caps.get("presets")))
        self.sound.setVisible(camera and self._sound != AUDIO_NONE)
        self.sound.setText("Sound on" if self._sound == AUDIO_ON else "Sound off")
        self._mark(self.sound, "on", self._sound == AUDIO_ON)
        self.talk.setVisible(camera and operator and self._speaker not in ("", "no"))
        self.play.setVisible(target is not None and target.smart and operator)
        if target is not None:
            self.play.setText("Stop" if target.play else "Play")
        note = self._problem or ("Asking the camera what it can do…" if self._asking else "")
        self.note.setText(note)
        self.note.setVisible(bool(note))
        self.changed.emit()

    @staticmethod
    def _mark(button: QPushButton, name: str, value: bool) -> None:
        if button.property(name) != value:
            button.setProperty(name, value)
            button.style().unpolish(button)
            button.style().polish(button)

    # ------------------------------------------------------------------
    # Moving
    # ------------------------------------------------------------------

    def _ask(self) -> None:
        if self._ptz is not None:
            self._problem = ""
            self._asking = self._ptz.command("ptz.capabilities")

    def _ask_speaker(self) -> None:
        """What the recorder remembers; the camera itself is not asked."""
        if self._ptz is not None:
            self._ptz.command("talk.probe", {"known": True})

    def _move(self, pan: int, tilt: int, zoom: int) -> None:
        if self._ptz is None:
            return
        speed = self.speed.value() / 10
        self._moving = True
        self._ptz.move(pan * speed, tilt * speed, zoom * speed)

    def _halt(self) -> None:
        if self._moving and self._ptz is not None:
            self._ptz.halt()
        self._moving = False

    def _command(self, method: str, params: dict[str, Any] | None = None) -> None:
        if self._ptz is not None:
            self._problem = ""
            self._ptz.command(method, params)
            self._show()

    def _result(self, method: str, value: Any) -> None:
        if self.sender() is not None and self.sender() is not self._ptz:
            return  # of the camera picked before
        if method == "talk.probe":
            known = value.get("speaker") if isinstance(value, dict) else None
            self._speaker = str(known or "unknown")
            self._show()
            return
        if method == "ptz.capabilities":
            self._asking = False
        if isinstance(value, Exception):
            logger.debug("%s: %s", method, value)
            if method == "ptz.capabilities":
                self._problem = "Could not ask this camera whether it can move."
                self.note.setToolTip(str(value))
            elif method != "ptz.stop":
                self._moving = False
                self._problem = str(value)
        elif method == "ptz.capabilities":
            self._caps = value if isinstance(value, dict) else {}
            self.refresh_views()
        elif method == "ptz.presets":
            self._presets = [view for view in value if view.get("token")]
            if self._views_menu is not None:
                self._fill_views(self._views_menu)
        else:
            if self._problem and method == "ptz.move":
                self._problem = ""
                self._show()
            return
        self._show()

    def _open_views(self) -> None:
        menu = self.views_menu()
        self._menu_open = True
        # What was known shows at once; the camera's own list replaces it while
        # the menu is open, with views saved in a browser or another window.
        self._views_menu = menu
        self.refresh_views()
        menu.exec(self.views.mapToGlobal(QPoint(0, self.views.height())))
        self._views_menu = None
        self._menu_open = False
        menu.deleteLater()

    def views_menu(self) -> QMenu:
        menu = themed_menu(self)
        self._fill_views(menu)
        return menu

    def _fill_views(self, menu: QMenu) -> None:
        menu.clear()
        for view in self._presets:
            token = view["token"]
            menu.addAction(
                str(view.get("name") or token).replace("&", "&&"),
                lambda t=token: self._command("ptz.goto_preset", {"token": t}),
            )
        if self._presets:
            menu.addSeparator()
        menu.addAction("Save or edit views…", self._edit_views)

    def _edit_views(self) -> None:
        if self._target is not None:
            self.views_requested.emit(self._target.tile_id)

    # ------------------------------------------------------------------
    # Sound, talk, SMARTV
    # ------------------------------------------------------------------

    def _toggle_sound(self) -> None:
        if self._target is not None:
            self.listen_toggled.emit(self._target.tile_id)

    def _toggle_play(self) -> None:
        if self._target is not None:
            self.play_requested.emit(self._target.tile_id, not self._target.play)

    def _talk_down(self) -> None:
        if self._target is None or self._talk_pressed_at is not None:
            return
        self._talk_pressed_at = time.monotonic()
        self._talk_ends = self._talking
        if self._talk_ends:
            return
        if self._talk is None:
            client = f"desktop-{uuid.uuid4().hex[:12]}"
            self._talk = TalkWorker(self._endpoint() or None, self._target.tile_id, client)
            self._talk.state.connect(self._talk_state)
            self._talk.start()
        self._talking = True
        self._problem = ""
        self._talk.press()
        self._talk_look("Starting…")

    def _talk_up(self) -> None:
        if self._talk_pressed_at is None:
            return
        held = time.monotonic() - self._talk_pressed_at >= HOLD_S
        self._talk_pressed_at = None
        if held or self._talk_ends:
            self._stop_talking()

    def _stop_talking(self) -> None:
        self._talk_pressed_at = None
        if self._talking and self._talk is not None:
            self._talk.release()
        self._talking = False
        self._talk_look("Talk")

    def _talk_state(self, state: str, detail: str) -> None:
        if self.sender() is not None and self.sender() is not self._talk:
            return
        if state == "talking" and self._talking:
            self._talk_look("Stop talking")
        elif state == "error":
            self._talking = False
            self._problem = f"Could not talk: {detail}"
            self._ask_speaker()  # the camera may just have said it has none
            self._talk_look("Talk")
            self._show()

    def _talk_look(self, text: str) -> None:
        self.talk.setText(text)
        self._mark(self.talk, "talking", self._talking)

    # ------------------------------------------------------------------
    # Never left moving or listening
    # ------------------------------------------------------------------

    def _let_go(self) -> None:
        self._halt()
        self._stop_talking()
        if self._ptz is not None:
            self._ptz.result.disconnect(self._result)
            self._ptz.shutdown()
            retire(self._ptz)
            self._ptz = None
        if self._talk is not None:
            self._talk.state.disconnect(self._talk_state)
            self._talk.shutdown()
            retire(self._talk)
            self._talk = None
        self._caps, self._presets = {}, []
        self._asking, self._problem = False, ""
        self.note.setToolTip("")

    def event(self, event: QEvent) -> bool:
        if event.type() == QEvent.Type.WindowDeactivate and hasattr(self, "note"):
            self._halt()
            self._stop_talking()
        return super().event(event)

    def hideEvent(self, event: QHideEvent) -> None:
        self._halt()
        self._stop_talking()
        super().hideEvent(event)


class ControlsOverlay(QObject):
    """Shows ``controls`` over a wall's lower right corner while the mouse
    moves there. ``target`` names the tile they are for, ``active`` whether
    this wall needs them (it has no camera list beside it)."""

    #: About to show: the owner gives the controls what else they need.
    showing = Signal()

    def __init__(
        self,
        wall: QWidget,
        controls: CameraControls,
        target: Callable[[], ControlsTarget | None],
        active: Callable[[], bool] = lambda: True,
        clock: Callable[[], float] = time.monotonic,
    ) -> None:
        super().__init__(wall)
        self.controls = controls
        self._wall = wall
        self._target = target
        self._active = active
        self._clock = clock
        self._last: QPoint | None = None
        self._until = 0.0
        self._wanted = False
        controls.setParent(wall.parentWidget())
        controls.setFixedWidth(_OVERLAY_WIDTH)
        controls.hide()
        controls.changed.connect(self._place)
        wall.installEventFilter(self)
        self._timer = QTimer(self)
        self._timer.setInterval(_OVERLAY_POLL_MS)
        self._timer.timeout.connect(self.tick)
        if wall.isVisible():
            self._timer.start()

    def tick(self, pos: QPoint | None = None) -> None:
        pos = QCursor.pos() if pos is None else pos
        moved = self._last is not None and pos != self._last
        self._last = pos
        target = self._target() if self._active() else None
        if target is None:
            self._hide()
            return
        now = self._clock()
        over = self.controls.isVisible() and self.controls.rect().contains(
            self.controls.mapFromGlobal(pos)
        )
        if (
            over
            or self.controls.engaged
            or (moved and self._wall.rect().contains(self._wall.mapFromGlobal(pos)))
        ):
            self._until = now + OVERLAY_SHOWN_S
        if now >= self._until:
            self._hide()
            return
        self._wanted = True
        self.controls.set_target(target)
        self.showing.emit()
        self._place()

    def shutdown(self) -> None:
        self._timer.stop()
        self._hide()
        self.controls.shutdown()

    def _hide(self) -> None:
        self._wanted = False
        if not self.controls.isHidden():
            self.controls.hide()

    def _place(self) -> None:
        if not self._wanted or not self.controls.useful:
            if not self.controls.isHidden():
                self.controls.hide()
            return
        wall = self._wall.geometry()
        self.controls.adjustSize()
        size = self.controls.size()
        self.controls.move(
            wall.right() - size.width() - _OVERLAY_MARGIN + 1,
            wall.bottom() - size.height() - _OVERLAY_MARGIN + 1,
        )
        if self.controls.isHidden():
            self.controls.show()
            self.controls.raise_()

    def eventFilter(self, watched: QObject, event: QEvent) -> bool:  # noqa: N802
        if watched is self._wall:
            if event.type() == QEvent.Type.Show:
                self._timer.start()
            elif event.type() == QEvent.Type.Hide:
                self._timer.stop()
                self._hide()
            elif event.type() == QEvent.Type.Resize:
                self._place()
        return False
