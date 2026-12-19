from __future__ import annotations

import pytest

from neurowatch.models.mqtt import (
    KEPT_SECRET,
    MqttSettings,
    MqttStatus,
    MqttTestResult,
    fingerprint_valid,
    topics_help,
)
from neurowatch.widgets import mqtt_panel
from neurowatch.widgets.mqtt_panel import MqttPanel

_FINGERPRINT = ":".join(["AB"] * 32)


class _FakeRecorder:
    def __init__(self) -> None:
        self.config: dict = {
            "enabled": False,
            "host": "",
            "port": 1883,
            "tls": False,
            "username": "",
            "password": "",
            "topic_prefix": "neurowatch",
            "discovery": True,
            "discovery_prefix": "homeassistant",
        }
        self.status: dict = {"state": "off"}
        self.calls: list[tuple[str, dict]] = []
        self.test_result: dict = {"ok": True}

    def __call__(self, method: str, params: dict, timeout: float) -> dict:
        self.calls.append((method, params))
        if method == "mqtt.set":
            saved = dict(params)
            if saved.get("password") and saved["password"] != KEPT_SECRET:
                saved["password"] = KEPT_SECRET
            self.config = saved
            self.status = {"state": "connected", "broker": f"{saved['host']}:{saved['port']}"}
        if method == "mqtt.test":
            return dict(self.test_result)
        if method == "mqtt.status":
            return self._status()
        return {"config": dict(self.config), "status": self._status()}

    def _status(self) -> dict:
        # Like the recorder: from the saved settings, whether MQTT is on or not.
        login = bool(self.config.get("username") or self.config.get("password"))
        return {**self.status, "credentials_without_tls": login and not self.config.get("tls")}


def test_the_panel_saves_a_broker_and_shows_the_connection(app, qtbot) -> None:
    recorder = _FakeRecorder()
    panel = MqttPanel(rpc=recorder)
    qtbot.addWidget(panel)
    qtbot.waitUntil(lambda: panel.save_button.isEnabled())
    assert panel.status_label.text().startswith("Off")

    panel.enabled_box.setChecked(True)
    panel.host_edit.setText("ha.local")
    panel.tls_box.setChecked(True)
    assert panel.port_box.value() == 8883, "TLS takes the usual TLS port"
    panel.username_edit.setText("nw")
    panel.password_edit.setText("secret")
    panel.save_button.click()
    qtbot.waitUntil(lambda: panel.status_label.text().startswith("Connected"))
    method, sent = recorder.calls[-1]
    assert method == "mqtt.set"
    assert sent["host"] == "ha.local" and sent["port"] == 8883 and sent["tls"] is True
    assert sent["password"] == "secret"
    assert panel.password_edit.text() == KEPT_SECRET, "the saved password is never shown"
    assert "ha.local:8883" in panel.status_label.text()


def test_a_missing_address_is_reported_without_calling_the_recorder(app, qtbot) -> None:
    recorder = _FakeRecorder()
    panel = MqttPanel(rpc=recorder)
    qtbot.addWidget(panel)
    qtbot.waitUntil(lambda: panel.save_button.isEnabled())
    calls = len(recorder.calls)
    panel.enabled_box.setChecked(True)
    panel.save_button.click()
    assert "address" in panel.error_label.text()
    assert len(recorder.calls) == calls


def test_a_failed_test_says_why(app, qtbot) -> None:
    recorder = _FakeRecorder()
    recorder.test_result = {"ok": False, "error": "The broker refused the user name or password"}
    panel = MqttPanel(rpc=recorder)
    qtbot.addWidget(panel)
    qtbot.waitUntil(lambda: panel.save_button.isEnabled())
    panel.host_edit.setText("ha.local")
    panel.test_button.click()
    qtbot.waitUntil(lambda: panel.status_label.text().startswith("Test failed"))
    assert "user name or password" in panel.status_label.text()
    assert recorder.calls[-1][0] == "mqtt.test"


