"""The Diagnostics view's camera security check section."""

from __future__ import annotations

import threading
import time
from typing import Any

import pytest

from neurowatch.ipc.sync_client import BackendOfflineError, IpcError
from neurowatch.models.security_check import SEVERITY_COLORS, UNAVAILABLE_TEXT
from neurowatch.utils import threads
from neurowatch.widgets import camera_security
from neurowatch.widgets.camera_security import CameraSecuritySection


@pytest.fixture
def online(_no_security_check_network, monkeypatch):
    """The section's real worker (the autouse fixture keeps it offline)."""
    monkeypatch.setattr(camera_security, "_SecurityWorker", _no_security_check_network)


class _Recorder:
    """A stand-in client: answers per method from queues, records calls."""

    def __init__(self, **answers: list[Any]) -> None:
        self.answers = {method: list(queue) for method, queue in answers.items()}
        self.calls: list[str] = []
        self.lock = threading.Lock()

    def call(self, method: str, params: dict | None = None) -> Any:
        with self.lock:
            self.calls.append(method)
            queue = self.answers.get(method.removeprefix("camera.security."), [])
            if not queue:
                raise BackendOfflineError("nothing queued")
            answer = queue.pop(0) if len(queue) > 1 else queue[0]
        if isinstance(answer, Exception):
            raise answer
        return answer


def _finding(check: str, severity: str, steps: list[str] | None = None) -> dict:
    return {
        "check": check,
        "severity": severity,
        "title": check.replace("_", " ").title(),
        "summary": f"{check} is {severity}.",
        "fix_steps": steps if steps is not None else [f"Fix {check}."],
    }


def _report(camera_id: str, overall: str, refreshing: bool = False, **firmware: Any) -> dict:
    return {
        "camera_id": camera_id,
        "overall": overall,
        "findings": [
            _finding("default_password", overall),
            _finding("transport", "ok", steps=[]),
            _finding("firmware", "info"),
        ],
        "firmware": firmware or {"current": "V5.5"},
        "checked_at_ms": 1_766_750_000_000,
        "refreshing": refreshing,
    }


def _section(qtbot, recorder: _Recorder) -> CameraSecuritySection:
    section = CameraSecuritySection(lambda: recorder)
    qtbot.addWidget(section)
    section.show()
    return section


def _load(qtbot, section: CameraSecuritySection) -> None:
    with qtbot.waitSignal(section.reports_rendered, timeout=3000):
        section.load()


def test_each_camera_shows_its_status_findings_and_fix_steps(qtbot, online):
    recorder = _Recorder(
        report_all=[{"cam-1": _report("cam-1", "ok"), "cam-2": _report("cam-2", "critical")}]
    )
    section = _section(qtbot, recorder)
    section.set_camera_names({"cam-1": "Garden", "cam-2": "Front door"})
    _load(qtbot, section)

    assert recorder.calls == ["camera.security.report_all"]
    assert section.summary() == "1 of 2 cameras needs attention"
    assert SEVERITY_COLORS["critical"] in section._summary_label.styleSheet()
    cards = section.cards()
    # The camera needing attention comes first, open; the other closed.
    assert [card.name_label.text() for card in cards] == ["Front door", "Garden"]
    assert cards[0].expanded and not cards[1].expanded
    assert cards[0].chip.property("severity") == "critical"
    text = section.section_text()
    assert "Fix default_password." in text
    assert "Firmware V5.5" in text
    # An OK finding has no steps to show.
    transport = cards[0].findChild(type(cards[0].details), "finding_transport")
    assert transport is not None
    assert transport.findChild(type(cards[0].chip), "fixSteps") is None
    # A card opened by hand stays open when the reports come again.
    cards[1].toggle.click()
    _load(qtbot, section)
    assert all(card.expanded for card in section.cards())


