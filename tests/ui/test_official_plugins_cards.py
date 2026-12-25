"""NeuroWatch's own plugins on the Plugins page against a fake recorder: the
cards' buttons and the job each one runs (progress, failure, cancel,
uninstall, update check), the worker let go of when the page closes, where
the page puts the cards (full cards on the empty page, the compact row at the
top of the list page, approved or not), and none for a user or recorder
without them."""

from __future__ import annotations

import copy
import threading
from typing import Any

import pytest
from PySide6.QtCore import QObject, Signal

from neurowatch.ipc.sync_client import IpcError
from neurowatch.utils import threads
from neurowatch.widgets import official_plugin_cards
from neurowatch.widgets.official_plugin_cards import (
    CompactPluginLine,
    OfficialPluginCards,
    PluginCard,
)


class _NoFrames(QObject):
    """No frame reader threads (the page's live wall never reads here)."""

    frame_ready = Signal(str, bytes, int, int, str)

    def __init__(self, cam_id: str, max_emit_fps: float | None = None, parent=None) -> None:
        super().__init__(parent)

    def start(self) -> None:
        pass

    def stop(self) -> None:
        pass

    def set_max_emit_fps(self, max_emit_fps: float | None) -> None:
        pass


@pytest.fixture(autouse=True)
def _quick(monkeypatch) -> None:
    monkeypatch.setattr("neurowatch.widgets.video_wall.FrameReaderThread", _NoFrames)
    monkeypatch.setattr(official_plugin_cards, "POLL_MS", 10)


MANAGED = {"version": "0.2.3", "path": "/data/nw-motion/0.2.3/bin/nw-motion", "changed": False}
MANIFEST = {"id": "other.counter", "name": "Counter", "vendor": "Example", "version": "1.0.0"}

TOTAL = 10_000_000
INSTALL_STEPS: list[dict[str, Any]] = [
    {"step": "resolving"},
    {"step": "downloading", "version": "0.3.0", "progress": {"done": 0, "total": TOTAL}},
    {"step": "downloading", "version": "0.3.0", "progress": {"done": 4_000_000, "total": TOTAL}},
    {"step": "verifying", "version": "0.3.0"},
    {"step": "installing", "version": "0.3.0"},
    {"step": "starting", "version": "0.3.0"},
    {"step": "adding", "version": "0.3.0"},
    {"step": "checking", "version": "0.3.0"},
    {"step": "approving", "version": "0.3.0"},
    {"step": "done", "version": "0.3.0", "server_id": "nw.motion", "approved": True},
]


def entry(ident: str, name: str, **changes: Any) -> dict[str, Any]:
    raw: dict[str, Any] = {
        "id": ident,
        "name": name,
        "summary": f"{name} for your cameras.",
        "repository": f"example/{ident}",
        "supported": True,
        "running": False,
        "state": "not_installed",
    }
    raw.update(changes)
    return raw


class FakeRecorder:
    """The Plugins page's calls and ``plugins.official.*``, in memory. A job
    goes one step further at each read of it; ``hold`` keeps it at its last
    step but one until a cancel."""

    def __init__(self) -> None:
        self.plugins: list[dict[str, Any]] = [
            entry("nw.motion", "NeuroWatch Motion"),
            entry("nw.detect", "NeuroWatch Detect"),
        ]
        self.config: dict[str, Any] = {"servers": [], "bindings": []}
        self.calls: list[tuple[str, dict[str, Any]]] = []
        self.scripts: dict[str, list[dict[str, Any]]] = {"install": INSTALL_STEPS}
        self.jobs: dict[str, dict[str, Any]] = {}
        self.run_error: Exception | None = None
        self.list_error: Exception | None = None
        self.check: dict[str, Any] | Exception = {"latest": "0.2.3", "newer": False}
        self.hold = False
        self.cancelled: set[str] = set()
        #: What a finished job changes: (plugin, action) -> changes to its entry.
        self.after: dict[tuple[str, str], dict[str, Any]] = {}
        self.servers_after: dict[tuple[str, str], dict[str, Any]] = {}
        self._lock = threading.Lock()

    def entry(self, plugin: str) -> dict[str, Any]:
        return next(p for p in self.plugins if p["id"] == plugin)

    def method_calls(self, method: str) -> list[dict[str, Any]]:
        return [params for name, params in self.calls if name == method]

    def __call__(self, method: str, params: dict[str, Any]) -> Any:
        with self._lock:
            self.calls.append((method, copy.deepcopy(params)))
            return self._answer(method, params)

    def _answer(self, method: str, params: dict[str, Any]) -> Any:
        if method == "plugins.get":
            return copy.deepcopy(self.config)
        if method == "plugins.status":
            return {
                "plugins": [
                    {"id": s["id"], "state": "connected", "manifest": MANIFEST, "bindings": {}}
                    for s in self.config["servers"]
                ]
            }
        if method == "camera.list":
            return []
        if method == "plugins.official.list":
            if self.list_error is not None:
                raise self.list_error
            return {"plugins": copy.deepcopy(self.plugins)}
        if method == "plugins.official.run":
            if self.run_error is not None:
                raise self.run_error
            ident = f"job-{len(self.jobs) + 1}"
            plugin, action = params["plugin"], params["action"]
            self.jobs[ident] = {
                "plugin": plugin,
                "action": action,
                "steps": copy.deepcopy(self.scripts[action]),
                "at": -1,
            }
            return {"job": ident}
        if method == "plugins.official.job":
            return self._read_job(params["job"])
        if method == "plugins.official.cancel":
            self.cancelled.add(params["job"])
            return {"ok": True}
        if method == "plugins.official.check_update":
            if isinstance(self.check, Exception):
                raise self.check
            self.entry(params["plugin"])["latest"] = self.check["latest"]
            if "installed" in self.check:
                self.entry(params["plugin"])["update_available"] = self.check["newer"]
            return copy.deepcopy(self.check)
        raise AssertionError(method)

    def _read_job(self, ident: str) -> dict[str, Any]:
        job = self.jobs.get(ident)
        if job is None:
            raise IpcError(-32602, "No such job", {"code": "not_found"})
        base = {"job": ident, "plugin": job["plugin"], "action": job["action"]}
        last = len(job["steps"]) - 1
        if ident in self.cancelled and job["steps"][job["at"]]["step"] in (
            "resolving",
            "downloading",
        ):
            view = {
                **base,
                "step": "cancelled",
                "error": {"code": "cancelled", "message": "Cancelled"},
            }
            self._finish(job, view)
            return view
        if not (self.hold and job["at"] >= last - 1):
            job["at"] = min(job["at"] + 1, last)
        view = {**base, **job["steps"][job["at"]]}
        if view["step"] in ("done", "failed", "cancelled"):
            self._finish(job, view)
        return view

    def _finish(self, job: dict[str, Any], view: dict[str, Any]) -> None:
        plugin = self.entry(job["plugin"])
        plugin["job"] = view
        if view["step"] == "done":
            plugin.update(self.after.get((job["plugin"], job["action"]), {}))
            server = self.servers_after.get((job["plugin"], job["action"]))
            if server is not None:
                self.config["servers"].append(server)


