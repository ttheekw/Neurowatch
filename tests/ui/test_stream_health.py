"""The stream health check model: fail-closed parsing and the lines shown."""

from __future__ import annotations

import math

import pytest

from neurowatch.models.stream_health import (
    INLINE_FINDINGS,
    STATUS_LABELS,
    TEXT_LIMIT,
    CameraStreamHealth,
    SavingsEstimate,
    estimate_text,
    finding_lines,
    metrics_line,
    parse_stream_health,
    suggestion_text,
    visible_suggestions,
)


def _stream(**overrides: object) -> dict:
    base: dict = {
        "stream": "main",
        "state": "streaming",
        "codec": "h264",
        "profile": "high",
        "width": 1920,
        "height": 1080,
        "audio_codec": "AAC",
        "keyframe_interval_s": {"latest": 2.0, "average": 2.0, "min": 2.0, "max": 2.0},
        "fps": {"latest": 25.0, "average": 25.0, "min": 24.9, "max": 25.0},
        "fps_cv": 0.01,
        "video_bps": {
            "latest": 4_100_000,
            "average": 4_100_000,
            "min": 3_900_000,
            "max": 4_300_000,
        },
        "timestamp_jumps": 0,
        "disconnects": 0,
        "queue_drops": 0,
        "recent_drops": 0,
        "gop_samples": 30,
        "observed_s": 600.0,
    }
    base.update(overrides)
    return base


def _finding(code: str, severity: str, summary: str, advice: str = "Do this.") -> dict:
    return {
        "code": code,
        "severity": severity,
        "stream": "main",
        "summary": summary,
        "advice": advice,
    }


def _camera(camera_id: str = "cam-1", status: str = "healthy", findings=None, streams=None):
    return {
        "camera_id": camera_id,
        "status": status,
        "findings": findings or [],
        "streams": streams if streams is not None else [_stream()],
    }


def test_each_status_parses_with_its_label():
    payload = [
        _camera("a", "healthy"),
        _camera("b", "advisory", [_finding("long_keyframe_interval", "advisory", "Slow.")]),
        _camera("c", "warning", [_finding("queue_drops", "warning", "Skipped.")]),
        _camera("d", "unknown", streams=[]),
    ]
    parsed = parse_stream_health(payload)
    assert {key: value.status for key, value in parsed.items()} == {
        "a": "healthy",
        "b": "advisory",
        "c": "warning",
        "d": "unknown",
    }
    assert [parsed[key].label for key in "abcd"] == [
        "Healthy",
        "Tuning advised",
        "Issues found",
        "Waiting for data",
    ]
    assert STATUS_LABELS["unknown"] == "Waiting for data"
    stream = parsed["a"].streams[0]
    assert stream.codec == "h264"
    assert stream.keyframe_interval_s is not None
    assert stream.keyframe_interval_s.average == 2.0
    assert (stream.width, stream.height) == (1920, 1080)
    assert parsed["c"].findings[0].severity == "warning"
    assert parsed["d"].streams == ()


@pytest.mark.parametrize("payload", [None, "stream_health", 42, {"camera_id": "a"}, b"[]"])
def test_anything_but_a_list_is_nothing(payload):
    assert parse_stream_health(payload) == {}


def test_junk_entries_are_skipped_and_bad_values_left_out():
    payload = [
        None,
        "x",
        3,
        [],
        {"status": "healthy"},
        {"camera_id": 7},
        {"camera_id": ""},
        {
            "camera_id": "ok",
            "status": "on fire",
            "reencoded": "yes",
            "findings": [
                None,
                "x",
                _finding("x", "critical", "Unknown severity."),
                _finding("x", "warning", ""),
                _finding("timestamp_jumps", "advisory", "Kept."),
            ],
            "streams": [
                None,
                {"state": "streaming"},
                _stream(
                    fps_cv=math.nan,
                    width=True,
                    height=-5,
                    gop_samples=math.inf,
                    disconnects=False,
                    observed_s="long",
                    fps={"latest": 1, "average": math.nan, "min": 1, "max": 1},
                    video_bps=[1, 2, 3],
                    keyframe_interval_s="2 s",
                ),
            ],
        },
    ]
    parsed = parse_stream_health(payload)
    assert list(parsed) == ["ok"]
    camera = parsed["ok"]
    assert camera.status == "unknown", "an unknown status waits for data"
    assert camera.reencoded is False
    assert [f.summary for f in camera.findings] == ["Kept."]
    (stream,) = camera.streams
    assert stream.fps_cv is None
    assert stream.width is None and stream.height is None
    assert stream.gop_samples == 0
    assert stream.disconnects == 0, "a bool is not a number"
    assert stream.observed_s == 0.0
    assert stream.fps is None and stream.video_bps is None
    assert stream.keyframe_interval_s is None