def test_settings_and_status_read_what_the_recorder_sends() -> None:
    settings = MqttSettings.from_json({"enabled": True, "host": "h", "port": "bad"})
    assert settings.port == 1883 and settings.topic_prefix == "neurowatch"
    assert MqttSettings(enabled=True).problem() is not None
    assert MqttSettings(host="mqtt://h").problem() is not None
    assert MqttSettings(host="h", topic_prefix="a/#").problem() is not None
    assert MqttSettings(enabled=True, host="h").problem() is None
    error = MqttStatus.from_json(
        {"state": "error", "detail": "Could not reach", "broker": "h:1883"}
    )
    assert error.text == "Not connected to h:1883: Could not reach." and error.tone == "error"
    assert "site/events" in topics_help("site")


def _ready(qtbot, recorder: _FakeRecorder) -> MqttPanel:
    panel = MqttPanel(rpc=recorder)
    qtbot.addWidget(panel)
    qtbot.waitUntil(lambda: panel.save_button.isEnabled())
    return panel


def test_the_broker_certificate_options_follow_tls_and_are_saved(
    app, qtbot, monkeypatch: pytest.MonkeyPatch
) -> None:
    recorder = _FakeRecorder()
    panel = _ready(qtbot, recorder)
    assert not panel.ca_edit.isEnabled() and not panel.fingerprint_edit.isEnabled()
    assert not panel.ca_button.isEnabled()

    panel.enabled_box.setChecked(True)
    panel.host_edit.setText("ha.local")
    panel.tls_box.setChecked(True)
    assert panel.ca_edit.isEnabled() and panel.fingerprint_edit.isEnabled()
    picked = "/etc/ssl/certs/ha-ca.crt"
    monkeypatch.setattr(
        mqtt_panel.QFileDialog,
        "getOpenFileName",
        staticmethod(lambda *args, **kwargs: (picked, "Certificates (*.pem *.crt *.cer)")),
    )
    panel.ca_button.click()
    assert panel.ca_edit.text() == picked
    panel.save_button.click()
    qtbot.waitUntil(lambda: recorder.calls[-1][0] == "mqtt.set")
    sent = recorder.calls[-1][1]
    assert sent["tls"] is True and sent["ca_file"] == picked and sent["fingerprint"] == ""
    qtbot.waitUntil(lambda: panel.save_button.isEnabled())
    assert panel.ca_edit.text() == picked, "the saved file is shown again"

    panel.ca_edit.clear()
    panel.fingerprint_edit.setText(f" {_FINGERPRINT.lower()} ")
    panel.save_button.click()
    qtbot.waitUntil(lambda: recorder.calls[-1][1].get("fingerprint") == _FINGERPRINT.lower())
    assert recorder.calls[-1][1]["ca_file"] == ""


def test_a_ca_file_and_a_fingerprint_together_or_a_bad_fingerprint_are_not_sent(app, qtbot) -> None:
    recorder = _FakeRecorder()
    panel = _ready(qtbot, recorder)
    calls = len(recorder.calls)
    panel.host_edit.setText("ha.local")
    panel.tls_box.setChecked(True)
    panel.ca_edit.setText("/etc/ssl/ha-ca.crt")
    panel.fingerprint_edit.setText(_FINGERPRINT)
    panel.save_button.click()
    assert "not both" in panel.error_label.text()
    panel.ca_edit.clear()
    panel.fingerprint_edit.setText("AB:CD")
    panel.save_button.click()
    assert "SHA-256" in panel.error_label.text()
    assert len(recorder.calls) == calls


def test_a_login_without_tls_shows_a_warning(app, qtbot) -> None:
    recorder = _FakeRecorder()
    panel = _ready(qtbot, recorder)
    assert panel.warning_label.isHidden()
    panel.username_edit.setText("nw")
    assert not panel.warning_label.isHidden()
    assert "without encryption" in panel.warning_label.text()
    panel.tls_box.setChecked(True)
    assert panel.warning_label.isHidden()
    panel.tls_box.setChecked(False)
    panel.username_edit.clear()
    assert panel.warning_label.isHidden()
    # Port 8883 suggests TLS; nothing is switched by itself.
    panel.port_box.setValue(8883)
    assert "8883" in panel.warning_label.text() and not panel.warning_label.isHidden()
    assert not panel.tls_box.isChecked()


def test_a_saved_password_without_tls_is_warned_about_when_the_panel_opens(app, qtbot) -> None:
    recorder = _FakeRecorder()
    recorder.config.update(
        {"enabled": True, "host": "ha.local", "username": "nw", "password": KEPT_SECRET}
    )
    panel = _ready(qtbot, recorder)
    assert "without encryption" in panel.warning_label.text()
    assert not panel.warning_label.isHidden()