def _cards(qtbot, recorder: FakeRecorder) -> OfficialPluginCards:
    cards = OfficialPluginCards(recorder)
    qtbot.addWidget(cards)
    cards.resize(900, 300)
    cards.show()
    cards.refresh()
    qtbot.waitUntil(lambda: len(cards.cards) == 2, timeout=3000)
    return cards


def _texts(card) -> dict[str, str]:
    return {key: button.text() for key, button in card.buttons.items()}


def test_install_shows_its_progress_then_reads_the_plugins_again(qtbot) -> None:
    recorder = FakeRecorder()
    recorder.after[("nw.motion", "install")] = {
        "state": "approved",
        "running": True,
        "installed": {"source": "recorder_managed", "path": "/p", "version": "0.3.0"},
        "managed": {**MANAGED, "version": "0.3.0"},
    }
    cards = _cards(qtbot, recorder)
    motion, detect = cards.cards["nw.motion"], cards.cards["nw.detect"]
    assert _texts(motion) == {"install": "Install and Enable"}
    assert motion.status.text() == "Not installed"
    assert cards.available and cards.wants_attention()

    seen: list[tuple[str, int, bool]] = []
    cards.attention_changed.connect(
        lambda: seen.append(
            (
                motion.progress_text.text(),
                motion.progress_bar.value(),
                detect.buttons["install"].isEnabled(),
            )
        )
    )
    with qtbot.waitSignal(cards.job_finished, timeout=5000):
        motion.buttons["install"].click()
    assert recorder.method_calls("plugins.official.run") == [
        {"plugin": "nw.motion", "action": "install"}
    ]
    shown = [text for text, _value, _enabled in seen]
    assert "Installing NeuroWatch Motion: Finding the latest release…" in shown
    assert "Installing NeuroWatch Motion 0.3.0: Downloading 4.0 MB of 10.0 MB (40%)…" in shown
    assert any(value == 40 for _text, value, _enabled in seen), "the bar follows the bytes"
    assert "Installing NeuroWatch Motion 0.3.0: Approving it…" in shown
    running = [enabled for text, _value, enabled in seen if text]
    assert running and not any(running), "Detect waits while Motion installs"

    # Read again: Motion is on, and Detect can be installed.
    qtbot.waitUntil(lambda: motion.status.text() == "On", timeout=3000)
    assert motion.outcome.text() == "NeuroWatch Motion 0.3.0 is on."
    assert _texts(motion) == {"check_update": "Check for Update", "uninstall": "Uninstall…"}
    assert motion.progress_bar.isHidden() and motion.progress_text.isHidden()
    assert detect.buttons["install"].isEnabled()
    assert cards.wants_attention(), "Detect is not installed yet"
    cards.shutdown()


