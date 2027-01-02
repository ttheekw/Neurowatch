"""Modeless ONVIF controls: leased hold movement and views saved on the camera."""

from __future__ import annotations

import uuid
from typing import Any

from PySide6.QtCore import QEvent, QObject, Qt, Signal
from PySide6.QtGui import QCloseEvent, QHideEvent, QKeyEvent, QResizeEvent
from PySide6.QtWidgets import (
    QComboBox,
    QDialog,
    QFrame,
    QGridLayout,
    QHBoxLayout,
    QLabel,
    QLineEdit,
    QPushButton,
    QScrollArea,
    QSizePolicy,
    QSpinBox,
    QStyle,
    QStyleOptionButton,
    QVBoxLayout,
    QWidget,
)

from neurowatch.dialogs.message import ask
from neurowatch.ipc.ptz_worker import PtzWorker
from neurowatch.theme import apply_dialog_theme, set_button_variant, set_label_role
from neurowatch.utils.threads import retire
from neurowatch.widgets.window_chrome import install_dialog_chrome


def _save_warning(name: str, answer: Any) -> str:
    """What went wrong with a view the camera saved; it chooses the place itself."""
    answer = answer if isinstance(answer, dict) else {}
    if answer.get("replaced"):
        return (
            f"“{name}” is saved, but the camera stored it over “{answer['replaced']}”. "
            "Aim the camera and save that one again."
        )
    if answer.get("position_refused"):
        return (
            f"The camera kept the name “{name}” but did not take the position: "
            "some cameras refuse it when they already point there."
        )
    return ""


class _Warning(QFrame):
    """What needs the user's hand: it stays until they close it."""

    def __init__(self) -> None:
        super().__init__()
        self.setObjectName("ptzWarning")
        self.setAccessibleName("Saved view warning")
        row = QHBoxLayout(self)
        row.setContentsMargins(12, 8, 8, 8)
        self.text = QLabel()
        self.text.setWordWrap(True)
        set_label_role(self.text, "emphasis")
        self.close_button = QPushButton("Close")
        self.close_button.setAccessibleName("Close this warning")
        self.close_button.clicked.connect(self._closed)
        row.addWidget(self.text, 1)
        row.addWidget(self.close_button, 0, Qt.AlignmentFlag.AlignTop)
        self.hide()

    def add(self, text: str) -> None:
        """Below the ones not closed yet."""
        lines = [line for line in self.text.text().split("\n\n") if line and line != text]
        self.text.setText("\n\n".join([*lines, text]))
        self.show()

    def _closed(self) -> None:
        self.hide()
        self.text.clear()


class _ViewRow(QWidget):
    """One saved view: click its name to go there."""

    def __init__(self, token: str, name: str) -> None:
        super().__init__()
        self.token, self.name = token, name
        row = QHBoxLayout(self)
        row.setContentsMargins(0, 0, 0, 0)
        row.setSpacing(6)
        self.go = QPushButton()
        self.go.setStyleSheet("text-align: left;")
        self.go.setToolTip(f"Go to {name}")
        # A long name is cut, never the window widened.
        self.go.setSizePolicy(QSizePolicy.Policy.Ignored, QSizePolicy.Policy.Fixed)
        self.update_here = QPushButton("Update")
        self.update_here.setToolTip("Save where the camera points now as this view")
        self.delete = QPushButton("Delete")
        for button in (self.update_here, self.delete):
            set_button_variant(button, "ghost")
        for button, does in (
            (self.go, "Go to"),
            (self.update_here, "Update"),
            (self.delete, "Delete"),
        ):
            button.setAutoDefault(False)
            button.setAccessibleName(f"{does} {name}")
        row.addWidget(self.go, 1)
        row.addWidget(self.update_here)
        row.addWidget(self.delete)

    def resizeEvent(self, event: QResizeEvent) -> None:
        super().resizeEvent(event)
        option = QStyleOptionButton()
        option.initFrom(self.go)
        area = QStyle.SubElement.SE_PushButtonContents
        room = self.go.style().subElementRect(area, option, self.go).width()
        shown = self.go.fontMetrics().elidedText(self.name, Qt.TextElideMode.ElideRight, room)
        self.go.setText(shown.replace("&", "&&"))