def test_long_text_is_cut_and_control_characters_removed():
    long = "A" * 10_000
    payload = [_camera(findings=[_finding("x", "warning", long, "Fix‮\x00 it\n")])]
    finding = parse_stream_health(payload)["cam-1"].findings[0]
    assert len(finding.summary) == TEXT_LIMIT
    assert finding.advice == "Fix it"


def test_parsing_never_raises():
    class Hostile(dict):
        def get(self, *_args, **_kwargs):
            raise RuntimeError("boom")

    assert parse_stream_health([Hostile(camera_id="a")]) == {}


def test_the_order_of_findings_is_kept():
    findings = [
        _finding("queue_drops", "warning", "First."),
        _finding("long_keyframe_interval", "advisory", "Second."),
        _finding("h265_compatibility_note", "info", "Third."),
    ]
    parsed = parse_stream_health([_camera(status="warning", findings=findings)])
    assert [f.summary for f in parsed["cam-1"].findings] == ["First.", "Second.", "Third."]


def test_the_metrics_line():
    health = parse_stream_health([_camera()])["cam-1"]
    assert metrics_line(health) == (
        "Keyframe 2.0 s · 25.0 fps (steady) · 4.1 Mbps · Audio AAC · 0 reconnects"
    )
    assert metrics_line(None) == ""
    assert metrics_line(CameraStreamHealth(status="unknown")) == ""


def test_the_metrics_line_with_partial_metrics():
    partial = _stream(
        keyframe_interval_s=None,
        video_bps=None,
        audio_codec="none",
        fps={"latest": 12, "average": 15, "min": 9.8, "max": 25},
        fps_cv=0.3,
        disconnects=1,
    )
    health = parse_stream_health([_camera(streams=[partial])])["cam-1"]
    assert metrics_line(health) == "15.0 fps (unsteady) · No audio · 1 reconnect"
    # Nothing measured on a stream nobody uses: nothing to say.
    idle = {"stream": "main", "state": "disconnected"}
    assert metrics_line(parse_stream_health([_camera(streams=[idle])])["cam-1"]) == ""
    # The grid reads the substream while main is not open: the substream is shown.
    sub = _stream(stream="sub", audio_codec="other")
    health = parse_stream_health([_camera(streams=[idle, sub])])["cam-1"]
    assert metrics_line(health).startswith("Substream: Keyframe 2.0 s")
    assert "Audio: other format" in metrics_line(health)


def test_finding_lines_truncate_and_details_add_advice_and_notes():
    findings = [_finding("a", "warning", f"Issue {n}.", f"Fix {n}.") for n in range(5)]
    findings.append(
        _finding("h265_compatibility_note", "info", "Main stream is H.265.", "Use H.264.")
    )
    health = parse_stream_health([_camera(status="warning", findings=findings)])["cam-1"]
    inline = finding_lines(health, details=False)
    assert inline == ["Issue 0.", "Issue 1.", "Issue 2.", "+2 more"]
    assert len(inline) == INLINE_FINDINGS + 1
    detailed = finding_lines(health, details=True)
    assert len(detailed) == 6
    assert detailed[0] == "Issue 0. → Fix 0."
    assert detailed[-1] == "Main stream is H.265. → Use H.264."
    # A note alone is shown with Details only.
    note = parse_stream_health([_camera(findings=findings[-1:])])["cam-1"]
    assert finding_lines(note, details=False) == []
    assert finding_lines(None, details=True) == []


# Optimization suggestions.


def _suggestion(code: str = "high_frame_rate", stream: str = "main", **overrides: object) -> dict:
    base: dict = {
        "code": code,
        "stream": stream,
        "summary": "Main stream runs at 30 fps; 10–15 fps is enough for most security monitoring.",
        "advice": "Set the main stream to 10–15 fps in the camera's video settings.",
        "estimate": {"of": "storage", "low_pct": 30, "high_pct": 53},
    }
    base.update(overrides)
    return base


def test_suggestions_are_their_own_tier_and_never_the_verdict():
    parsed = parse_stream_health(
        [{**_camera(), "suggestions": [_suggestion(), _suggestion("h264_to_h265")]}]
    )["cam-1"]
    assert parsed.status == "healthy" and parsed.label == "Healthy"
    assert parsed.findings == ()
    assert [s.key for s in parsed.suggestions] == ["high_frame_rate:main", "h264_to_h265:main"]
    first = parsed.suggestions[0]
    assert first.estimate == SavingsEstimate("storage", 30, 53)
    # Suggestions are never findings: the lines of findings stay empty.
    assert finding_lines(parsed, details=False) == []
    assert finding_lines(parsed, details=True) == []