def test_a_failure_shows_the_recorders_words_and_retry(qtbot) -> None:
    recorder = FakeRecorder()
    message = "NeuroWatch could not reach GitHub; check the connection (or HTTPS_PROXY)"
    recorder.scripts["install"] = [
        {"step": "resolving"},
        {"step": "failed", "error": {"code": "offline", "message": message}},
    ]
    cards = _cards(qtbot, recorder)
    motion = cards.cards["nw.motion"]
    with qtbot.waitSignal(cards.job_finished, timeout=5000):
        motion.buttons["install"].click()
    qtbot.waitUntil(lambda: motion.error.text() == message + ".", timeout=3000)
    assert _texts(motion) == {"install": "Retry"}
    assert motion.buttons["install"].isEnabled()
    # Retry runs the same action again.
    recorder.scripts["install"] = INSTALL_STEPS
    with qtbot.waitSignal(cards.job_finished, timeout=5000):
        motion.buttons["install"].click()
    assert len(recorder.method_calls("plugins.official.run")) == 2
    cards.shutdown()


def test_a_start_the_recorder_refuses_says_why(qtbot) -> None:
    recorder = FakeRecorder()
    recorder.run_error = IpcError(
        -32602,
        "NeuroWatch is already working on NeuroWatch Detect; wait for it to finish",
        {"code": "busy"},
    )
    cards = _cards(qtbot, recorder)
    motion = cards.cards["nw.motion"]
    with qtbot.waitSignal(cards.job_finished, timeout=5000):
        motion.buttons["install"].click()
    assert motion.error.text() == (
        "NeuroWatch is already working on NeuroWatch Detect; wait for it to finish."
    )
    assert _texts(motion) == {"install": "Retry"}
    assert recorder.method_calls("plugins.official.job") == [], "no job to read"
    cards.shutdown()


def test_cancel_is_offered_while_downloading_and_stops_the_job(qtbot) -> None:
    recorder = FakeRecorder()
    recorder.scripts["install"] = [
        {"step": "resolving"},
        {"step": "downloading", "progress": {"done": 1000}},
        {"step": "downloading", "progress": {"done": 2000}},
        {"step": "verifying"},
    ]
    recorder.hold = True  # stays downloading until cancelled
    cards = _cards(qtbot, recorder)
    motion = cards.cards["nw.motion"]
    motion.buttons["install"].click()
    qtbot.waitUntil(lambda: "Downloading" in motion.progress_text.text(), timeout=3000)
    assert _texts(motion) == {"cancel": "Cancel"}
    with qtbot.waitSignal(cards.job_finished, timeout=5000):
        motion.buttons["cancel"].click()
    assert recorder.method_calls("plugins.official.cancel") == [{"job": "job-1"}]
    qtbot.waitUntil(lambda: motion.outcome.text() == "Cancelled.", timeout=3000)
    assert _texts(motion) == {"install": "Install and Enable"}
    cards.shutdown()


def _managed_motion(recorder: FakeRecorder) -> None:
    recorder.entry("nw.motion").update(
        state="approved",
        running=True,
        server_id="nw.motion",
        installed={"source": "recorder_managed", "path": "/p", "version": "0.2.3"},
        managed=MANAGED,
    )


def test_uninstall_asks_first(qtbot, monkeypatch) -> None:
    recorder = FakeRecorder()
    _managed_motion(recorder)
    recorder.scripts["uninstall"] = [{"step": "removing"}, {"step": "done"}]
    recorder.after[("nw.motion", "uninstall")] = {
        "state": "not_installed",
        "running": False,
        "server_id": None,
        "installed": None,
        "managed": None,
    }
    cards = _cards(qtbot, recorder)
    motion = cards.cards["nw.motion"]
    asked: list[tuple[str, str, dict[str, Any]]] = []

    def answer(yes: bool):
        def confirm(_parent, title, text, **kwargs) -> bool:
            asked.append((title, text, kwargs))
            return yes

        return confirm

    monkeypatch.setattr(official_plugin_cards, "confirm_action", answer(False))
    motion.buttons["uninstall"].click()
    assert asked[-1][0] == "Uninstall NeuroWatch Motion"
    assert asked[-1][2] == {"confirm_text": "Uninstall", "destructive": True}
    qtbot.wait(50)
    assert recorder.method_calls("plugins.official.run") == [], "Cancel keeps it"

    monkeypatch.setattr(official_plugin_cards, "confirm_action", answer(True))
    with qtbot.waitSignal(cards.job_finished, timeout=5000):
        motion.buttons["uninstall"].click()
    assert recorder.method_calls("plugins.official.run") == [
        {"plugin": "nw.motion", "action": "uninstall"}
    ]
    qtbot.waitUntil(lambda: motion.status.text() == "Not installed", timeout=3000)
    assert motion.outcome.text() == "NeuroWatch Motion was uninstalled."
    assert _texts(motion) == {"install": "Install and Enable"}
    cards.shutdown()