def test_256_cameras_are_a_page_at_a_time_the_worst_first(qtbot, online):
    reports = {f"cam-{i:03}": _report(f"cam-{i:03}", "ok") for i in range(256)}
    reports["cam-200"] = _report("cam-200", "critical")
    section = _section(qtbot, _Recorder(report_all=[reports, reports]))
    _load(qtbot, section)
    assert len(section.cards()) == camera_security.PAGE_SIZE == 24
    assert section.cards()[0].camera_id == "cam-200" and section.cards()[0].expanded
    assert section.summary().startswith("1 of 256 cameras"), "the summary counts them all"
    assert section.pager.isVisible()
    assert section.pager.label.text() == "1–24 of 256 cameras"
    section.pager.next.click()
    assert section.pager.label.text() == "25–48 of 256 cameras"
    assert section.cards()[0].camera_id == "cam-023" and not section.cards()[0].expanded
    # The same page stays when the reports come again.
    _load(qtbot, section)
    assert section.pager.label.text() == "25–48 of 256 cameras"


def test_a_page_that_is_gone_shows_the_last_one_and_few_cameras_have_no_pages(qtbot, online):
    many = {f"cam-{i:03}": _report(f"cam-{i:03}", "ok") for i in range(60)}
    few = dict(list(many.items())[:6])
    section = _section(qtbot, _Recorder(report_all=[many, few]))
    _load(qtbot, section)
    section.pager.next.click()
    section.pager.next.click()
    assert len(section.cards()) == 12 and not section.pager.next.isEnabled()
    _load(qtbot, section)
    assert len(section.cards()) == 6 and not section.pager.isVisible()


def test_new_reports_change_the_cards_in_place_and_build_only_what_is_open(
    qtbot, online, monkeypatch
):
    monkeypatch.setattr(camera_security, "PAGE_SIZE", 40)  # all of them on one page
    first = {f"cam-{i}": _report(f"cam-{i}", "critical") for i in range(40)}
    second = dict(first, **{"cam-7": _report("cam-7", "ok")})
    second.pop("cam-39")
    section = _section(qtbot, _Recorder(report_all=[first, second]))
    _load(qtbot, section)
    cards = {card.camera_id: card for card in section.cards()}
    assert sum(card.expanded for card in cards.values()) == camera_security._OPEN_AT_FIRST
    closed = next(card for card in cards.values() if not card.expanded)
    assert closed.details.findChildren(camera_security.QLabel) == []
    closed.toggle.click()
    assert closed.details.findChildren(camera_security.QLabel) != []

    _load(qtbot, section)
    after = section.cards()
    assert len(after) == 39 and "cam-39" not in {card.camera_id for card in after}
    assert all(cards[card.camera_id] is card for card in after), "kept, not made again"
    assert after[-1].camera_id == "cam-7", "the camera without a problem goes last"
    assert after[-1].chip.property("severity") == "ok"
    assert [section._cards_layout.indexOf(card) for card in after] == list(range(39))
    # Names that change while the view is hidden are drawn when it shows again.
    section.hide()
    section.set_camera_names({"cam-7": "Garden"})
    assert after[-1].name_label.text() == "cam-7"
    section.show()
    assert after[-1].name_label.text() == "Garden"


def test_camera_names_and_recorder_text_are_plain_text(qtbot, online):
    report = _report("cam-1", "warn")
    report["findings"][0]["summary"] = "<b>bold</b> & <i>more</i>"
    recorder = _Recorder(report_all=[{"cam-1": report}])
    section = _section(qtbot, recorder)
    section.set_camera_names({"cam-1": "<Gate>"})
    _load(qtbot, section)
    card = section.cards()[0]
    assert card.name_label.text() == "<Gate>"
    from PySide6.QtCore import Qt

    assert card.name_label.textFormat() == Qt.TextFormat.PlainText
    assert "<b>bold</b> & <i>more</i>" in section.section_text()


def test_recheck_starts_a_refresh_then_follows_it_until_done(qtbot, online, monkeypatch):
    monkeypatch.setattr(camera_security, "POLL_INTERVAL_MS", 10)
    recorder = _Recorder(
        refresh=[{"started": True, "retry_after_secs": 0}],
        report_all=[
            {"cam-1": _report("cam-1", "info", refreshing=True)},
            {"cam-1": _report("cam-1", "info", refreshing=True)},
            {"cam-1": _report("cam-1", "ok")},
        ],
    )
    section = _section(qtbot, recorder)
    section.recheck()
    assert not section._recheck_button.isEnabled()
    qtbot.waitUntil(lambda: recorder.calls.count("camera.security.report_all") == 3, timeout=3000)
    qtbot.waitUntil(lambda: section._recheck_button.isEnabled(), timeout=3000)
    assert recorder.calls[0] == "camera.security.refresh"
    assert section.summary() == "No problems found on 1 camera"
    # Done: no more polling.
    qtbot.wait(50)
    assert recorder.calls.count("camera.security.report_all") == 3