@pytest.mark.parametrize("suggestions", [None, "x", 5, {"code": "a"}, [None, 1, "x"]])
def test_missing_or_malformed_suggestions_are_none(suggestions):
    entry = _camera()
    if suggestions is not None:
        entry["suggestions"] = suggestions
    parsed = parse_stream_health([entry])["cam-1"]
    assert parsed.suggestions == ()
    assert parsed.status == "healthy"


def test_a_bad_suggestion_is_left_out_alone_and_a_bad_estimate_dropped():
    parsed = parse_stream_health(
        [
            {
                **_camera(),
                "suggestions": [
                    _suggestion(code=""),
                    _suggestion(summary=5),
                    _suggestion(estimate={"of": "money", "low_pct": 1, "high_pct": 2}),
                    _suggestion(
                        "oversized_bitrate",
                        estimate={"of": "storage", "low_pct": 60, "high_pct": 20},
                    ),
                    _suggestion(
                        "short_keyframe_interval",
                        estimate={"of": "storage", "low_pct": True, "high_pct": 20},
                    ),
                    _suggestion(
                        "substream_frame_rate",
                        "sub",
                        estimate={
                            "of": "bandwidth",
                            "low_pct": 24,
                            "high_pct": 48,
                            "extra_days": {"low": 9, "high": float("nan")},
                        },
                    ),
                    _suggestion(),  # the same key again
                ],
            }
        ]
    )["cam-1"]
    assert [s.key for s in parsed.suggestions] == [
        "high_frame_rate:main",
        "oversized_bitrate:main",
        "short_keyframe_interval:main",
        "substream_frame_rate:sub",
    ]
    assert parsed.suggestions[0].estimate is None, "unknown kind of saving"
    assert parsed.suggestions[1].estimate is None, "low above high"
    assert parsed.suggestions[2].estimate is None, "not a number"
    sub = parsed.suggestions[3].estimate
    assert sub == SavingsEstimate("bandwidth", 24, 48), "bad days are left out"


def test_suggestion_text_is_cut_and_cleaned():
    parsed = parse_stream_health(
        [{**_camera(), "suggestions": [_suggestion(summary="x‮" * 500, advice="\x00do it")]}]
    )["cam-1"]
    suggestion = parsed.suggestions[0]
    assert len(suggestion.summary) == TEXT_LIMIT and "‮" not in suggestion.summary
    assert suggestion.advice == "do it"


def test_estimates_are_said_as_estimates():
    assert estimate_text(None) == ""
    assert estimate_text(SavingsEstimate("storage", 30, 53)) == "~30–53% est. storage savings"
    assert estimate_text(SavingsEstimate("storage", 30, 30)) == "~30% est. storage savings"
    assert estimate_text(SavingsEstimate("bandwidth", 24, 48)) == ("~24–48% est. bandwidth savings")
    assert estimate_text(SavingsEstimate("storage", 24, 48, 1.6, 4.6)) == (
        "~24–48% est. storage savings · ~+1.6–4.6 est. retention days"
    )
    assert estimate_text(SavingsEstimate("storage", 30, 50, 12.4, 30.2)) == (
        "~30–50% est. storage savings · ~+12–30 est. retention days"
    )
    assert estimate_text(SavingsEstimate("storage", 30, 50, 0.0, 0.0)) == (
        "~30–50% est. storage savings"
    ), "no days to speak of"
    parsed = parse_stream_health(
        [
            {
                **_camera(),
                "suggestions": [
                    _suggestion(
                        estimate={
                            "of": "storage",
                            "low_pct": 24,
                            "high_pct": 48,
                            "extra_days": {"low": 1.6, "high": 4.6},
                        }
                    )
                ],
            }
        ]
    )
    estimate = parsed["cam-1"].suggestions[0].estimate
    assert estimate is not None and estimate.extra_days_low == 1.6


def test_suggestion_text_and_what_is_still_shown():
    parsed = parse_stream_health(
        [{**_camera(), "suggestions": [_suggestion(), _suggestion("h264_to_h265", estimate=None)]}]
    )["cam-1"]
    first, second = parsed.suggestions
    assert suggestion_text(first, details=False) == (
        f"{first.summary}\n~30–53% est. storage savings"
    )
    assert suggestion_text(first, details=True).endswith(f"\n→ {first.advice}")
    assert suggestion_text(second, details=False) == second.summary
    assert visible_suggestions(parsed, frozenset()) == ([first, second], 0)
    assert visible_suggestions(parsed, {"high_frame_rate:main", "gone:main"}) == ([second], 1)
    assert visible_suggestions(None, set()) == ([], 0)
