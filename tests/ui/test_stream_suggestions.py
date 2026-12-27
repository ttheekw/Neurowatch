"""Optimization suggestions on the Diagnostics page: a section of their own on
each camera card, apart from the problems, never part of the verdict, and
dismissed or restored per camera without waiting on the disk."""

import json
import threading
from typing import Any

import pytest

from neurowatch.models.suggestion_dismissals import SuggestionDismissals
from neurowatch.widgets.camera_diagnostics import CameraDiagnostics
from neurowatch.widgets.performance_page import PerformancePage


def _health(camera_id: str, status: str) -> dict:
    row = {
        "stream": "main",
        "state": "streaming",
        "gop_samples": 20,
        "observed_s": 120,
        "keyframe_interval_s": {"latest": 2.0, "average": 2.0, "min": 2.0, "max": 2.0},
        "audio_codec": "AAC",
        "disconnects": 0,
    }
    return {"camera_id": camera_id, "status": status, "findings": [], "streams": [row]}


_FPS = {
    "code": "high_frame_rate",
    "stream": "main",
    "summary": "Main stream runs at 30 fps; 10–15 fps is enough for most security monitoring.",
    "advice": "Set the main stream to 10–15 fps in the camera's video settings.",
    "estimate": {
        "of": "storage",
        "low_pct": 30,
        "high_pct": 53,
        "extra_days": {"low": 2.1, "high": 5.6},
    },
}
_HEVC = {
    "code": "h264_to_h265",
    "stream": "main",
    "summary": "Main stream is H.264 at 30 fps; H.265 keeps the same picture in less space.",
    "advice": "Switch the main stream to H.265 (HEVC) in the camera's video settings.",
    "estimate": {"of": "storage", "low_pct": 30, "high_pct": 50},
}


def _suggesting(camera_id: str = "a", suggestions=(_FPS, _HEVC), status: str = "healthy") -> dict:
    return {**_health(camera_id, status), "suggestions": list(suggestions)}


def _loaded_store(tmp_path) -> SuggestionDismissals:
    store = SuggestionDismissals(lambda: tmp_path / "stream-suggestions.json")
    store.start_loading()
    assert store.wait_idle()
    return store


def _rows(card) -> list[str]:
    return [row.text.text() for row in card.suggestion_rows if not row.isHidden()]


def test_suggestions_have_their_own_section_and_the_camera_stays_healthy(qtbot, tmp_path):
    view = CameraDiagnostics(dismissals=_loaded_store(tmp_path))
    qtbot.addWidget(view)
    view.update_snapshot([], [], {"a": "Gate"}, stream_health=[_suggesting()])
    card = view.cards["a"]
    assert card.health_badge.text() == "Working well"
    assert "#6ee7b7" in card.health_badge.styleSheet(), "still green"
    assert card.hint.text() == "2 optional ways to save space: see Details"
    card.details_button.click()
    assert card.advice.text() == "" and card.advice.isHidden(), "no problems listed"
    assert not card.suggestions_box.isHidden()
    assert card.suggestions_title.text() == "Optimization suggestions"
    assert _rows(card) == [
        f"{_FPS['summary']}\n~30–53% est. storage savings · ~+2.1–5.6 est. retention days"
        f"\n→ {_FPS['advice']}",
        f"{_HEVC['summary']}\n~30–50% est. storage savings\n→ {_HEVC['advice']}",
    ]
    assert card.restore_button.isHidden()
    first = card.suggestion_rows[0]
    assert first.dismiss_button.accessibleName() == f"Dismiss suggestion: {_FPS['summary']}"
    # The rows are kept on refresh.
    view.update_snapshot([], [], {"a": "Gate"}, stream_health=[_suggesting()])
    assert card.suggestion_rows[0] is first
    assert _rows(card)[0].endswith(f"\n→ {_FPS['advice']}")