def test_check_for_update_newer_and_not(qtbot) -> None:
    recorder = FakeRecorder()
    _managed_motion(recorder)
    recorder.check = {"latest": "0.2.3", "installed": "0.2.3", "newer": False}
    cards = _cards(qtbot, recorder)
    motion = cards.cards["nw.motion"]
    motion.buttons["check_update"].click()
    assert motion.progress_text.text() == "Checking for an update…"
    assert not motion.buttons["uninstall"].isEnabled(), "nothing else while it checks"
    qtbot.waitUntil(
        lambda: motion.outcome.text() == "Up to date: 0.2.3 is the latest release.",
        timeout=3000,
    )
    assert recorder.method_calls("plugins.official.check_update") == [{"plugin": "nw.motion"}]
    assert _texts(motion) == {"check_update": "Check for Update", "uninstall": "Uninstall…"}

    recorder.check = {"latest": "0.3.0", "installed": "0.2.3", "newer": True}
    motion.buttons["check_update"].click()
    qtbot.waitUntil(lambda: "update" in motion.buttons, timeout=3000)
    assert _texts(motion) == {"update": "Update to 0.3.0", "uninstall": "Uninstall…"}
    assert motion.outcome.text() == "Version 0.3.0 is available."

    # Update runs as a job.
    recorder.scripts["update"] = INSTALL_STEPS
    with qtbot.waitSignal(cards.job_finished, timeout=5000):
        motion.buttons["update"].click()
    assert recorder.method_calls("plugins.official.run")[-1] == {
        "plugin": "nw.motion",
        "action": "update",
    }
    cards.shutdown()


def test_a_failed_update_check_says_why(qtbot) -> None:
    recorder = FakeRecorder()
    _managed_motion(recorder)
    recorder.check = IpcError(-32602, "NeuroWatch could not reach GitHub", {"code": "offline"})
    cards = _cards(qtbot, recorder)
    motion = cards.cards["nw.motion"]
    motion.buttons["check_update"].click()
    qtbot.waitUntil(
        lambda: (
            motion.error.text()
            == "Could not check for an update: NeuroWatch could not reach GitHub."
        ),
        timeout=3000,
    )
    assert motion.buttons["check_update"].isEnabled()
    cards.shutdown()


def test_a_job_running_when_the_page_opens_is_shown_and_followed(qtbot) -> None:
    recorder = FakeRecorder()
    recorder.jobs["job-7"] = {
        "plugin": "nw.detect",
        "action": "install",
        "steps": copy.deepcopy(INSTALL_STEPS),
        "at": 1,
    }
    recorder.entry("nw.detect")["job"] = {
        "job": "job-7",
        "plugin": "nw.detect",
        "action": "install",
        "step": "downloading",
    }
    cards = OfficialPluginCards(recorder)
    qtbot.addWidget(cards)
    cards.show()
    with qtbot.waitSignal(cards.job_finished, timeout=5000):
        cards.refresh()
    assert recorder.method_calls("plugins.official.run") == [], "nothing new started"
    assert {"job": "job-7"} in recorder.method_calls("plugins.official.job")
    detect = cards.cards["nw.detect"]
    on = "NeuroWatch Detect 0.3.0 is on."
    qtbot.waitUntil(lambda: detect.outcome.text() == on, timeout=3000)
    cards.shutdown()


def test_leaving_the_page_lets_go_of_the_job_and_nothing_touches_the_cards(qtbot) -> None:
    recorder = FakeRecorder()
    recorder.scripts["install"] = [
        {"step": "resolving"},
        {"step": "downloading", "progress": {"done": 1000}},
        {"step": "verifying"},
    ]
    recorder.hold = True  # stays downloading
    cards = _cards(qtbot, recorder)
    motion = cards.cards["nw.motion"]
    before = threads.alive_count()
    motion.buttons["install"].click()
    qtbot.waitUntil(lambda: "Downloading" in motion.progress_text.text(), timeout=3000)
    cards.shutdown()
    cards.close()

    # From here the job moves on in the recorder (a read would now see it
    # verify and finish), so a worker still reporting would change the card.
    recorder.hold = False
    signals: list[str] = []
    cards.attention_changed.connect(lambda: signals.append("attention_changed"))
    cards.job_finished.connect(lambda: signals.append("job_finished"))
    left = _card_state(motion)

    qtbot.waitUntil(lambda: threads.alive_count() <= before, timeout=3000)
    reads = len(recorder.method_calls("plugins.official.job"))
    qtbot.wait(100)  # many POLL_MS (10 ms here)
    assert len(recorder.method_calls("plugins.official.job")) == reads, "no more reads"
    assert signals == [], "nothing redrew the cards"
    assert _card_state(motion) == left, "the card is as it was left"
    assert recorder.method_calls("plugins.official.list") == [{}], "nor read the list again"


def _card_state(card) -> tuple[object, ...]:
    """Everything ``PluginCard.show_card`` sets."""
    labels = (
        card.title,
        card.status,
        card.detail,
        card.note,
        card.outcome,
        card.error,
        card.progress_text,
    )
    return (
        tuple((label.text(), label.isHidden()) for label in labels),
        card.progress_bar.isHidden(),
        card.progress_bar.value(),
        tuple((key, button.text(), button.isEnabled()) for key, button in card.buttons.items()),
    )


def test_none_for_a_user_who_is_not_an_administrator(qtbot, monkeypatch) -> None:
    monkeypatch.setattr(official_plugin_cards, "may", lambda role: role != "admin")
    recorder = FakeRecorder()
    cards = OfficialPluginCards(recorder)
    qtbot.addWidget(cards)
    cards.refresh()
    qtbot.wait(50)
    assert not cards.available and cards.cards == {}
    assert recorder.calls == []


