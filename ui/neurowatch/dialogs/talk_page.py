"""Edit camera → Talk: the sound format and the connection used for the
camera's speaker, a test sound to choose them by, and whether the camera has a
speaker at all.

It keeps itself: each choice is saved at once by the recorder (``talk.*``),
apart from the camera's own settings and the dialog's Save Changes."""

from __future__ import annotations

import logging
import uuid
from typing import Any

from PySide6.QtCore import Qt, QTimer, Signal
from PySide6.QtGui import QShowEvent
from PySide6.QtWidgets import (
    QComboBox,
    QHBoxLayout,
    QLabel,
    QPushButton,
    QVBoxLayout,
    QWidget,
)

from neurowatch.ipc.sync_client import SyncIpcClient
from neurowatch.ipc.talk_worker import TalkWorker
from neurowatch.theme import set_button_variant, set_label_role, set_status_tone
from neurowatch.utils.threads import Worker, retire
from neurowatch.widgets.form_parts import settings_card, settings_form

logger = logging.getLogger(__name__)

#: As the recorder names the format it agreed with the camera (``codec``).
FORMATS = (
    ("Automatic", "automatic"),
    ("G.711 µ-law", "pcmu"),
    ("G.711 A-law", "pcma"),
    ("AAC", "aac"),
)
WAYS = (
    ("Automatic", "automatic", "Sound alone; with the video if the camera refuses that"),
    (
        "Together with video",
        "video",
        "For cameras that take sound only beside their video. While you talk, the video is "
        "received a second time",
    ),
    ("Doorbell", "doorbell", "Larger sound packets, as some Reolink doorbells need (G.711)"),
)
#: The test sound stops by itself after this long.
TEST_MS = 10_000
#: The recorder gives a camera 10 s to answer.
ASK_TIMEOUT_S = 15.0

_SPEAKER = {
    "yes": "This camera has a speaker.",
    "no": "This camera says it has no speaker, so the Talk button is hidden for it.",
}


class _Call(Worker):
    """One request to the recorder: ``done`` emits its answer or the error."""

    done = Signal(str, object)

    def __init__(self, endpoint: str | None, method: str, params: dict[str, Any]) -> None:
        super().__init__()
        self._endpoint, self._method, self._params = endpoint, method, params

    def run(self) -> None:
        answer: Any
        try:
            client = SyncIpcClient(endpoint=self._endpoint)
            answer = client.call(self._method, self._params, timeout=ASK_TIMEOUT_S)
        except Exception as error:
            answer = error
        self.done.emit(self._method, answer)