class PtzDialog(QDialog):
    closed = Signal()

    def __init__(
        self, endpoint: str | None, camera_id: str, camera_name: str, parent: QWidget | None = None
    ) -> None:
        super().__init__(parent)
        self.setAttribute(Qt.WidgetAttribute.WA_DeleteOnClose)
        self.setMinimumWidth(420)
        self._caps: dict[str, Any] = {}
        self._keys: set[int] = set()
        self._stopped = False
        self._holding = False
        self._busy = False
        self._last_error = ""
        self._saving = ""
        self.rows: list[_ViewRow] = []
        apply_dialog_theme(self)
        layout = install_dialog_chrome(self, f"PTZ · {camera_name}")
        self.warning = _Warning()
        layout.addWidget(self.warning)
        hint = QLabel(
            "Hold a direction or zoom button to move. Arrow keys and + / - work here. "
            "Release or leave this window to stop."
        )
        hint.setWordWrap(True)
        set_label_role(hint, "hint")
        layout.addWidget(hint)
        self._hint = hint
        # Everything that moves the camera: hidden for one that cannot.
        self.steering = QWidget()
        steering = QVBoxLayout(self.steering)
        steering.setContentsMargins(0, 0, 0, 0)
        controls = QHBoxLayout()
        self.speed = QSpinBox()
        self.speed.setRange(10, 100)
        self.speed.setSingleStep(10)
        self.speed.setValue(50)
        self.speed.setSuffix(" %")
        self.speed.setAccessibleName("PTZ speed")
        controls.addWidget(QLabel("Speed:"))
        controls.addWidget(self.speed)
        controls.addStretch()
        steering.addLayout(controls)
        pad = QGridLayout()
        self.directions: list[QPushButton] = []
        for row, col, text, pan, tilt in (
            (0, 0, "↖", -1, 1),
            (0, 1, "↑", 0, 1),
            (0, 2, "↗", 1, 1),
            (1, 0, "←", -1, 0),
            (1, 2, "→", 1, 0),
            (2, 0, "↙", -1, -1),
            (2, 1, "↓", 0, -1),
            (2, 2, "↘", 1, -1),
        ):
            button = QPushButton(text)
            button.setMinimumSize(58, 38)
            button.setAccessibleName(f"PTZ pan {pan}, tilt {tilt}")
            button.pressed.connect(lambda x=pan, y=tilt: self._move(x, y, 0))
            button.released.connect(self._halt)
            pad.addWidget(button, row, col)
            self.directions.append(button)
        self.stop = QPushButton("Stop")
        set_button_variant(self.stop, "danger")
        self.stop.clicked.connect(self._emergency_stop)
        pad.addWidget(self.stop, 1, 1)
        self.zoom_buttons: list[QPushButton] = []
        for row, text, zoom in ((0, "Zoom +", 1), (2, "Zoom -", -1)):
            button = QPushButton(text)
            button.pressed.connect(lambda z=zoom: self._move(0, 0, z))
            button.released.connect(self._halt)
            pad.addWidget(button, row, 3)
            self.zoom_buttons.append(button)
        self.home = QPushButton("Home")
        self.home.clicked.connect(lambda: self._action("ptz.home"))
        pad.addWidget(self.home, 1, 3)
        steering.addLayout(pad)
        layout.addWidget(self.steering)
        for button in [*self.directions, self.stop, *self.zoom_buttons, self.home]:
            button.installEventFilter(self)
        self.views = QWidget()
        views = QVBoxLayout(self.views)
        views.setContentsMargins(0, 8, 0, 0)
        views.addWidget(QLabel("Saved views · click one to go there"))
        self.no_views = QLabel("None yet. Aim the camera, name the view and save it.")
        self.no_views.setWordWrap(True)
        set_label_role(self.no_views, "hint")
        views.addWidget(self.no_views)
        self._list = QWidget()
        self._rows = QVBoxLayout(self._list)
        self._rows.setContentsMargins(0, 0, 0, 0)
        self._rows.setSpacing(4)
        self._scroll = QScrollArea()
        self._scroll.setFrameShape(QFrame.Shape.NoFrame)
        self._scroll.setWidgetResizable(True)
        self._scroll.setHorizontalScrollBarPolicy(Qt.ScrollBarPolicy.ScrollBarAlwaysOff)
        self._scroll.setWidget(self._list)
        self._scroll.setStyleSheet(
            "QScrollArea, QScrollArea > QWidget > QWidget { background: transparent; }"
        )
        views.addWidget(self._scroll)
        save_row = QHBoxLayout()
        self.name = QLineEdit()
        self.name.setMaxLength(64)
        self.name.setPlaceholderText("Name this view")
        self.name.setAccessibleName("Name of the new view")
        self.name.textChanged.connect(self._controls)
        self.name.returnPressed.connect(self._save_new)
        self.save_new = QPushButton("Save view")
        set_button_variant(self.save_new, "primary")
        self.save_new.clicked.connect(self._save_new)
        save_row.addWidget(self.name, 1)
        save_row.addWidget(self.save_new)
        views.addLayout(save_row)
        layout.addWidget(self.views)
        self.status = QLabel("Asking the camera what it can do…")
        self.status.setWordWrap(True)
        set_label_role(self.status, "hint")
        layout.addWidget(self.status)
        self.refresh = QPushButton("Try again")
        self.refresh.clicked.connect(self._load)
        layout.addWidget(self.refresh)
        for button in self.findChildren(QPushButton):
            button.setAutoDefault(False)
        self._worker = PtzWorker(endpoint, camera_id, str(uuid.uuid4()))
        self._worker.result.connect(self._result)
        self._worker.finished.connect(self._worker.deleteLater)
        self._worker.command("ptz.capabilities")
        self.finished.connect(self._stop_worker)
        self._worker.start()
        retire(self._worker)
        self._show_views([])
        self._show_parts()

    def _load(self) -> None:
        self._halt()
        self._worker.command("ptz.capabilities", {"refresh": True})
        self._last_error = ""
        self.status.setText("Asking the camera what it can do…")

    def _controls(self) -> None:
        for button in self.directions:
            button.setEnabled(bool(self._caps.get("pan_tilt")) and not self._busy)
        for button in self.zoom_buttons:
            button.setEnabled(bool(self._caps.get("zoom")) and not self._busy)
        self.home.setEnabled(bool(self._caps.get("home")) and not self._busy)
        for row in self.rows:
            for button in (row.go, row.update_here, row.delete):
                button.setEnabled(not self._busy)
        self.name.setEnabled(not self._busy)
        self.save_new.setEnabled(
            bool(self._caps.get("presets")) and not self._busy and bool(self.name.text().strip())
        )

    def _show_parts(self) -> None:
        """Only what this camera can do; why, and a way to ask again, if nothing."""
        movable = bool(self._caps.get("pan_tilt") or self._caps.get("zoom"))
        self._hint.setVisible(movable)
        self.steering.setVisible(movable)
        self.views.setVisible(bool(self._caps.get("presets")))
        self.refresh.setVisible(not movable)
        self._controls()

    def _show_views(self, views: list[dict[str, Any]]) -> None:
        """A name being typed below the list stays."""
        for row in self.rows:
            self._rows.removeWidget(row)
            row.setParent(None)
            row.deleteLater()
        self.rows = []
        for view in views:
            row = _ViewRow(view["token"], str(view.get("name") or view["token"]))
            row.go.clicked.connect(lambda _=False, r=row: self._go(r))
            row.update_here.clicked.connect(lambda _=False, r=row: self._replace(r, r.name))
            row.delete.clicked.connect(lambda _=False, r=row: self._delete(r))
            self._rows.addWidget(row)
            self.rows.append(row)
        self.no_views.setVisible(not views)
        self._scroll.setVisible(bool(views))
        # Five views before it scrolls.
        self._scroll.setFixedHeight(
            sum(row.sizeHint().height() + 4 for row in self.rows[:5]) if self.rows else 0
        )
        self._controls()

    def _move(self, pan: float, tilt: float, zoom: float) -> None:
        if self._busy or not (
            ((pan or tilt) and self._caps.get("pan_tilt")) or (zoom and self._caps.get("zoom"))
        ):
            return
        self._holding = True
        speed = self.speed.value() / 100
        self._worker.move(pan * speed, tilt * speed, zoom * speed)
        self._last_error = ""
        self.status.setText("Moving · release to stop")

    def _emergency_stop(self) -> None:
        self._halt()
        self._last_error = ""
        if not self._stopped:
            self._worker.halt(force=True)

    def _halt(self) -> None:
        self._keys.clear()
        self._holding = False
        if self._stopped:
            return
        self._busy = False
        self._controls()
        self._worker.halt()

    def _action(
        self, method: str, params: dict | None = None, waiting: str = "Waiting for the camera…"
    ) -> None:
        if self._busy:
            return
        self._halt()
        self._last_error = ""
        self._busy = self._worker.command(method, params)
        self.status.setText(waiting)
        self._controls()

    def _go(self, row: _ViewRow) -> None:
        self._action("ptz.goto_preset", {"token": row.token}, f"Going to “{row.name}”…")

    def _save_new(self) -> None:
        name = self.name.text().strip()
        if self._busy or not name:
            return
        same = next((row for row in self.rows if row.name == name), None)
        if same is None:
            self._save(name, {})
        else:
            self._replace(same, name)

    def _replace(self, row: _ViewRow, name: str) -> None:
        """The position it held is gone from the camera after this."""
        if ask(
            self,
            "Update this view?",
            f"“{name}” is already saved. Save where the camera points now in its place?",
            yes_text="Update",
            no_text="Cancel",
        ):
            self._save(name, {"token": row.token})

    def _save(self, name: str, where: dict[str, str]) -> None:
        if not self._busy:
            self._saving = name
            self._action("ptz.save_preset", {"name": name, **where}, f"Saving “{name}”…")

    def _delete(self, row: _ViewRow) -> None:
        if ask(
            self,
            "Delete this view?",
            f"“{row.name}” is deleted from the camera, for everyone who uses it.",
            yes_text="Delete",
            no_text="Cancel",
            destructive=True,
        ):
            self._action("ptz.delete_preset", {"token": row.token}, f"Deleting “{row.name}”…")

    def _result(self, method: str, value: Any) -> None:
        if self._stopped:
            return
        # A list asked for meanwhile ends no command that is still waiting.
        if method not in ("ptz.move", "ptz.stop", "ptz.presets"):
            self._busy = False
        if isinstance(value, Exception):
            self._last_error = str(value)
            self.status.setText(self._last_error)
            if method == "ptz.capabilities":
                self._caps = {}
                self._show_parts()
        elif method == "ptz.capabilities":
            self._caps = value
            movable = value.get("pan_tilt") or value.get("zoom")
            self.status.setText("" if movable else "This camera cannot be moved or zoomed.")
            self._show_parts()
            if value.get("presets"):
                self._worker.command("ptz.presets")
        elif method == "ptz.presets":
            self._show_views([view for view in value if view.get("token")])
        elif method in ("ptz.save_preset", "ptz.delete_preset"):
            if method == "ptz.save_preset":
                warning = _save_warning(self._saving, value)
                if warning:
                    self.warning.add(warning)
                refused = isinstance(value, dict) and value.get("position_refused")
                self.status.setText("" if refused else f"“{self._saving}” is saved on the camera.")
                if self.name.text().strip() == self._saving:
                    self.name.clear()
            else:
                self.status.setText("Deleted from the camera.")
            self._worker.command("ptz.presets")
        elif method == "ptz.stop":
            if not self._busy and not self._last_error:
                self.status.setText("Stopped")
        elif method != "ptz.move":
            self.status.setText("The camera is on its way.")
        self._controls()

    def eventFilter(self, watched: QObject, event: QEvent) -> bool:  # noqa: N802
        if self._stopped:
            return super().eventFilter(watched, event)
        if event.type() == QEvent.Type.FocusOut and (self._holding or self._keys):
            self._halt()
        if isinstance(event, QKeyEvent) and event.key() in (
            Qt.Key.Key_Up,
            Qt.Key.Key_Down,
            Qt.Key.Key_Left,
            Qt.Key.Key_Right,
            Qt.Key.Key_Plus,
            Qt.Key.Key_Minus,
            Qt.Key.Key_Equal,
            Qt.Key.Key_Space,
        ):
            if event.type() == QEvent.Type.KeyPress:
                self.keyPressEvent(event)
                return True
            if event.type() == QEvent.Type.KeyRelease:
                self.keyReleaseEvent(event)
                return True
        return super().eventFilter(watched, event)

    def event(self, event: QEvent) -> bool:
        if event.type() == QEvent.Type.WindowDeactivate and hasattr(self, "_worker"):
            self._halt()
        elif event.type() == QEvent.Type.WindowActivate and hasattr(self, "_worker"):
            self._list_again()
        return super().event(event)

    def _list_again(self) -> None:
        """Views may have been saved or deleted in a browser meanwhile."""
        if not self._stopped and not self._busy and self._caps.get("presets"):
            self._worker.command("ptz.presets")

    def hideEvent(self, event: QHideEvent) -> None:
        self._halt()
        super().hideEvent(event)

    def keyPressEvent(self, event: QKeyEvent) -> None:
        if event.key() in (
            Qt.Key.Key_Up,
            Qt.Key.Key_Down,
            Qt.Key.Key_Left,
            Qt.Key.Key_Right,
            Qt.Key.Key_Plus,
            Qt.Key.Key_Minus,
            Qt.Key.Key_Equal,
        ):
            if not event.isAutoRepeat() and not isinstance(
                self.focusWidget(), (QLineEdit, QComboBox, QSpinBox)
            ):
                self._keys.add(event.key())
                self._key_move()
            event.accept()
        elif event.key() == Qt.Key.Key_Space:
            self._emergency_stop()
        else:
            super().keyPressEvent(event)

    def keyReleaseEvent(self, event: QKeyEvent) -> None:
        if event.key() in self._keys and not event.isAutoRepeat():
            self._keys.discard(event.key())
            self._key_move()
        else:
            super().keyReleaseEvent(event)

    def _key_move(self) -> None:
        pan = int(Qt.Key.Key_Right in self._keys) - int(Qt.Key.Key_Left in self._keys)
        tilt = int(Qt.Key.Key_Up in self._keys) - int(Qt.Key.Key_Down in self._keys)
        zoom = int(bool(self._keys & {Qt.Key.Key_Plus, Qt.Key.Key_Equal})) - int(
            Qt.Key.Key_Minus in self._keys
        )
        if pan or tilt or zoom:
            self._move(pan, tilt, zoom)
        else:
            self._halt()

    def _stop_worker(self) -> None:
        if not self._stopped:
            self._stopped = True
            self._worker.result.disconnect(self._result)
            self._worker.shutdown()
            retire(self._worker)
            self.closed.emit()

    def closeEvent(self, event: QCloseEvent) -> None:
        self._stop_worker()
        super().closeEvent(event)
