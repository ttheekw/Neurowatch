"""Each camera's stream health check, for Diagnostics (no Qt).

The backend works it out (``stats.get_performance`` → ``stream_health``) from
what its camera connections already measured: keyframe interval, frame rate
and bitrate per GOP, timestamp jumps, reconnects and skipped frames. This
module only reads it. Anything missing or malformed is left out, and parsing
never raises: an older backend, or a payload this version does not know,
shows no health check instead of breaking the page.

Optimization suggestions (``suggestions``) are a tier of their own: settings
that would save storage, bandwidth or CPU on a camera that works. They never
change the verdict, and their savings are rough estimates, said as such.
"""

from __future__ import annotations

import math
import unicodedata
from collections.abc import Collection
from dataclasses import dataclass

from neurowatch.utils.network import format_bitrate

STATUS_LABELS = {
    "healthy": "Healthy",
    "advisory": "Tuning advised",
    "warning": "Issues found",
    "unknown": "Waiting for data",
}
SEVERITIES = ("info", "advisory", "warning")
#: Longest text kept from the payload (characters).
TEXT_LIMIT = 240
#: Most findings and streams kept per camera (the backend sends far fewer).
_MAX_FINDINGS = 32
_MAX_STREAMS = 16
_MAX_SUGGESTIONS = 16
#: What a suggestion's estimate is a share of.
SAVES = ("storage", "bandwidth")
#: Findings shown without Details, before "+N more".
INLINE_FINDINGS = 3
#: Per-GOP frame rate this steady (coefficient of variation) reads "steady".
_STEADY_FPS_CV = 0.2
_CONNECTED = ("streaming", "idle")


@dataclass(frozen=True)
class HealthFinding:
    code: str
    severity: str
    stream: str
    summary: str
    advice: str


@dataclass(frozen=True)
class SavingsEstimate:
    """A rough estimate of what a suggestion would save; never a measurement."""

    #: ``storage`` (the main stream's recordings) or ``bandwidth``.
    of: str
    low_pct: int
    high_pct: int
    #: Days of recordings the camera's size limit would keep on top; only
    #: when the backend could work them out (else ``None``, never guessed).
    extra_days_low: float | None = None
    extra_days_high: float | None = None


@dataclass(frozen=True)
class HealthSuggestion:
    code: str
    stream: str
    summary: str
    advice: str
    estimate: SavingsEstimate | None = None

    @property
    def key(self) -> str:
        """What a dismissal remembers: the suggestion and its stream, not its
        numbers, so a camera kept at 30 fps on purpose is not asked again at
        29 fps."""
        return f"{self.code}:{self.stream}"


@dataclass(frozen=True)
class Spread:
    latest: float
    average: float
    min: float
    max: float


@dataclass(frozen=True)
class StreamHealthMetrics:
    stream: str
    state: str
    codec: str | None = None
    profile: str | None = None
    width: int | None = None
    height: int | None = None
    audio_codec: str | None = None
    keyframe_interval_s: Spread | None = None
    fps: Spread | None = None
    fps_cv: float | None = None
    video_bps: Spread | None = None
    timestamp_jumps: int = 0
    disconnects: int = 0
    queue_drops: int = 0
    recent_drops: int = 0
    gop_samples: int = 0
    observed_s: float = 0.0


@dataclass(frozen=True)
class CameraStreamHealth:
    status: str
    findings: tuple[HealthFinding, ...] = ()
    streams: tuple[StreamHealthMetrics, ...] = ()
    #: The recorder encodes this camera's video itself (privacy masks, USB).
    reencoded: bool = False
    #: Optimization suggestions: apart from the findings, never the verdict.
    suggestions: tuple[HealthSuggestion, ...] = ()

    @property
    def label(self) -> str:
        return STATUS_LABELS.get(self.status, STATUS_LABELS["unknown"])


def _text(value: object) -> str:
    """``value`` if it is a string, without control or format characters
    (so nothing can reorder or hide text), cut to ``TEXT_LIMIT``."""
    if not isinstance(value, str):
        return ""
    kept = (c for c in value if unicodedata.category(c) not in ("Cc", "Cf"))
    return "".join(kept)[:TEXT_LIMIT].strip()


def _optional_text(value: object) -> str | None:
    return _text(value) or None


def _number(value: object) -> float | None:
    """A finite ``int`` or ``float`` (never a ``bool``)."""
    if isinstance(value, bool) or not isinstance(value, (int, float)):
        return None
    number = float(value)
    return number if math.isfinite(number) else None


def _count(value: object) -> int:
    number = _number(value)
    return int(number) if number is not None and number >= 0 else 0


def _size(value: object) -> int | None:
    number = _number(value)
    return int(number) if number is not None and number > 0 else None