def test_the_certificate_options_are_read_and_checked() -> None:
    settings = MqttSettings.from_json(
        {"host": "h", "tls": True, "ca_file": "/c.pem", "fingerprint": 5}
    )
    assert settings.ca_file == "/c.pem" and settings.fingerprint == ""
    old = MqttSettings.from_json({"enabled": True, "host": "h", "username": "u"})
    assert old.ca_file == "" and old.fingerprint == "" and old.tls is False
    assert old.warning() is not None
    assert fingerprint_valid(_FINGERPRINT)
    assert fingerprint_valid(_FINGERPRINT.replace(":", "").lower())
    assert fingerprint_valid(_FINGERPRINT.replace(":", " "))
    assert not fingerprint_valid("AB:CD")
    assert not fingerprint_valid("ZZ" * 32)
    assert MqttSettings(host="h", tls=True, fingerprint=_FINGERPRINT).problem() is None
    assert MqttSettings(host="h", tls=True, username="u").warning() is None
    assert MqttSettings(host="h").warning() is None


def _saved_over_tls(recorder: _FakeRecorder, **trust: str) -> None:
    recorder.config.update(
        {
            "enabled": True,
            "host": "ha.local",
            "port": 8883,
            "tls": True,
            "ca_file": "",
            "fingerprint": "",
            "username": "nw",
            "password": KEPT_SECRET,
            **trust,
        }
    )


@pytest.mark.parametrize(
    ("trust", "edit", "words"),
    [
        ({}, lambda p: p.host_edit.setText("other.local"), "new address"),
        ({}, lambda p: p.tls_box.setChecked(False), "without an encrypted connection"),
        ({}, lambda p: p.ca_edit.setText("/etc/ssl/ha-ca.crt"), "new certificate settings"),
        ({}, lambda p: p.fingerprint_edit.setText(_FINGERPRINT), "new certificate settings"),
        (
            {"ca_file": "/etc/ssl/ha-ca.crt"},
            lambda p: p.ca_edit.setText("/etc/ssl/other-ca.crt"),
            "new certificate settings",
        ),
        (
            {"ca_file": "/etc/ssl/ha-ca.crt"},
            lambda p: p.ca_edit.clear(),
            "new certificate settings",
        ),
        (
            {"fingerprint": _FINGERPRINT},
            lambda p: p.fingerprint_edit.setText("CD" * 32),
            "new certificate settings",
        ),
        (
            {"fingerprint": _FINGERPRINT},
            lambda p: p.fingerprint_edit.clear(),
            "new certificate settings",
        ),
    ],
    ids=[
        "address",
        "tls-off",
        "ca-set",
        "fingerprint-set",
        "ca-changed",
        "ca-cleared",
        "fingerprint-changed",
        "fingerprint-cleared",
    ],
)
def test_the_saved_password_is_asked_for_again_when_the_trust_changes(
    app, qtbot, trust: dict[str, str], edit, words: str
) -> None:
    recorder = _FakeRecorder()
    _saved_over_tls(recorder, **trust)
    panel = _ready(qtbot, recorder)
    calls = len(recorder.calls)
    edit(panel)
    for button in (panel.save_button, panel.test_button):
        button.click()
        assert "password again" in panel.error_label.text()
        assert words in panel.error_label.text()
    assert len(recorder.calls) == calls, "nothing is sent with the saved password"
    assert panel.password_edit.text() == KEPT_SECRET, "the field is not emptied"

    panel.password_edit.setText("typed")
    panel.save_button.click()
    qtbot.waitUntil(lambda: recorder.calls[-1][0] == "mqtt.set")
    assert recorder.calls[-1][1]["password"] == "typed"
    qtbot.waitUntil(lambda: panel.save_button.isEnabled())
    assert panel.error_label.text() == ""


