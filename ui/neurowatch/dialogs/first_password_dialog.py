"""Set First Password: a new camera that nobody has given a password yet.

Opened from the Add Camera dialog's search. The recorder is asked first
whether it can set the password of this camera (``camera.first_password.plan``,
which changes nothing). If so, the operator chooses a password, confirms that
it is saved, and the recorder sets it in the background; otherwise the dialog
says what to do instead (``models.camera_first_password``).

A camera without a known password needs a factory reset, so nothing is sent
before "I saved this password" is ticked, and the dialog stays open from the
moment the password is on its way until the recorder says how it ended.
"""

from __future__ import annotations

import base64

from PySide6.QtCore import Qt, QUrl, Signal
from PySide6.QtGui import QDesktopServices, QGuiApplication
from PySide6.QtWidgets import (
    QCheckBox,
    QDialog,
    QFormLayout,
    QHBoxLayout,
    QLabel,
    QLineEdit,
    QPushButton,
    QVBoxLayout,
    QWidget,
)

from neurowatch.ipc.sync_client import BackendOfflineError, IpcError, SyncIpcClient
from neurowatch.models.camera_first_password import (
    USERNAME,
    FirstPasswordPlan,
    FirstPasswordStatus,
    advice_for,
    can_ask,
    family_of,
    password_problem,
    suggest_password,
    web_page_url,
)
from neurowatch.models.discovery import Candidate
from neurowatch.theme import (
    apply_dialog_theme,
    set_button_variant,
    set_label_role,
    set_status_tone,
)
from neurowatch.utils.threads import Worker, retire
from neurowatch.widgets.window_chrome import install_dialog_chrome

#: What the Add Camera dialog does next (``FirstPasswordDialog.outcome``).
SET = "set"
LABEL_CODE = "label_code"

#: The recorder asks the camera a few questions before it answers.
_PLAN_TIMEOUT_S = 25.0


class _PlanWorker(Worker):
    """Asks whether the recorder can set this camera's password."""

    done = Signal(object)  # dict, or Exception

    def __init__(self, endpoint: str | None, params: dict) -> None:
        super().__init__()
        self._endpoint = endpoint
        self._params = params

    def run(self) -> None:
        try:
            client = SyncIpcClient(endpoint=self._endpoint)
            self.done.emit(
                client.call("camera.first_password.plan", self._params, timeout=_PLAN_TIMEOUT_S)
            )
        except Exception as e:
            self.done.emit(e)


class _SetWorker(Worker):
    """Sets the password and follows the job to its end. The password goes
    only into the start request."""

    progress = Signal(object)  # camera.first_password.status dict
    done = Signal(object)  # the final dict, or Exception

    POLL_MS = 400
    #: Polls before giving up on the end (a job ends within about a minute).
    MAX_POLLS = 300

    def __init__(self, endpoint: str | None, params: dict, password: str) -> None:
        super().__init__()
        self._endpoint = endpoint
        self._params = params
        self._password = password
        self._stopping = False

    def stop(self) -> None:
        self._stopping = True

    def run(self) -> None:
        status: dict = {}
        try:
            client = SyncIpcClient(endpoint=self._endpoint)
            params = {
                **self._params,
                "saved": True,
                "password_b64": base64.b64encode(self._password.encode()).decode(),
            }
            self._password = ""
            status = client.call("camera.first_password.start", params)
            params.clear()
            self.progress.emit(status)
            job = {"job_id": status["job_id"]}
            cancelled = False
            for _ in range(self.MAX_POLLS):
                if status.get("state") != "running":
                    break
                self.msleep(self.POLL_MS)
                if self._stopping and not cancelled:
                    cancelled = True
                    client.call("camera.first_password.cancel", job)
                status = client.call("camera.first_password.status", job)
                self.progress.emit(status)
            self.done.emit(status)
        except Exception as e:
            # Once a job was started, losing the recorder leaves it open
            # whether the camera has the password.
            self.done.emit({**status, "state": "unsure", "message": _LOST} if status else e)