def test_a_suggestion_dismissed_on_one_camera_stays_dismissed_and_can_be_restored(qtbot, tmp_path):
    store = _loaded_store(tmp_path)
    view = CameraDiagnostics(dismissals=store)
    qtbot.addWidget(view)
    health = [_suggesting("a"), _suggesting("b")]
    view.update_snapshot([], [], {"a": "Gate", "b": "Yard"}, stream_health=health)
    gate, yard = view.cards["a"], view.cards["b"]
    gate.details_button.click()
    yard.details_button.click()
    gate.suggestion_rows[0].dismiss_button.click()
    assert len(_rows(gate)) == 1 and _rows(gate)[0].startswith(_HEVC["summary"])
    assert gate.restore_button.text() == "Restore dismissed (1)"
    assert not gate.restore_button.isHidden()
    assert len(_rows(yard)) == 2, "only on that camera"
    assert store.dismissed("a") == {"high_frame_rate:main"}
    # Refreshes keep it dismissed; a page opened later reads it back.
    view.update_snapshot([], [], {"a": "Gate", "b": "Yard"}, stream_health=health)
    assert len(_rows(gate)) == 1
    assert store.wait_idle()
    later = CameraDiagnostics(dismissals=_loaded_store(tmp_path))
    qtbot.addWidget(later)
    later.update_snapshot([], [], {"a": "Gate"}, stream_health=[_suggesting("a")])
    later.cards["a"].details_button.click()
    assert len(_rows(later.cards["a"])) == 1
    # All dismissed: the section stays for Restore; the verdict never moves.
    gate.suggestion_rows[0].dismiss_button.click()
    assert _rows(gate) == []
    assert gate.suggestion_list.isHidden()
    assert not gate.suggestions_box.isHidden()
    assert gate.restore_button.text() == "Restore dismissed (2)"
    assert gate.health_badge.text() == "Working well"
    gate.restore_button.click()
    assert len(_rows(gate)) == 2
    assert gate.restore_button.isHidden()
    assert store.dismissed("a") == frozenset()


def test_a_dismissed_suggestion_no_longer_made_is_not_counted(qtbot, tmp_path):
    store = _loaded_store(tmp_path)
    store.dismiss("a", "substream_frame_rate:sub")
    view = CameraDiagnostics(dismissals=store)
    qtbot.addWidget(view)
    view.update_snapshot([], [], {"a": "Gate"}, stream_health=[_suggesting()])
    card = view.cards["a"]
    card.details_button.click()
    assert len(_rows(card)) == 2
    assert card.restore_button.isHidden()
    view.update_snapshot([], [], {"a": "Gate"}, stream_health=[_suggesting(suggestions=())])
    assert card.suggestions_box.isHidden()


def test_suggestions_wait_for_the_dismissals_without_holding_up_the_card(qtbot, tmp_path):
    release = threading.Event()
    path = tmp_path / "stream-suggestions.json"
    path.write_text(json.dumps({"dismissed": {"a": ["high_frame_rate:main"]}}), encoding="utf-8")

    def slow():
        release.wait(10)
        return path

    store = SuggestionDismissals(slow)
    store.start_loading()
    view = CameraDiagnostics(dismissals=store)
    qtbot.addWidget(view)
    view.update_snapshot([], [], {"a": "Gate"}, stream_health=[_suggesting()])
    card = view.cards["a"]
    card.details_button.click()
    # The rest of the card shows at once; the suggestions once their
    # dismissals are known, so a dismissed one never flashes up.
    assert card.health_badge.text() == "Working well"
    assert card.stream_health.text()
    assert card.suggestions_box.isHidden()
    release.set()
    qtbot.waitUntil(lambda: not card.suggestions_box.isHidden(), timeout=3000)
    assert len(_rows(card)) == 1 and _rows(card)[0].startswith(_HEVC["summary"])
    assert card.restore_button.text() == "Restore dismissed (1)"