def test_none_from_a_recorder_without_the_methods(qtbot) -> None:
    recorder = FakeRecorder()
    recorder.list_error = IpcError(-32601, "Method not found")
    cards = OfficialPluginCards(recorder)
    qtbot.addWidget(cards)
    with qtbot.waitSignal(cards.attention_changed, timeout=3000):
        cards.refresh()
    assert not cards.available and not cards.wants_attention()


# ── On the Plugins page ──────────────────────────────────────────────────


def _view(qtbot, recorder: FakeRecorder):
    from neurowatch.widgets.plugins_view import PluginsView

    view = PluginsView(None, rpc=recorder)
    qtbot.addWidget(view)
    view.resize(1200, 800)
    view.show()
    view.activate()
    qtbot.waitUntil(lambda: view._snapshot is not None and view._job is None, timeout=3000)
    return view


def test_the_empty_page_holds_the_cards_above_add_plugin(qtbot) -> None:
    view = _view(qtbot, FakeRecorder())
    qtbot.waitUntil(lambda: view.official.isVisibleTo(view), timeout=3000)
    assert view.pages.currentWidget() is view.empty_page
    assert view._empty_card.isAncestorOf(view.official)
    assert view.empty_label.text().startswith("No plugins yet. Set up one of NeuroWatch's own")
    assert view.empty_add.isVisibleTo(view), "Add Plugin… stays"
    body = view._empty_card.layout()
    items = [body.itemAt(i) for i in range(body.count())]
    slot = next(i for i, item in enumerate(items) if item.layout() is view._official_empty)
    button = next(i for i, item in enumerate(items) if item.widget() is view.empty_add)
    assert slot < button, "above Add Plugin…"
    assert view._empty_card.width() > 520, "wide enough for two cards side by side"
    view.stop()


COUNTER = {"id": "counter", "address": "unix:/tmp/c.sock", "enabled": True}


def _listed(recorder: FakeRecorder) -> FakeRecorder:
    """The recorder has a plugin of its own: the Plugins page lists it."""
    recorder.config = {"servers": [dict(COUNTER)], "bindings": []}
    return recorder


def _both_approved(recorder: FakeRecorder) -> FakeRecorder:
    """Motion is NeuroWatch's copy, Detect came with its Linux package."""
    _managed_motion(recorder)
    recorder.entry("nw.detect").update(
        state="approved",
        running=True,
        server_id="nw.detect",
        installed={"source": "linux_package", "path": "/opt/nw-detect", "version": "0.1.4"},
    )
    return recorder


def _at_the_top(view) -> bool:
    """The row is in the first slot of the page's right-hand column, above
    the connection messages and the selection."""
    content = view._official_top.parent()
    first = content.itemAt(0) if content is not None else None
    return (
        view._official_top.indexOf(view.official) >= 0
        and first is not None
        and first.layout() is view._official_top
        and not view._empty_card.isAncestorOf(view.official)
    )


def test_the_list_page_shows_the_compact_row_while_one_is_not_approved(qtbot) -> None:
    recorder = _listed(FakeRecorder())
    view = _view(qtbot, recorder)
    qtbot.waitUntil(lambda: view.official.isVisibleTo(view), timeout=3000)
    assert view.pages.currentWidget() is view.plugin_page
    assert not view._empty_card.isAncestorOf(view.official), "at the top of the page"
    assert view.official.compact and view.official.compact_box.isVisibleTo(view)
    motion = view.official.cards["nw.motion"]
    assert _texts(motion) == {"install": "Install and Enable"}
    assert motion.status.text() == "Not installed"
    # Both approved (owner's decision, 2026-12-17): the row stays.
    for plugin in recorder.plugins:
        plugin.update(state="approved", running=True, server_id=plugin["id"])
    view.official.refresh()
    qtbot.waitUntil(lambda: motion.status.text() == "On", timeout=3000)
    assert view.official.isVisibleTo(view) and view.official.compact
    view.stop()


def test_the_warning_goes_by_itself_once_an_approved_plugin_has_connected(qtbot) -> None:
    """Right after the approval the recorder still says the plugin waits,
    until it has connected again: the row follows without leaving the page."""
    recorder = _listed(FakeRecorder())
    waiting = {"step": "done", "action": "enable", "plugin": "nw.motion", "job": "j"}
    recorder.entry("nw.motion").update(
        state="added_pending", server_id="counter", job={**waiting, "approved": False}
    )
    state = "pending_approval"
    answer = recorder._answer

    def with_state(method: str, params: dict[str, Any]) -> Any:
        if method == "plugins.approve":
            return {}
        result = answer(method, params)
        if method == "plugins.status":
            for plugin in result["plugins"]:
                plugin["state"] = state
        return result

    recorder._answer = with_state
    view = _view(qtbot, recorder)
    view._timer.stop()  # polled by hand
    qtbot.waitUntil(lambda: "nw.motion" in view.official.cards, timeout=3000)
    motion = view.official.cards["nw.motion"]
    view._approve(view._snapshot.config.servers[0], "key")
    qtbot.waitUntil(lambda: view._job is None and view.official._list_job is None, timeout=3000)
    assert motion.outcome.text().startswith("Added, but not approved automatically")

    recorder.entry("nw.motion")["state"] = "approved"
    state = "connected"
    view._poll()
    qtbot.waitUntil(lambda: motion.status.text() == "On", timeout=3000)
    assert motion.outcome.isHidden() or not motion.outcome.text()
    # Nothing changed: not read again at every poll.
    qtbot.waitUntil(lambda: view.official._list_job is None, timeout=3000)
    reads = len(recorder.method_calls("plugins.official.list"))
    view._poll()
    qtbot.waitUntil(lambda: view._poll_job is None, timeout=3000)
    assert len(recorder.method_calls("plugins.official.list")) == reads
    view.stop()