class TalkPage(QWidget):
    def __init__(self, endpoint: str | None, camera_id: str, parent: QWidget | None = None) -> None:
        super().__init__(parent)
        self.setObjectName("cameraTalkPage")
        self._endpoint, self._camera_id = endpoint, camera_id
        self._format = "automatic"
        self._way = "automatic"
        self._codec = ""
        self._loaded = False
        self._call: _Call | None = None
        self._talk: TalkWorker | None = None
        self._playing = False

        layout = QVBoxLayout(self)
        layout.setContentsMargins(4, 4, 8, 4)
        layout.setSpacing(14)
        card, body, _ = settings_card(
            "Talk through this camera",
            "How your voice is sent to the camera's speaker, from this app and from the web. "
            "Changes here are kept at once.",
        )
        form = settings_form(body)
        speaker = QHBoxLayout()
        self.speaker = QLabel("Loading…")
        self.speaker.setWordWrap(True)
        speaker.addWidget(self.speaker, 1)
        self.check = QPushButton("Ask the Camera")
        set_button_variant(self.check, "secondary")
        self.check.clicked.connect(self._ask_camera)
        speaker.addWidget(self.check)
        form.addRow("Speaker:", speaker)
        self.format = QComboBox()
        for text, value in FORMATS:
            self.format.addItem(text, value)
        self.format.setAccessibleName("Sound format")
        self.format.setSizeAdjustPolicy(QComboBox.SizeAdjustPolicy.AdjustToContents)
        self.format.activated.connect(self._choose)
        form.addRow("Sound format:", self.format)
        self.way = QComboBox()
        for text, value, tip in WAYS:
            self.way.addItem(text, value)
            self.way.setItemData(self.way.count() - 1, tip, Qt.ItemDataRole.ToolTipRole)
        self.way.setAccessibleName("Connection")
        self.way.setSizeAdjustPolicy(QComboBox.SizeAdjustPolicy.AdjustToContents)
        self.way.activated.connect(self._choose)
        form.addRow("Connection:", self.way)
        test = QHBoxLayout()
        test.setSpacing(12)
        self.test = QPushButton("Play Test Sound")
        set_button_variant(self.test, "secondary")
        self.test.clicked.connect(self._toggle_test)
        test.addWidget(self.test)
        self.status = QLabel()
        self.status.setWordWrap(True)
        test.addWidget(self.status, 1)
        form.addRow("Test:", test)
        hint = QLabel(
            "Listen at the camera while the test sound plays. A camera does not say whether "
            "it played it: if you hear nothing, choose another format and try again, then "
            "another connection. If none of them works, the camera may only take sound from "
            "its maker's own app."
        )
        hint.setWordWrap(True)
        set_label_role(hint, "hint")
        body.addWidget(hint)
        layout.addWidget(card)
        layout.addStretch()
        self._limit = QTimer(self)
        self._limit.setSingleShot(True)
        self._limit.setInterval(TEST_MS)
        self._limit.timeout.connect(self._stop_test)
        self._enable(False)

    def showEvent(self, event: QShowEvent) -> None:
        super().showEvent(event)
        if not self._loaded and self._call is None:
            self._request("talk.probe", {"known": True})

    def shutdown(self) -> None:
        """The dialog closes: no sound goes on, no answer is waited for."""
        self._limit.stop()
        self._playing = False
        call, self._call = self._call, None
        if call is not None:
            call.done.disconnect(self._answered)
            retire(call)
        talk, self._talk = self._talk, None
        if talk is not None:
            talk.state.disconnect(self._test_state)
            talk.shutdown()
            retire(talk)

    # ------------------------------------------------------------------

    def _enable(self, enabled: bool) -> None:
        for widget in (self.check, self.format, self.way, self.test):
            widget.setEnabled(enabled)

    def _say(self, text: str, tone: str = "muted") -> None:
        self.status.setText(text)
        set_status_tone(self.status, tone)

    def _request(self, method: str, params: dict[str, Any]) -> None:
        if self._call is not None:
            return
        self._enable(False)
        self._call = _Call(self._endpoint, method, {"camera_id": self._camera_id, **params})
        self._call.done.connect(self._answered)
        self._call.start()

    def _ask_camera(self) -> None:
        self._stop_test()
        self.speaker.setText("Asking the camera…")
        self._request("talk.probe", {})

    def _choose(self) -> None:
        chosen = {"format": self.format.currentData(), "way": self.way.currentData()}
        if chosen != {"format": self._format, "way": self._way}:
            self._stop_test()
            self._request("talk.choose", chosen)

    def _answered(self, method: str, answer: object) -> None:
        self._call = None
        self._enable(True)
        if isinstance(answer, Exception):
            logger.debug("%s: %s", method, answer)
            self._show_choices()
            if method == "talk.choose":
                self._say(f"Not saved: {answer}", "error")
            else:
                self.speaker.setText(f"Not known: {answer}")
        elif isinstance(answer, dict) and "speaker" in answer:
            if method == "talk.choose":
                self._say("Saved.", "success")
            self._loaded = True
            self._format = str(answer.get("format") or "automatic")
            self._way = str(answer.get("way") or "automatic")
            self._codec = str(answer.get("codec") or "")
            self.speaker.setText(
                _SPEAKER.get(str(answer["speaker"]), "NeuroWatch has not asked this camera yet.")
            )
            self._show_choices()
        elif isinstance(answer, dict):  # the camera itself was asked
            self._codec = str(answer.get("codec") or "")
            self.speaker.setText(_SPEAKER["yes"])
            self._show_choices()

    def _show_choices(self) -> None:
        self.way.setCurrentIndex(max(0, self.way.findData(self._way)))
        self.format.setCurrentIndex(max(0, self.format.findData(self._format)))
        used = f"Automatic ({self._codec})" if self._codec else "Automatic"
        self.format.setItemText(0, used if self._format == "automatic" else "Automatic")

    # ------------------------------------------------------------------

    def _toggle_test(self) -> None:
        if self._playing:
            self._stop_test()
            return
        if self._talk is None:
            client = f"desktop-{uuid.uuid4().hex[:12]}"
            self._talk = TalkWorker(self._endpoint, self._camera_id, client)
            self._talk.state.connect(self._test_state)
            self._talk.start()
        self._playing = True
        self.test.setText("Stop")
        self._say("Connecting to the camera's speaker…", "info")
        self._talk.press("tone")

    def _stop_test(self) -> None:
        self._limit.stop()
        if self._playing and self._talk is not None:
            self._talk.release()
        self._ended("")

    def _ended(self, text: str, tone: str = "muted") -> None:
        self._playing = False
        self.test.setText("Play Test Sound")
        self._say(text, tone)

    def _test_state(self, state: str, detail: str) -> None:
        if not self._playing:
            return
        if state == "talking":
            self._limit.start()
            wanted = next(text for text, value in FORMATS if value == self._format)
            if detail and self._format != "automatic" and detail != wanted:
                self._say(
                    f"This camera does not offer {wanted}: playing {detail} instead.", "warning"
                )
            else:
                self._say(
                    f"Playing ({detail}). Do you hear it?" if detail else "Playing…", "success"
                )
        elif state == "error":
            self._limit.stop()
            self._ended(f"Could not play it: {detail}", "error")