def test_other_edits_keep_the_saved_password(app, qtbot) -> None:
    recorder = _FakeRecorder()
    _saved_over_tls(recorder, fingerprint=_FINGERPRINT)
    panel = _ready(qtbot, recorder)
    panel.prefix_edit.setText("site-a")
    panel.discovery_box.setChecked(False)
    panel.port_box.setValue(18883)
    panel.username_edit.setText("other")
    panel.host_edit.setText(" HA.local ")
    panel.fingerprint_edit.setText(_FINGERPRINT.replace(":", "").lower())
    panel.save_button.click()
    qtbot.waitUntil(lambda: recorder.calls[-1][0] == "mqtt.set")
    sent = recorder.calls[-1][1]
    assert sent["password"] == KEPT_SECRET and sent["topic_prefix"] == "site-a"
    qtbot.waitUntil(lambda: panel.save_button.isEnabled())
    assert panel.error_label.text() == ""


def test_turning_tls_on_keeps_the_saved_password(app, qtbot) -> None:
    recorder = _FakeRecorder()
    recorder.config.update(
        {"enabled": True, "host": "ha.local", "username": "nw", "password": KEPT_SECRET}
    )
    panel = _ready(qtbot, recorder)
    panel.tls_box.setChecked(True)
    panel.test_button.click()
    qtbot.waitUntil(lambda: recorder.calls[-1][0] == "mqtt.test")
    assert recorder.calls[-1][1]["password"] == KEPT_SECRET


def test_when_the_password_must_be_entered_again() -> None:
    saved = MqttSettings.from_json(
        {"enabled": True, "host": "h", "tls": True, "username": "u", "password": KEPT_SECRET}
    )
    assert saved.password_reentry(saved) is None
    assert MqttSettings(host="h", tls=False, password=KEPT_SECRET).password_reentry(saved)
    assert MqttSettings(host="h", tls=True, password="typed").password_reentry(saved) is None
    # A section saved before the certificate options keeps its password unchanged.
    old = MqttSettings.from_json(
        {"enabled": True, "host": "h", "port": 1883, "username": "u", "password": KEPT_SECRET}
    )
    assert old.password_reentry(old) is None
    assert (
        MqttSettings(host="h", topic_prefix="x", password=KEPT_SECRET).password_reentry(old) is None
    )
    # Without a saved password there is nothing to type again.
    anonymous = MqttSettings(host="h", tls=True)
    assert MqttSettings(host="other", password="").password_reentry(anonymous) is None


_LOGIN_NOTE = "The user name and password are sent to the broker without encryption."
_LOGIN_NOTE_OFF = "The user name and password would be sent to the broker without encryption."


def test_the_status_reads_whether_a_login_goes_without_tls() -> None:
    sent = MqttStatus.from_json({"state": "connected", "credentials_without_tls": True})
    assert sent.credentials_without_tls is True
    assert MqttStatus.from_json({"state": "connected", "credentials_without_tls": False}) == (
        MqttStatus(state="connected")
    )
    # An older recorder does not send it; anything but true is false.
    assert MqttStatus.from_json({"state": "connected"}).credentials_without_tls is False
    assert MqttStatus.from_json({"credentials_without_tls": "yes"}).credentials_without_tls is False
    assert MqttStatus.from_json(None).credentials_without_tls is False


@pytest.mark.parametrize(
    ("raw", "text"),
    [
        (
            {"state": "connected", "broker": "h:1883", "credentials_without_tls": True},
            f"Connected to h:1883. {_LOGIN_NOTE}",
        ),
        ({"state": "connected", "broker": "h:1883"}, "Connected to h:1883."),
        (
            {"state": "error", "detail": "Could not reach", "credentials_without_tls": True},
            f"Not connected: Could not reach. {_LOGIN_NOTE}",
        ),
        (
            {"state": "off", "credentials_without_tls": True},
            f"Off. Turn it on and enter your broker to send events. {_LOGIN_NOTE_OFF}",
        ),
        (
            {"state": "off", "credentials_without_tls": False},
            "Off. Turn it on and enter your broker to send events.",
        ),
    ],
    ids=["connected-note", "connected", "error-note", "off-note", "off"],
)
def test_the_status_text_adds_the_login_note(raw: dict, text: str) -> None:
    assert MqttStatus.from_json(raw).text == text
    assert "\u2014" not in text