# ── The compact row at the top of the list page ──────────────────────────


def _row_view(qtbot, recorder: FakeRecorder):
    view = _view(qtbot, _listed(recorder))
    qtbot.waitUntil(
        lambda: len(view.official.cards) == 2 and view.official.isVisibleTo(view), timeout=3000
    )
    return view


def test_both_approved_keeps_the_compact_row_at_the_top_of_the_list_page(qtbot) -> None:
    recorder = _both_approved(FakeRecorder())
    recorder.entry("nw.motion")["managed"] = {**MANAGED, "changed": True}
    view = _row_view(qtbot, recorder)
    cards = view.official
    assert cards.compact and _at_the_top(view)
    assert view.pages.currentWidget() is view.plugin_page, "the selection is as before"
    assert view.tree.topLevelItemCount() == 1, "the recorder's own plugin is listed as before"
    assert view.side.isVisible() and view.add_button.isVisible(), "Add Plugin… stays"
    motion, detect = cards.cards["nw.motion"], cards.cards["nw.detect"]
    assert isinstance(motion, CompactPluginLine) and isinstance(detect, CompactPluginLine)
    assert (motion.title.text(), motion.status.text()) == ("NeuroWatch Motion", "On")
    assert motion.brief.full_text() == "Version 0.2.3 · Installed by NeuroWatch"
    assert _texts(motion) == {
        "install": "Reinstall",
        "check_update": "Check for Update",
        "uninstall": "Uninstall…",
    }
    assert all(button.isEnabled() for button in motion.buttons.values())
    assert "Reinstall it to repair it" in motion.note.text()
    # A Linux package's copy: no Update or Uninstall from here.
    assert detect.status.text() == "On"
    assert detect.brief.full_text() == "Version 0.1.4 · Linux package"
    assert _texts(detect) == {}
    assert "package manager" in detect.toolTip(), "what it is, on hover"
    # One line per plugin: the buttons beside the name.
    button = motion.buttons["uninstall"]
    qtbot.waitUntil(
        lambda: (
            button.geometry().left() > motion.title.geometry().right()
            and button.geometry().top() < motion.title.geometry().bottom()
        ),
        timeout=3000,
    )
    view.stop()


def test_the_compact_row_offers_nothing_for_a_plugin_added_from_another_computer(qtbot) -> None:
    recorder = _both_approved(FakeRecorder())
    recorder.entry("nw.detect").update(state="other_computer", installed=None, running=False)
    view = _row_view(qtbot, recorder)
    detect = view.official.cards["nw.detect"]
    assert detect.status.text() == "On another computer"
    assert detect.brief.full_text() == "Managed on another computer"
    assert _texts(detect) == {}
    view.stop()


def test_the_compact_row_checks_for_an_update_and_updates(qtbot) -> None:
    recorder = _both_approved(FakeRecorder())
    recorder.check = {"latest": "0.2.3", "installed": "0.2.3", "newer": False}
    view = _row_view(qtbot, recorder)
    motion = view.official.cards["nw.motion"]
    motion.buttons["check_update"].click()
    assert motion.progress_text.text() == "Checking for an update…"
    assert motion.progress_bar.isVisibleTo(motion)
    assert not motion.buttons["uninstall"].isEnabled(), "nothing else while it checks"
    qtbot.waitUntil(
        lambda: motion.outcome.text() == "Up to date: 0.2.3 is the latest release.",
        timeout=3000,
    )
    assert recorder.method_calls("plugins.official.check_update") == [{"plugin": "nw.motion"}]
    assert motion.progress_bar.isHidden()

    recorder.check = {"latest": "0.3.0", "installed": "0.2.3", "newer": True}
    motion.buttons["check_update"].click()
    qtbot.waitUntil(lambda: "update" in motion.buttons, timeout=3000)
    assert _texts(motion) == {"update": "Update to 0.3.0", "uninstall": "Uninstall…"}
    assert motion.outcome.text() == "Version 0.3.0 is available."

    # Update runs as a job, its progress in the row.
    recorder.scripts["update"] = INSTALL_STEPS
    recorder.after[("nw.motion", "update")] = {
        "installed": {"source": "recorder_managed", "path": "/p", "version": "0.3.0"},
        "managed": {**MANAGED, "version": "0.3.0"},
        "update_available": False,
    }
    seen: list[tuple[str, bool]] = []
    view.official.attention_changed.connect(
        lambda: seen.append((motion.progress_text.text(), motion.progress_bar.isVisibleTo(motion)))
    )
    loads = len(recorder.method_calls("plugins.get"))
    with qtbot.waitSignal(view.official.job_finished, timeout=5000):
        motion.buttons["update"].click()
    assert recorder.method_calls("plugins.official.run") == [
        {"plugin": "nw.motion", "action": "update"}
    ]
    assert ("Updating NeuroWatch Motion 0.3.0: Downloading 4.0 MB of 10.0 MB (40%)…", True) in seen
    qtbot.waitUntil(lambda: motion.outcome.text() == "Updated to 0.3.0; it is on.", timeout=3000)
    # The list read again after the job has the new version.
    qtbot.waitUntil(
        lambda: motion.brief.full_text() == "Version 0.3.0 · Installed by NeuroWatch",
        timeout=3000,
    )
    qtbot.waitUntil(lambda: len(recorder.method_calls("plugins.get")) > loads, timeout=3000)
    assert view.official.compact and _at_the_top(view)
    view.stop()