_LOST = (
    "The recorder stopped answering while the password was being set. The camera may have it: "
    "keep the password you saved, search again and sign in with it."
)


class FirstPasswordDialog(QDialog):
    """Sets one new camera's password, or says how to."""

    def __init__(
        self, candidate: Candidate, endpoint: str | None, parent: QWidget | None = None
    ) -> None:
        super().__init__(parent)
        self._candidate = candidate
        self._endpoint = endpoint
        self._family = family_of(candidate)
        self._plan_worker: _PlanWorker | None = None
        self._set_worker: _SetWorker | None = None
        self._sent = False
        self._close_when_stopped = False
        #: ``SET``, ``LABEL_CODE`` or None (nothing more to do).
        self.outcome: str | None = None

        self.setWindowTitle("Set First Password")
        self.setMinimumWidth(500)
        apply_dialog_theme(self)
        layout = install_dialog_chrome(self, "Set First Password")
        layout.setSpacing(10)

        self.intro = _text(
            f"{candidate.title} at {candidate.address} is new: nobody has set its password yet, "
            "so it cannot be added."
        )
        layout.addWidget(self.intro)
        self.mac_label = _text(f"MAC address {candidate.mac}" if candidate.mac else "")
        self.mac_label.setVisible(bool(candidate.mac))
        set_label_role(self.mac_label, "hint")
        layout.addWidget(self.mac_label)

        self._form = self._build_form()
        layout.addWidget(self._form)
        self._advice = self._build_advice()
        layout.addWidget(self._advice)
        self.status = _text("")
        layout.addWidget(self.status)
        layout.addLayout(self._build_buttons())
        self._check()

        if can_ask(candidate):
            self._ask_plan()
        else:
            self._show_advice("")

    # -- What it shows ---------------------------------------------------

    def _build_form(self) -> QWidget:
        box = QWidget()
        layout = QVBoxLayout(box)
        layout.setContentsMargins(0, 0, 0, 0)
        layout.setSpacing(8)
        form = QFormLayout()
        form.addRow("User name:", QLabel(USERNAME))
        self.password_edit = QLineEdit()
        self.password_edit.setAccessibleName("New password")
        form.addRow("New password:", self.password_edit)
        self.repeat_edit = QLineEdit()
        self.repeat_edit.setAccessibleName("New password again")
        form.addRow("Type it again:", self.repeat_edit)
        layout.addLayout(form)

        row = QHBoxLayout()
        self.show_box = QCheckBox("Show password")
        self.show_box.toggled.connect(self._show_password)
        row.addWidget(self.show_box)
        row.addStretch(1)
        self.suggest_button = QPushButton("Suggest One")
        self.suggest_button.setToolTip("Fill in a random password that this camera takes")
        set_button_variant(self.suggest_button, "secondary")
        self.suggest_button.clicked.connect(self._suggest)
        row.addWidget(self.suggest_button)
        self.copy_button = QPushButton("Copy")
        self.copy_button.setToolTip("Copy the password, to save it in your password manager")
        set_button_variant(self.copy_button, "secondary")
        self.copy_button.clicked.connect(self._copy)
        row.addWidget(self.copy_button)
        layout.addLayout(row)

        warning = _text(
            "Save this password now. Without it, the camera can only be used again after a "
            "factory reset."
        )
        set_status_tone(warning, "warning")
        layout.addWidget(warning)
        self.saved_box = QCheckBox("I saved this password")
        self.saved_box.toggled.connect(self._check)
        layout.addWidget(self.saved_box)
        for edit in (self.password_edit, self.repeat_edit):
            edit.setEchoMode(QLineEdit.EchoMode.Password)
            edit.textChanged.connect(self._on_password_edited)
        box.hide()
        return box

    def _build_advice(self) -> QWidget:
        box = QWidget()
        layout = QVBoxLayout(box)
        layout.setContentsMargins(0, 0, 0, 0)
        layout.setSpacing(8)
        self.advice = advice_for(self._candidate)
        self.steps: list[QLabel] = []
        for number, step in enumerate(self.advice.steps, 1):
            row = QHBoxLayout()
            row.setSpacing(8)
            mark = QLabel(f"{number}.")
            row.addWidget(mark, alignment=Qt.AlignmentFlag.AlignTop)
            label = _text(step)
            self.steps.append(label)
            row.addWidget(label, stretch=1)
            layout.addLayout(row)
        box.hide()
        return box

    def _build_buttons(self) -> QHBoxLayout:
        row = QHBoxLayout()
        row.addStretch(1)
        self.close_button = QPushButton("Cancel")
        set_button_variant(self.close_button, "secondary")
        self.close_button.setAutoDefault(False)
        self.close_button.clicked.connect(self.reject)
        row.addWidget(self.close_button)
        self.page_button = QPushButton("Open Camera Page")
        self.page_button.clicked.connect(self._open_page)
        self.code_button = QPushButton("Use Label Code")
        self.code_button.clicked.connect(self._use_label_code)
        self.set_button = QPushButton("Set Password")
        self.set_button.clicked.connect(self._set_password)
        for button in (self.page_button, self.code_button, self.set_button):
            set_button_variant(button, "primary")
            button.setAutoDefault(False)
            button.hide()
            row.addWidget(button)
        return row

    def _say(self, tone: str, text: str) -> None:
        set_status_tone(self.status, tone)
        self.status.setText(text)
        self.status.setVisible(bool(text))

    def _show_advice(self, why: str) -> None:
        self._say("info", why)
        self._form.hide()
        self.set_button.hide()
        self._advice.show()
        self.close_button.setText("Close")
        self.code_button.setVisible(self.advice.label_code)
        self.page_button.setVisible(
            self.advice.web_page and web_page_url(self._candidate.address) is not None
        )

    def _show_form(self) -> None:
        self._say("info", "")
        self._advice.hide()
        self._form.show()
        self.set_button.show()
        self.password_edit.setFocus(Qt.FocusReason.OtherFocusReason)
        self._check()

    # -- Can the recorder set it? -----------------------------------------

    def _camera(self) -> dict:
        return {
            "family": self._family,
            "address": self._candidate.address,
            "mac": self._candidate.mac,
        }

    def _ask_plan(self) -> None:
        self._say("info", "Asking the camera how its password can be set…")
        worker = _PlanWorker(self._endpoint, self._camera())
        worker.done.connect(self._on_plan)
        self._plan_worker = worker
        worker.start()

    def _on_plan(self, result: object) -> None:
        self._plan_worker = None
        if isinstance(result, BackendOfflineError):
            self._show_advice("The recorder is not answering, so the camera was not asked.")
        elif isinstance(result, IpcError):
            self._show_advice(result.message)
        elif not isinstance(result, dict):
            self._show_advice("NeuroWatch could not ask this camera.")
        else:
            plan = FirstPasswordPlan.from_dict(result)
            if plan.can_set:
                self._show_form()
            else:
                self._show_advice(plan.message)

    # -- The password ------------------------------------------------------

    def _show_password(self, on: bool) -> None:
        mode = QLineEdit.EchoMode.Normal if on else QLineEdit.EchoMode.Password
        self.password_edit.setEchoMode(mode)
        self.repeat_edit.setEchoMode(mode)

    def _suggest(self) -> None:
        password = suggest_password()
        self.show_box.setChecked(True)  # it has to be read to be saved
        self.password_edit.setText(password)
        self.repeat_edit.setText(password)

    def _copy(self) -> None:
        QGuiApplication.clipboard().setText(self.password_edit.text())

    def _on_password_edited(self) -> None:
        # Another password: it is not saved yet.
        self.saved_box.setChecked(False)
        self._check()

    def problem(self) -> str | None:
        """Why the password cannot be sent yet, or None."""
        password = self.password_edit.text()
        if not password:
            return "Choose a password."
        problem = password_problem(password)
        if problem:
            return problem
        if not self.repeat_edit.text():
            return "Type the password again."
        if self.repeat_edit.text() != password:
            return "The two passwords are not the same."
        return None

    def _check(self) -> None:
        problem = self.problem()
        busy = self._set_worker is not None
        self.saved_box.setEnabled(problem is None and not busy)
        self.copy_button.setEnabled(problem is None)
        self.set_button.setEnabled(problem is None and self.saved_box.isChecked() and not busy)
        if self._form.isHidden() or busy:
            return
        # An empty field is not a mistake yet.
        quiet = not self.password_edit.text() or not self.repeat_edit.text()
        shown = problem if problem and not (quiet and "again" in problem) else ""
        self._say("error", shown if self.password_edit.text() else "")

    # -- Setting it --------------------------------------------------------

    def _set_password(self) -> None:
        if (
            self.problem() is not None
            or not self.saved_box.isChecked()
            or self._set_worker is not None
        ):
            return
        worker = _SetWorker(self._endpoint, self._camera(), self.password_edit.text())
        worker.progress.connect(self._on_progress)
        worker.done.connect(self._on_done)
        self._set_worker = worker
        self._sent = False
        for widget in (self.password_edit, self.repeat_edit, self.suggest_button):
            widget.setEnabled(False)
        self._check()
        self.close_button.setText("Stop")
        self._say("info", "Checking the camera…")
        worker.start()

    def _on_progress(self, result: object) -> None:
        if self._set_worker is None or not isinstance(result, dict):
            return
        status = FirstPasswordStatus.from_dict(result)
        if status.running and status.sent and not self._sent:
            self._sent = True
            self.close_button.setEnabled(False)
            self._say("info", "Password sent. Waiting for the camera to confirm it…")

    def _on_done(self, result: object) -> None:
        self._set_worker = None
        self._sent = False
        self.close_button.setEnabled(True)
        if isinstance(result, dict):
            status = FirstPasswordStatus.from_dict(result)
        elif isinstance(result, IpcError):
            status = FirstPasswordStatus("", "failed", f"Nothing was sent. {result.message}")
        else:
            status = FirstPasswordStatus(
                "", "failed", "The recorder is not answering, so nothing was sent."
            )
        if status.running:  # never heard the end
            status = FirstPasswordStatus(status.job_id, "unsure", _LOST, True)
        if status.state == "succeeded":
            self.outcome = SET
            super().accept()
            return
        if self._close_when_stopped and status.state == "cancelled":
            super().reject()
            return
        self._close_when_stopped = False
        if status.state == "unsure":
            # Never a second password over one the camera may have.
            self.set_button.hide()
            self.saved_box.setEnabled(False)
            self.close_button.setText("Close")
        else:
            for widget in (self.password_edit, self.repeat_edit, self.suggest_button):
                widget.setEnabled(True)
            self.close_button.setText("Cancel")
            self._check()
        self._say(status.tone, status.message)

    # -- Other ways, and closing -------------------------------------------

    def _open_page(self) -> None:
        url = web_page_url(self._candidate.address)
        if url is not None:
            QDesktopServices.openUrl(QUrl(url))

    def _use_label_code(self) -> None:
        self.outcome = LABEL_CODE
        self.accept()

    def password(self) -> str:
        """The password the camera has now; read right after the dialog."""
        return self.password_edit.text() if self.outcome == SET else ""

    def accept(self) -> None:
        if self._set_worker is None:
            super().accept()

    def reject(self) -> None:
        worker = self._set_worker
        if worker is not None:
            # Stopped only while nothing was sent; else it waits for the end.
            if not self._sent:
                self._close_when_stopped = True
                self.close_button.setEnabled(False)
                worker.stop()
                self._say("info", "Stopping…")
            return
        super().reject()

    def done(self, result: int) -> None:
        plan, self._plan_worker = self._plan_worker, None
        if plan is not None:
            plan.done.disconnect(self._on_plan)
            retire(plan)
        super().done(result)


def _text(text: str) -> QLabel:
    label = QLabel(text)
    label.setTextFormat(Qt.TextFormat.PlainText)  # camera names are not ours
    label.setWordWrap(True)
    label.setVisible(bool(text))
    return label