def _spread(value: object) -> Spread | None:
    if not isinstance(value, dict):
        return None
    parts = [_number(value.get(key)) for key in ("latest", "average", "min", "max")]
    if any(part is None for part in parts):
        return None
    latest, average, low, high = (float(part or 0.0) for part in parts)
    return Spread(latest, average, low, high)


def _finding(value: object) -> HealthFinding | None:
    if not isinstance(value, dict):
        return None
    severity = value.get("severity")
    summary = _text(value.get("summary"))
    if severity not in SEVERITIES or not summary:
        return None
    return HealthFinding(
        code=_text(value.get("code")),
        severity=str(severity),
        stream=_text(value.get("stream")),
        summary=summary,
        advice=_text(value.get("advice")),
    )


def _days(value: object) -> tuple[float, float] | None:
    if not isinstance(value, dict):
        return None
    low, high = _number(value.get("low")), _number(value.get("high"))
    if low is None or high is None or not 0 <= low <= high:
        return None
    return low, high


def _estimate(value: object) -> SavingsEstimate | None:
    if not isinstance(value, dict) or value.get("of") not in SAVES:
        return None
    low, high = _number(value.get("low_pct")), _number(value.get("high_pct"))
    if low is None or high is None or not 0 <= low <= high <= 100 or high < 1:
        return None
    days = _days(value.get("extra_days"))
    return SavingsEstimate(
        of=str(value["of"]),
        low_pct=round(low),
        high_pct=round(high),
        extra_days_low=days[0] if days else None,
        extra_days_high=days[1] if days else None,
    )


def _suggestion(value: object) -> HealthSuggestion | None:
    if not isinstance(value, dict):
        return None
    code = _text(value.get("code"))
    summary = _text(value.get("summary"))
    if not code or not summary:
        return None
    return HealthSuggestion(
        code=code,
        stream=_text(value.get("stream")),
        summary=summary,
        advice=_text(value.get("advice")),
        estimate=_estimate(value.get("estimate")),
    )


def _stream(value: object) -> StreamHealthMetrics | None:
    if not isinstance(value, dict):
        return None
    name = _text(value.get("stream"))
    if not name:
        return None
    return StreamHealthMetrics(
        stream=name,
        state=_text(value.get("state")) or "unknown",
        codec=_optional_text(value.get("codec")),
        profile=_optional_text(value.get("profile")),
        width=_size(value.get("width")),
        height=_size(value.get("height")),
        audio_codec=_optional_text(value.get("audio_codec")),
        keyframe_interval_s=_spread(value.get("keyframe_interval_s")),
        fps=_spread(value.get("fps")),
        fps_cv=_number(value.get("fps_cv")),
        video_bps=_spread(value.get("video_bps")),
        timestamp_jumps=_count(value.get("timestamp_jumps")),
        disconnects=_count(value.get("disconnects")),
        queue_drops=_count(value.get("queue_drops")),
        recent_drops=_count(value.get("recent_drops")),
        gop_samples=_count(value.get("gop_samples")),
        observed_s=_number(value.get("observed_s")) or 0.0,
    )


def _camera(entry: dict[object, object]) -> CameraStreamHealth:
    status = entry.get("status")
    findings = entry.get("findings")
    streams = entry.get("streams")
    parsed_findings = [_finding(item) for item in findings] if isinstance(findings, list) else []
    parsed_streams = [_stream(item) for item in streams] if isinstance(streams, list) else []
    return CameraStreamHealth(
        status=str(status) if status in STATUS_LABELS else "unknown",
        findings=tuple(f for f in parsed_findings if f is not None)[:_MAX_FINDINGS],
        streams=tuple(s for s in parsed_streams if s is not None)[:_MAX_STREAMS],
        reencoded=entry.get("reencoded") is True,
        suggestions=_suggestions(entry.get("suggestions")),
    )


def _suggestions(value: object) -> tuple[HealthSuggestion, ...]:
    """Older backends send none; anything malformed is left out, alone."""
    try:
        if not isinstance(value, list):
            return ()
        parsed = (_suggestion(item) for item in value[: _MAX_SUGGESTIONS * 4])
        kept: dict[str, HealthSuggestion] = {}
        for suggestion in parsed:
            if suggestion is not None and suggestion.key not in kept:
                kept[suggestion.key] = suggestion
        return tuple(kept.values())[:_MAX_SUGGESTIONS]
    except Exception:
        return ()


def parse_stream_health(payload: object) -> dict[str, CameraStreamHealth]:
    """Each camera's health check by camera id; ``{}`` for anything else.

    Entries that are not objects or have no ``camera_id`` are skipped, an
    unknown status reads as ``unknown`` and a finding of unknown severity is
    left out. Never raises."""
    try:
        if not isinstance(payload, list):
            return {}
        parsed: dict[str, CameraStreamHealth] = {}
        for entry in payload:
            if not isinstance(entry, dict):
                continue
            camera_id = _text(entry.get("camera_id"))
            if camera_id:
                parsed[camera_id] = _camera(entry)
        return parsed
    except Exception:
        return {}


