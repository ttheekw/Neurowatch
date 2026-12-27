"""How cameras are doing in plain words: the words, the order, the summary."""

from __future__ import annotations

import json
import re
from pathlib import Path

import pytest

from neurowatch.models.camera_health import (
    ATTENTION,
    FINDING_WORDS,
    camera_verdict,
    computer_line,
    natural_key,
    ordered,
    overview,
)
from neurowatch.models.stream_health import STATUS_LABELS, parse_stream_health

_ROOT = Path(__file__).parents[2]
_HEALTH_RS = _ROOT / "crates" / "nw-backend" / "src" / "streams" / "health.rs"


def _check(status: str = "healthy", findings=(), gap: float = 2.0):
    spread = dict.fromkeys(("latest", "average", "min", "max"), gap)
    streams = [{"stream": "main", "state": "streaming", "keyframe_interval_s": spread}]
    return parse_stream_health(
        [{"camera_id": "a", "status": status, "findings": list(findings), "streams": streams}]
    )["a"]


def _finding(code: str, severity: str = "warning") -> dict:
    return {"code": code, "severity": severity, "stream": "main", "summary": "S.", "advice": "A."}


def test_the_words_are_the_portals_too():
    """The portal's own test reads its copy of this file; the integration
    check compares the two copies."""
    shared = json.loads((_ROOT / "tests/fixtures/stream-health-words.json").read_text("utf-8"))
    assert shared["statuses"] == STATUS_LABELS
    assert shared["findings"] == {code: vars(words) for code, words in FINDING_WORDS.items()}


def test_everything_the_recorder_finds_has_plain_words():
    source = _HEALTH_RS.read_text("utf-8")
    listed = re.search(r"const LONG_KEYFRAME_INTERVAL: &str.*?H265_COMPATIBILITY_NOTE: [^;]+;",
                       source, re.S)
    assert listed is not None
    codes = set(re.findall(r'= "(\w+)";', listed.group()))
    assert len(codes) >= 9
    said = {code.split(":")[0] for code in FINDING_WORDS}
    assert codes - said == {"h265_compatibility_note"}, "a note only, shown in Details"


def test_a_long_gap_between_pictures_says_how_long_in_seconds():
    verdict = camera_verdict(
        "streaming", _check("warning", [_finding("long_keyframe_interval")], 12.4)
    )
    assert (verdict.level, verdict.label) == ("look", "Needs a look")
    assert "only every 12 seconds." in verdict.problems[0].means


def test_not_being_connected_outweighs_an_older_measurement():
    check = _check("healthy")
    assert camera_verdict("offline", check).label == "Not connected"
    assert camera_verdict("unauthorized", check).label == "Wrong password"
    assert camera_verdict("streaming", check).level == "ok"
    assert camera_verdict("streaming", None).label == "Connected", "an older recorder"
    assert camera_verdict(None, None).level == "checking"
    assert camera_verdict(["odd"], check).level == "ok"


def test_the_same_problem_is_said_once_and_an_unknown_one_in_the_recorders_words():
    verdict = camera_verdict(
        "streaming",
        _check("warning", [_finding("queue_drops"), _finding("queue_drops"),
                           _finding("queue_drops", "advisory"), _finding("new_code"),
                           _finding("h265_compatibility_note", "info")]),
    )
    assert [p.title for p in verdict.problems] == [
        "Some video was not recorded", "A viewer fell behind", "S."]
    assert verdict.problems[2].fix == "A."


def test_the_order_is_attention_first_then_names_as_people_count():
    assert sorted(["Camera 10", "camera 2", "Yard"], key=natural_key) == [
        "camera 2", "Camera 10", "Yard"]
    verdicts = {"a": camera_verdict("streaming", _check()),
                "b": camera_verdict("offline", None),
                "c": camera_verdict("streaming", _check("advisory"))}
    names = {"a": "Gate", "b": "Yard", "c": "Loading bay"}
    assert ordered(verdicts, names, {}) == ["b", "c", "a"]
    assert ordered(verdicts, names, {}, "attention") == ["b", "c"]
    assert ordered(verdicts, names, {"a": 1}, "tips") == ["a"]
    assert ordered(verdicts, names, {}, "all", "BAY load") == ["c"]


@pytest.mark.parametrize(("levels", "tone", "headline"), [
    ([], "muted", "No cameras yet"),
    (["ok"], "success", "Your camera is working"),
    (["look"], "warning", "Your camera needs a look"),
    (["checking"] * 2, "info", "Checking 2 cameras…"),
    (["ok"] * 250 + ["better"] * 6, "success", "All 256 cameras are working"),
    (["ok", "checking"], "success", "1 of 2 cameras are working"),
    (["ok"] * 253 + ["look", "look", "down"], "error", "3 of 256 cameras need a look"),
])
def test_all_cameras_in_one_sentence(levels, tone, headline):
    assert overview(levels)[:2] == (tone, headline)


def test_the_computer_in_one_sentence():
    assert computer_line(None, None) == ("success", "This computer keeps up with the work.")
    tone, text = computer_line({"kind": "cpu", "severity": "warning"}, {"system_cpu_percent": 91})
    assert tone == "warning" and "very busy" in text and "processor 91% used" in text
    assert "Technical Details" in computer_line({"kind": "new", "severity": "critical"}, {})[1]
    assert set(ATTENTION) == {"down", "look", "better"}