def test_the_compact_row_uninstalls_after_asking(qtbot, monkeypatch) -> None:
    recorder = _both_approved(FakeRecorder())
    recorder.scripts["uninstall"] = [{"step": "removing"}, {"step": "done"}]
    recorder.after[("nw.motion", "uninstall")] = {
        "state": "not_installed",
        "running": False,
        "server_id": None,
        "installed": None,
        "managed": None,
    }
    view = _row_view(qtbot, recorder)
    motion = view.official.cards["nw.motion"]
    asked: list[tuple[str, dict[str, Any]]] = []

    def answer(yes: bool):
        def confirm(_parent, title, _text, **kwargs) -> bool:
            asked.append((title, kwargs))
            return yes

        return confirm

    monkeypatch.setattr(official_plugin_cards, "confirm_action", answer(False))
    motion.buttons["uninstall"].click()
    assert asked == [
        ("Uninstall NeuroWatch Motion", {"confirm_text": "Uninstall", "destructive": True})
    ]
    qtbot.wait(50)
    assert recorder.method_calls("plugins.official.run") == [], "Cancel keeps it"

    monkeypatch.setattr(official_plugin_cards, "confirm_action", answer(True))
    with qtbot.waitSignal(view.official.job_finished, timeout=5000):
        motion.buttons["uninstall"].click()
    assert recorder.method_calls("plugins.official.run") == [
        {"plugin": "nw.motion", "action": "uninstall"}
    ]
    qtbot.waitUntil(lambda: motion.status.text() == "Not installed", timeout=3000)
    assert motion.outcome.text() == "NeuroWatch Motion was uninstalled."
    assert _texts(motion) == {"install": "Install and Enable"}
    assert view.official.compact and _at_the_top(view), "the list page keeps the row"
    view.stop()


def test_the_compact_row_shows_a_jobs_progress_and_cancel(qtbot) -> None:
    recorder = _both_approved(FakeRecorder())
    recorder.entry("nw.motion").update(latest="0.3.0", update_available=True)
    downloading = {
        "step": "downloading",
        "version": "0.3.0",
        "progress": {"done": 4_000_000, "total": TOTAL},
    }
    recorder.scripts["update"] = [
        {"step": "resolving"},
        downloading,
        downloading,
        {"step": "verifying"},
    ]
    recorder.hold = True  # stays downloading until cancelled
    view = _row_view(qtbot, recorder)
    motion = view.official.cards["nw.motion"]
    assert _texts(motion) == {"update": "Update to 0.3.0", "uninstall": "Uninstall…"}
    motion.buttons["update"].click()
    qtbot.waitUntil(lambda: "Downloading" in motion.progress_text.text(), timeout=3000)
    assert motion.progress_text.text() == (
        "Updating NeuroWatch Motion 0.3.0: Downloading 4.0 MB of 10.0 MB (40%)…"
    )
    assert motion.progress_bar.isVisibleTo(motion) and motion.progress_bar.value() == 40
    assert _texts(motion) == {"cancel": "Cancel"}
    assert motion.buttons["cancel"].isEnabled()
    with qtbot.waitSignal(view.official.job_finished, timeout=5000):
        motion.buttons["cancel"].click()
    assert recorder.method_calls("plugins.official.cancel") == [{"job": "job-1"}]
    qtbot.waitUntil(
        lambda: _texts(motion) == {"update": "Update to 0.3.0", "uninstall": "Uninstall…"},
        timeout=3000,
    )
    assert motion.progress_bar.isHidden() and motion.progress_text.isHidden()
    view.stop()


def test_the_compact_row_shows_an_error_with_retry(qtbot) -> None:
    recorder = _both_approved(FakeRecorder())
    recorder.entry("nw.motion").update(latest="0.3.0", update_available=True)
    message = "There is not enough free disk space on /data"
    recorder.scripts["update"] = [
        {"step": "resolving"},
        {"step": "failed", "error": {"code": "disk_full", "message": message}},
    ]
    view = _row_view(qtbot, recorder)
    motion = view.official.cards["nw.motion"]
    with qtbot.waitSignal(view.official.job_finished, timeout=5000):
        motion.buttons["update"].click()
    qtbot.waitUntil(lambda: motion.error.text() == message + ".", timeout=3000)
    assert motion.error.isVisibleTo(motion)
    assert _texts(motion) == {"update": "Retry", "uninstall": "Uninstall…"}
    assert motion.buttons["update"].isEnabled()
    # Retry runs the update again.
    recorder.scripts["update"] = INSTALL_STEPS
    with qtbot.waitSignal(view.official.job_finished, timeout=5000):
        motion.buttons["update"].click()
    assert recorder.method_calls("plugins.official.run") == [
        {"plugin": "nw.motion", "action": "update"},
        {"plugin": "nw.motion", "action": "update"},
    ]
    view.stop()