class _BrokenStore(SuggestionDismissals):
    @property
    def loaded(self) -> bool:
        return True

    def dismissed(self, camera_id: str) -> frozenset[str]:
        raise RuntimeError("broken")

    def dismiss(self, camera_id: str, key: str) -> None:
        raise RuntimeError("broken")


def test_a_failing_store_hides_the_suggestions_and_breaks_nothing(qtbot):
    view = CameraDiagnostics(dismissals=_BrokenStore())
    qtbot.addWidget(view)
    view.update_snapshot([], [], {"a": "Gate"}, stream_health=[_suggesting()])
    card = view.cards["a"]
    assert card.suggestions_box.isHidden()
    assert card.health_badge.text() == "Working well"
    card._dismiss("high_frame_rate:main")  # raises nothing
    assert card.suggestions_box.isHidden()


@pytest.mark.parametrize("suggestions", [None, "x", [None, {"code": 1}], [{"summary": "x"}]])
def test_older_or_malformed_suggestions_show_no_section(qtbot, tmp_path, suggestions):
    view = CameraDiagnostics(dismissals=_loaded_store(tmp_path))
    qtbot.addWidget(view)
    health = _health("a", "healthy")
    if suggestions is not None:
        health["suggestions"] = suggestions
    view.update_snapshot([], [], {"a": "Gate"}, stream_health=[health])
    card = view.cards["a"]
    assert card.suggestions_box.isHidden()
    assert card.health_badge.text() == "Working well"
    view.update_snapshot([], [], {"a": "Gate"})
    assert card.suggestions_box.isHidden(), "no health check at all"


class _StubClient:
    """Answers ``stats.get_performance`` with one snapshot, every time."""

    def __init__(self, snapshot: dict) -> None:
        self.snapshot = snapshot

    def call(self, method: str, params: dict | None = None) -> Any:
        assert method == "stats.get_performance"
        return self.snapshot


def _snapshot(**fields: Any) -> dict:
    return {"captured_at_utc": "2026-12-26T12:00:00Z", "cameras": [], **fields}


def _wait_render(qtbot, page) -> None:
    with qtbot.waitSignal(page.snapshot_rendered, timeout=2000):
        page.refresh_now()


def test_optimization_suggestions_render_apart_and_keep_the_camera_healthy(qtbot):
    rows = [
        {
            "camera_id": "cam-1",
            "stream": "main",
            "state": "streaming",
            "consumers": 1,
            "roles": {"recording": 1},
        }
    ]
    health = [
        {
            "camera_id": "cam-1",
            "status": "healthy",
            "findings": [],
            "suggestions": [
                {
                    "code": "high_frame_rate",
                    "stream": "main",
                    "summary": "Main stream runs at 30 fps; 10–15 fps is enough for most security "
                    "monitoring.",
                    "advice": "Set the main stream to 10–15 fps in the camera's video settings.",
                    "estimate": {"of": "storage", "low_pct": 30, "high_pct": 53},
                }
            ],
            "streams": [
                {
                    "stream": "main",
                    "state": "streaming",
                    "gop_samples": 30,
                    "observed_s": 600,
                    "fps": {"latest": 30, "average": 30, "min": 30, "max": 30},
                }
            ],
        }
    ]
    page = PerformancePage(
        ipc_client=_StubClient(_snapshot(stream_connections=rows, stream_health=health)),
        refresh_interval_ms=0,
    )
    qtbot.addWidget(page)
    page.set_camera_names({"cam-1": "Gate"})
    _wait_render(qtbot, page)
    page._camera_diagnostics.cards["cam-1"].details_button.click()
    # The dismissals are read in the background first.
    qtbot.waitUntil(lambda: "est. storage savings" in page.snapshot_text(), timeout=3000)
    text = page.snapshot_text()
    assert "Working well" in text
    assert "Could be better" not in text and "Needs a look" not in text
    assert "Main stream runs at 30 fps" in text
    assert "~30–53% est. storage savings" in text
    assert "retention days" not in text, "no size limit known: no days made up"