def test_polling_stops_after_its_limit(qtbot, online, monkeypatch):
    monkeypatch.setattr(camera_security, "POLL_INTERVAL_MS", 5)
    monkeypatch.setattr(camera_security, "MAX_POLLS", 2)
    recorder = _Recorder(
        refresh=[{"started": False, "retry_after_secs": 9}],
        report_all=[{"cam-1": _report("cam-1", "info", refreshing=True)}],
    )
    section = _section(qtbot, recorder)
    section.recheck()
    qtbot.waitUntil(lambda: recorder.calls.count("camera.security.report_all") == 3, timeout=3000)
    qtbot.wait(60)
    assert recorder.calls.count("camera.security.report_all") == 3
    qtbot.waitUntil(lambda: section._recheck_button.isEnabled(), timeout=3000)


@pytest.mark.parametrize(
    "error",
    [IpcError(-32601, "Method not found"), IpcError(-32003, "not allowed")],
)
def test_a_refused_request_hides_the_section(qtbot, online, error):
    section = _section(qtbot, _Recorder(report_all=[error]))
    _load(qtbot, section)
    assert section.is_unavailable()
    assert section.isHidden()


def test_an_unreachable_recorder_keeps_the_last_results_with_a_note(qtbot, online):
    recorder = _Recorder(
        report_all=[{"cam-1": _report("cam-1", "critical")}, BackendOfflineError("down")]
    )
    section = _section(qtbot, recorder)
    _load(qtbot, section)
    assert section.hint() == ""
    _load(qtbot, section)
    assert section.hint() == UNAVAILABLE_TEXT
    assert section.isVisible()
    assert section.summary() == "1 of 1 camera needs attention"
    assert len(section.cards()) == 1


def test_a_strange_answer_is_not_shown(qtbot, online):
    section = _section(qtbot, _Recorder(report_all=[["not", "a", "map"]]))
    _load(qtbot, section)
    assert section.hint() == UNAVAILABLE_TEXT
    assert section.cards() == []


def test_a_slow_recorder_never_blocks_the_window(qtbot, online):
    release = threading.Event()

    class Slow(_Recorder):
        def call(self, method: str, params: dict | None = None) -> Any:
            release.wait(5)
            return {"cam-1": _report("cam-1", "ok")}

    section = _section(qtbot, Slow())
    started = time.monotonic()
    section.load()
    assert time.monotonic() - started < 0.5
    assert section.is_busy()
    # One call at a time.
    section.load()
    section.recheck()
    with qtbot.waitSignal(section.reports_rendered, timeout=3000):
        release.set()
    assert not section.is_busy()


def test_shutdown_lets_go_of_a_running_call(qtbot, online):
    release = threading.Event()

    class Slow(_Recorder):
        def call(self, method: str, params: dict | None = None) -> Any:
            release.wait(5)
            return {"cam-1": _report("cam-1", "ok")}

    section = _section(qtbot, Slow())
    section.load()
    assert section._worker is not None
    section.shutdown()
    assert not section.is_busy()
    assert threads.retired_count() >= 1
    release.set()
    # It ends by itself (and deletes itself then).
    qtbot.waitUntil(lambda: threads.retired_count() == 0, timeout=3000)
    qtbot.wait(20)
    assert section.cards() == [], "the late answer is dropped"


def test_the_offline_fixture_keeps_tests_away_from_a_real_recorder(qtbot):
    calls: list[str] = []

    class Spy:
        def call(self, method: str, params: dict | None = None) -> Any:
            calls.append(method)
            return {}

    section = CameraSecuritySection(lambda: Spy())
    qtbot.addWidget(section)
    _load(qtbot, section)
    assert calls == []
    assert section.hint() == UNAVAILABLE_TEXT
