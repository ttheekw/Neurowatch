"""Camera picture health as the recorder reports it (``picture_health.status``):
plain data read tolerantly from a reply, its before / after pictures checked,
and the words the panel shows. No Qt."""

from __future__ import annotations

import base64
import binascii
from dataclasses import dataclass, field

#: Largest picture accepted from a reply (the recorder sends at most this).
MAX_JPEG_BYTES = 128 * 1024

STATUSES = ("ok", "warning", "no_reference", "disabled", "checking", "unavailable")

#: What each status reads as.
STATUS_TEXT: dict[str, str] = {
    "ok": "The picture looks as expected",
    "warning": "Warning",
    "no_reference": "No reference picture yet",
    "disabled": "Picture checks are off for this camera",
    "checking": "Checking…",
    "unavailable": "Waiting for a live picture",
}

#: The status label's tone for each status (``theme.STATUS_TONES``).
STATUS_TONE: dict[str, str] = {
    "ok": "success",
    "warning": "warning",
    "no_reference": "muted",
    "disabled": "muted",
    "checking": "info",
    "unavailable": "muted",
}

SENSITIVITIES = ("low", "normal", "high")
MIN_INTERVAL = 5
MAX_INTERVAL = 240

ZONES_CALLOUT = "Zones & privacy masks may no longer line up"
HINT_TITLE = "Possible spider web or IR glare near the lens"
NOT_AVAILABLE = "Picture health is not available."


@dataclass(frozen=True)
class Finding:
    kind: str
    title: str
    detail: str
    since_ms: int | None = None
    event_id: int | None = None


@dataclass(frozen=True)
class Hint:
    kind: str
    text: str
    since_ms: int | None = None
    motion_last_hour: int = 0


@dataclass(frozen=True)
class CameraPictureHealth:
    status: str = "no_reference"
    enabled: bool = True
    reason: str = ""
    findings: tuple[Finding, ...] = ()
    hint: Hint | None = None
    last_checked_ms: int | None = None
    reference_captured_ms: int | None = None
    zones_may_not_line_up: bool = False
    reference_jpeg: bytes | None = field(default=None, repr=False)
    current_jpeg: bytes | None = field(default=None, repr=False)


@dataclass(frozen=True)
class PictureCheckSettings:
    enabled: bool = True
    interval_minutes: int = 20
    sensitivity: str = "normal"
    auto_reference: bool = True
    disabled_cameras: tuple[str, ...] = ()


def _text(value: object, limit: int = 2000) -> str:
    return value[:limit] if isinstance(value, str) else ""


def _int(value: object) -> int | None:
    if isinstance(value, bool) or not isinstance(value, int):
        return None
    return value


def decode_jpeg_b64(value: object) -> bytes | None:
    """The JPEG a reply sends in base64, or None when it is missing, not
    strict base64, too large or no JPEG."""
    if not isinstance(value, str) or not value:
        return None
    if len(value) > 4 * ((MAX_JPEG_BYTES + 2) // 3):
        return None
    try:
        data = base64.b64decode(value, validate=True)
    except (binascii.Error, ValueError):
        return None
    if not 4 <= len(data) <= MAX_JPEG_BYTES or not data.startswith(b"\xff\xd8"):
        return None
    return data


def _finding(obj: object) -> Finding | None:
    if not isinstance(obj, dict):
        return None
    kind = _text(obj.get("kind"), 64)
    title = _text(obj.get("title"), 200)
    if not kind or not title:
        return None
    return Finding(
        kind=kind,
        title=title,
        detail=_text(obj.get("detail")),
        since_ms=_int(obj.get("since_ms")),
        event_id=_int(obj.get("event_id")),
    )


def _hint(obj: object) -> Hint | None:
    if not isinstance(obj, dict):
        return None
    text = _text(obj.get("text"))
    if not text:
        return None
    return Hint(
        kind=_text(obj.get("kind"), 64),
        text=text,
        since_ms=_int(obj.get("since_ms")),
        motion_last_hour=max(0, _int(obj.get("motion_last_hour")) or 0),
    )


def from_reply(obj: object) -> CameraPictureHealth | None:
    """One camera's entry of a ``picture_health.status`` reply, or None when
    it is not one. Unknown or broken fields fall back to their defaults."""
    if not isinstance(obj, dict):
        return None
    status = obj.get("status")
    if status not in STATUSES:
        return None
    raw_findings = obj.get("findings")
    findings: tuple[Finding, ...] = ()
    if isinstance(raw_findings, list):
        parsed = (_finding(item) for item in raw_findings[:16])
        findings = tuple(f for f in parsed if f is not None)
    enabled = obj.get("enabled")
    return CameraPictureHealth(
        status=str(status),
        enabled=enabled if isinstance(enabled, bool) else True,
        reason=_text(obj.get("reason"), 500),
        findings=findings,
        hint=_hint(obj.get("hint")),
        last_checked_ms=_int(obj.get("last_checked_ms")),
        reference_captured_ms=_int(obj.get("reference_captured_ms")),
        zones_may_not_line_up=obj.get("zones_may_not_line_up") is True,
        reference_jpeg=decode_jpeg_b64(obj.get("reference_jpeg")),
        current_jpeg=decode_jpeg_b64(obj.get("current_jpeg")),
    )


def camera_from_status(reply: object, camera_id: str) -> CameraPictureHealth | None:
    """Camera ``camera_id``'s picture health in a whole status reply."""
    if not isinstance(reply, dict):
        return None
    cameras = reply.get("cameras")
    if not isinstance(cameras, dict):
        return None
    return from_reply(cameras.get(camera_id))


def settings_from_reply(reply: object) -> PictureCheckSettings | None:
    """The settings in a ``picture_health.status`` or ``.configure`` reply."""
    if not isinstance(reply, dict):
        return None
    obj = reply.get("settings")
    if not isinstance(obj, dict):
        return None
    defaults = PictureCheckSettings()
    enabled = obj.get("enabled")
    auto = obj.get("auto_reference")
    interval = _int(obj.get("interval_minutes"))
    sensitivity = obj.get("sensitivity")
    disabled = obj.get("disabled_cameras")
    return PictureCheckSettings(
        enabled=enabled if isinstance(enabled, bool) else defaults.enabled,
        interval_minutes=(
            max(MIN_INTERVAL, min(MAX_INTERVAL, interval))
            if interval is not None
            else defaults.interval_minutes
        ),
        sensitivity=sensitivity if sensitivity in SENSITIVITIES else defaults.sensitivity,
        auto_reference=auto if isinstance(auto, bool) else defaults.auto_reference,
        disabled_cameras=tuple(c for c in disabled if isinstance(c, str))
        if isinstance(disabled, list)
        else (),
    )


def headline(health: CameraPictureHealth) -> str:
    """The status line: "Warning — camera may have been moved"."""
    text = STATUS_TEXT.get(health.status, STATUS_TEXT["no_reference"])
    if health.status == "warning" and health.findings:
        title = health.findings[0].title
        return f"{text} — {title[:1].lower()}{title[1:]}"
    return text