def test_the_panel_status_says_when_the_saved_login_goes_without_tls(app, qtbot) -> None:
    recorder = _FakeRecorder()
    recorder.config.update(
        {"enabled": True, "host": "ha.local", "username": "nw", "password": KEPT_SECRET}
    )
    recorder.status = {"state": "connected", "broker": "ha.local:1883"}
    panel = _ready(qtbot, recorder)
    assert panel.status_label.text() == f"Connected to ha.local:1883. {_LOGIN_NOTE}"
    assert "without encryption" in panel.warning_label.text(), "the form's warning stays"

    # A test is about the form's settings: its result stands alone, and the
    # next status read brings the note back.
    panel.test_button.click()
    qtbot.waitUntil(lambda: panel.status_label.text().startswith("The broker accepted"))
    assert "without encryption" not in panel.status_label.text()
    panel.show()
    panel._refresh_status()
    qtbot.waitUntil(lambda: panel.status_label.text().endswith(_LOGIN_NOTE))

    # Saved with TLS, the note goes at once.
    panel.tls_box.setChecked(True)
    panel.save_button.click()
    qtbot.waitUntil(lambda: recorder.calls[-1][0] == "mqtt.set")
    qtbot.waitUntil(lambda: panel.save_button.isEnabled())
    assert panel.status_label.text() == "Connected to ha.local:8883."


def test_the_panel_status_notes_a_saved_login_while_mqtt_is_off(app, qtbot) -> None:
    recorder = _FakeRecorder()
    recorder.config.update({"host": "ha.local", "username": "nw"})
    panel = _ready(qtbot, recorder)
    assert panel.status_label.text().startswith("Off.")
    assert panel.status_label.text().endswith(_LOGIN_NOTE_OFF)

    anonymous = _FakeRecorder()
    panel = _ready(qtbot, anonymous)
    assert panel.status_label.text() == "Off. Turn it on and enter your broker to send events."


# -- trusting the certificate a broker presented ------------------------------

_REFUSED = {
    "ok": False,
    "error": "Secure connection failed: not signed by a trusted certificate authority",
    "certificate_fingerprint": _FINGERPRINT,
}


class _Broker(_FakeRecorder):
    """Accepts a test only with the fingerprint of the certificate it has."""

    def __call__(self, method: str, params: dict, timeout: float) -> dict:
        if method == "mqtt.test":
            trusted = params["fingerprint"] == _FINGERPRINT
            self.test_result = {"ok": True} if trusted else dict(_REFUSED)
        return super().__call__(method, params, timeout)

    def tests(self) -> list[dict]:
        return [params for method, params in self.calls if method == "mqtt.test"]


class _Ask:
    """Stands for the dialog: what it was asked, and the answer it gives."""

    def __init__(self) -> None:
        self.answer = True
        self.questions: list[dict] = []

    def __call__(self, _parent, title: str, text: str, **options) -> bool:
        self.questions.append({"title": title, "text": text, **options})
        return self.answer


@pytest.fixture
def asked(monkeypatch: pytest.MonkeyPatch) -> _Ask:
    stand_in = _Ask()
    monkeypatch.setattr(mqtt_panel, "ask", stand_in)
    return stand_in


def _tls_panel(qtbot, recorder: _FakeRecorder) -> MqttPanel:
    panel = _ready(qtbot, recorder)
    panel.show()
    panel.host_edit.setText("ha.local")
    panel.tls_box.setChecked(True)
    return panel


def test_a_refused_certificate_can_be_trusted_after_a_look_at_its_fingerprint(
    app, qtbot, asked: _Ask
) -> None:
    broker = _Broker()
    panel = _tls_panel(qtbot, broker)
    panel.username_edit.setText("nw")
    panel.password_edit.setText("typed")
    panel.test_button.click()
    qtbot.waitUntil(lambda: panel.status_label.text().startswith("The broker accepted"))
    (question,) = asked.questions
    assert (
        _FINGERPRINT in question["text"].replace("\n", "") and "ha.local:8883" in question["text"]
    )
    assert question["default_yes"] is False and question["destructive"] is False
    assert panel.fingerprint_edit.text() == _FINGERPRINT
    assert [t["fingerprint"] for t in broker.tests()] == ["", _FINGERPRINT]
    assert broker.config.get("fingerprint", "") == "", "kept only once saved"

    panel.save_button.click()
    qtbot.waitUntil(lambda: broker.config.get("fingerprint") == _FINGERPRINT)