def _shown_stream(health: CameraStreamHealth) -> StreamHealthMetrics | None:
    """The main stream if it was measured, else the first connected stream
    that was, else the main stream."""
    main = next((s for s in health.streams if s.stream in ("main", "main+sub")), None)
    if main is not None and main.gop_samples > 0:
        return main
    measured = next(
        (s for s in health.streams if s.state in _CONNECTED and s.gop_samples > 0), None
    )
    return measured or main or next(iter(health.streams), None)


def _audio(codec: str) -> str:
    return {"none": "No audio", "other": "Audio: other format"}.get(codec, f"Audio {codec}")


def metrics_line(health: CameraStreamHealth | None) -> str:
    """One line of the key measurements, e.g. "Keyframe 2.0 s · 25.0 fps
    (steady) · 4.1 Mbps · Audio AAC · 0 reconnects"; missing parts are left
    out, and nothing at all is ``""``."""
    if health is None:
        return ""
    stream = _shown_stream(health)
    if stream is None:
        return ""
    parts: list[str] = []
    if stream.keyframe_interval_s is not None:
        parts.append(f"Keyframe {stream.keyframe_interval_s.average:.1f} s")
    if stream.fps is not None:
        fps = f"{stream.fps.average:.1f} fps"
        if stream.fps_cv is not None:
            fps += " (steady)" if stream.fps_cv < _STEADY_FPS_CV else " (unsteady)"
        parts.append(fps)
    if stream.video_bps is not None:
        parts.append(format_bitrate(stream.video_bps.average))
    if stream.audio_codec:
        parts.append(_audio(stream.audio_codec))
    if parts or stream.state in _CONNECTED or stream.disconnects:
        count = stream.disconnects
        parts.append(f"{count} reconnect{'' if count == 1 else 's'}")
    line = " · ".join(parts)
    if line and stream.stream not in ("main", "main+sub"):
        name = "Substream" if stream.stream == "sub" else stream.stream.replace("other_", "Stream ")
        line = f"{name}: {line}"
    return line


def finding_lines(health: CameraStreamHealth | None, details: bool) -> list[str]:
    """What to show of the findings, in the backend's order.

    Without ``details``: the advisory and warning summaries, at most
    ``INLINE_FINDINGS`` and then "+N more". With ``details``: every finding,
    information notes too, each with its advice."""
    if health is None:
        return []
    if details:
        return [
            f"{finding.summary} → {finding.advice}" if finding.advice else finding.summary
            for finding in health.findings
        ]
    issues = [f.summary for f in health.findings if f.severity in ("advisory", "warning")]
    shown = issues[:INLINE_FINDINGS]
    if len(issues) > INLINE_FINDINGS:
        shown.append(f"+{len(issues) - INLINE_FINDINGS} more")
    return shown


def _range(low: float, high: float, digits: int) -> str:
    low_text, high_text = f"{low:.{digits}f}", f"{high:.{digits}f}"
    return low_text if low_text == high_text else f"{low_text}–{high_text}"


def _day_digits(days: float) -> int:
    return 1 if days < 10 else 0


def estimate_text(estimate: SavingsEstimate | None) -> str:
    """The estimate in plain words, labelled as one: "~24–48% est. storage
    savings · ~+1.6–4.6 est. retention days". Retention days only when the
    backend sent them; ``""`` without an estimate."""
    if estimate is None:
        return ""
    text = f"~{_range(estimate.low_pct, estimate.high_pct, 0)}% est. {estimate.of} savings"
    low, high = estimate.extra_days_low, estimate.extra_days_high
    if low is not None and high is not None and high > 0:
        days = _range(low, high, _day_digits(high))
        if days not in ("0", "0.0"):
            text += f" · ~+{days} est. retention days"
    return text


def suggestion_text(suggestion: HealthSuggestion, details: bool) -> str:
    """The summary, its estimate on the next line, and with ``details`` what
    to change."""
    lines = [suggestion.summary]
    estimate = estimate_text(suggestion.estimate)
    if estimate:
        lines.append(estimate)
    if details and suggestion.advice:
        lines.append(f"→ {suggestion.advice}")
    return "\n".join(lines)


def visible_suggestions(
    health: CameraStreamHealth | None, dismissed: Collection[str]
) -> tuple[list[HealthSuggestion], int]:
    """The suggestions still shown, in the backend's order, and how many of
    this check's suggestions were dismissed (dismissals of suggestions no
    longer made are not counted)."""
    if health is None:
        return [], 0
    shown = [s for s in health.suggestions if s.key not in dismissed]
    return shown, len(health.suggestions) - len(shown)