@pytest.mark.parametrize("reason", ["not_admin", "older_recorder"])
def test_the_list_page_has_no_row_for_them(qtbot, monkeypatch, reason: str) -> None:
    recorder = _listed(_both_approved(FakeRecorder()))
    if reason == "not_admin":
        monkeypatch.setattr(official_plugin_cards, "may", lambda role: False)
    else:
        recorder.list_error = IpcError(-32601, "Method not found")
    view = _view(qtbot, recorder)
    qtbot.wait(100)
    assert view.pages.currentWidget() is view.plugin_page
    assert view.tree.topLevelItemCount() == 1, "the list page is as before"
    assert not view.official.isVisibleTo(view)
    assert view.official.cards == {}
    if reason == "not_admin":
        assert recorder.method_calls("plugins.official.list") == [], "not even asked"
    view.stop()


def test_the_compact_row_is_lower_than_the_cards(qtbot) -> None:
    cards = _cards(qtbot, _both_approved(FakeRecorder()))
    width = 880  # the list page's column in a 1200-wide window

    def height() -> int:
        layout = cards.layout()
        layout.invalidate()
        layout.activate()
        wanted = cards.heightForWidth(width)
        return wanted if wanted > 0 else cards.sizeHint().height()

    assert not cards.compact and all(isinstance(c, PluginCard) for c in cards.cards.values())
    # Qt shows a widget added to a shown one on the next pass of the event loop.
    qtbot.waitUntil(lambda: not any(c.isHidden() for c in cards.cards.values()), timeout=3000)
    full = height()
    cards.set_compact(True)
    assert all(isinstance(c, CompactPluginLine) for c in cards.cards.values())
    assert len(cards.cards) == 2
    compact = height()
    assert 0 < compact < full, (compact, full)
    # Back to the cards: the same widgets, nothing made again.
    shown = dict(cards._full)
    cards.set_compact(False)
    assert dict(cards.cards) == shown
    cards.shutdown()


@pytest.mark.parametrize("reason", ["not_admin", "older_recorder"])
def test_the_page_is_as_before_without_the_cards(qtbot, monkeypatch, reason: str) -> None:
    recorder = FakeRecorder()
    if reason == "not_admin":
        monkeypatch.setattr(official_plugin_cards, "may", lambda role: False)
    else:
        recorder.list_error = IpcError(-32601, "Method not found")
    view = _view(qtbot, recorder)
    qtbot.wait(100)
    assert not view.official.isVisibleTo(view)
    assert view.empty_label.text() == (
        "No plugins yet. Start a plugin program on this computer (for motion "
        "detection: nw-motion), then add it here."
    )
    assert view._empty_card.width() == 520
    assert view.empty_add.isVisibleTo(view)
    view.stop()


def test_a_finished_install_shows_the_new_plugin_in_the_list(qtbot) -> None:
    recorder = FakeRecorder()
    recorder.after[("nw.motion", "install")] = {
        "state": "approved",
        "running": True,
        "server_id": "nw.motion",
    }
    recorder.servers_after[("nw.motion", "install")] = {
        "id": "nw.motion",
        "address": "unix:/tmp/nw-motion.sock",
        "enabled": True,
    }
    view = _view(qtbot, recorder)
    qtbot.waitUntil(lambda: "nw.motion" in view.official.cards, timeout=3000)
    loads = len(recorder.method_calls("plugins.get"))
    view.official.cards["nw.motion"].buttons["install"].click()
    qtbot.waitUntil(lambda: view.side.isVisible(), timeout=5000)
    assert len(recorder.method_calls("plugins.get")) > loads, "the page read its plugins again"
    assert view.tree.topLevelItemCount() == 1
    assert view.pages.currentWidget() is view.plugin_page
    # Detect is not installed yet: the cards move to the top of the list page.
    qtbot.waitUntil(lambda: view.official.isVisibleTo(view), timeout=3000)
    assert not view._empty_card.isAncestorOf(view.official)
    view.stop()


def test_a_check_names_the_release_it_found_before_the_list_is_read_again(qtbot) -> None:
    recorder = FakeRecorder()
    _managed_motion(recorder)
    recorder.entry("nw.motion").update(latest="0.2.3", update_available=False)
    cards = _cards(qtbot, recorder)
    cards.refresh = lambda: None  # the list has not answered yet
    cards._checking = "nw.motion"
    cards._on_checked({"latest": "0.3.0", "installed": "0.2.3", "newer": True})
    motion = cards.cards["nw.motion"]
    assert _texts(motion)["update"] == "Update to 0.3.0"
    assert motion.outcome.text() == "Version 0.3.0 is available."
    cards.shutdown()