def test_a_certificate_that_is_not_trusted_changes_nothing(app, qtbot, asked: _Ask) -> None:
    broker = _Broker()
    asked.answer = False
    panel = _tls_panel(qtbot, broker)
    panel.test_button.click()
    qtbot.waitUntil(lambda: len(asked.questions) == 1 and panel.test_button.isEnabled())
    assert panel.fingerprint_edit.text() == "" and len(broker.tests()) == 1
    assert panel.status_label.text().startswith("Test failed: Secure connection failed")


def test_another_certificate_than_the_one_entered_is_asked_about_as_a_risk(
    app, qtbot, asked: _Ask
) -> None:
    broker = _Broker()
    asked.answer = False
    panel = _tls_panel(qtbot, broker)
    other = ":".join(["CD"] * 32)
    panel.fingerprint_edit.setText(other)
    panel.test_button.click()
    qtbot.waitUntil(lambda: len(asked.questions) == 1)
    question = asked.questions[0]
    assert question["destructive"] is True
    assert "another certificate than the one entered" in question["text"]
    assert panel.fingerprint_edit.text() == other


def test_trusting_a_certificate_asks_for_the_saved_password_again(app, qtbot, asked: _Ask) -> None:
    broker = _Broker()
    _saved_over_tls(broker)
    panel = _ready(qtbot, broker)
    panel.show()
    panel.test_button.click()
    qtbot.waitUntil(lambda: len(asked.questions) == 1)
    assert panel.fingerprint_edit.text() == _FINGERPRINT
    assert "password again" in panel.error_label.text()
    assert "Test the connection again" in panel.status_label.text()
    assert len(broker.tests()) == 1, "the saved password is not sent on new trust"

    panel.password_edit.setText("typed")
    panel.test_button.click()
    qtbot.waitUntil(lambda: panel.status_label.text().startswith("The broker accepted"))


@pytest.mark.parametrize("case", ["ca-file", "other-failure", "closed-window"])
def test_nothing_is_asked_when_there_is_no_certificate_to_decide_on(
    app, qtbot, asked: _Ask, case: str
) -> None:
    recorder = _FakeRecorder()
    recorder.test_result = dict(_REFUSED)
    panel = _tls_panel(qtbot, recorder)
    if case == "ca-file":
        panel.ca_edit.setText("/etc/mosquitto/ca.pem")
    elif case == "other-failure":
        del recorder.test_result["certificate_fingerprint"]  # also an older recorder
    else:
        panel.hide()
    panel.test_button.click()
    qtbot.waitUntil(lambda: panel.status_label.text().startswith("Test failed"))
    assert asked.questions == [] and panel.fingerprint_edit.text() == ""


def test_a_test_result_reads_only_a_real_fingerprint() -> None:
    assert MqttTestResult.from_json({"ok": True}).ok
    assert MqttTestResult.from_json(_REFUSED).certificate == _FINGERPRINT
    for raw in (None, {}, {"ok": False, "certificate_fingerprint": "<b>AB</b>"}):
        result = MqttTestResult.from_json(raw)
        assert not result.ok and result.certificate is None and result.error == "unknown problem"


def test_the_question_shows_the_whole_fingerprint(app, qtbot, monkeypatch) -> None:
    """It has no place to wrap: on one line its end was cut off at the window's
    edge, so it could not be compared."""
    from PySide6.QtGui import QFontMetrics
    from PySide6.QtWidgets import QLabel

    from neurowatch.dialogs import message

    cut: list[str] = []
    seen: list[str] = []

    def show(dialog) -> int:
        dialog.show()
        for _ in range(5):
            app.processEvents()
        for label in dialog.findChildren(QLabel):
            for line in label.text().split("\n"):
                if ":" in line and " " not in line:
                    seen.append(line)
                    if QFontMetrics(label.font()).horizontalAdvance(line) > label.width():
                        cut.append(line)
        return 0

    monkeypatch.setattr(message, "run_dialog", show)
    panel = _tls_panel(qtbot, _FakeRecorder())
    wide = ":".join(["DD"] * 32)
    assert panel._ask_to_trust(panel.settings(), wide) is False
    assert "".join(seen) == wide and cut == []
