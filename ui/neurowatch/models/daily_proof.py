"""The daily recording proof and the "Test my system" check
(``recording.proof.*``).

The recorder compares each camera's recording schedule with the recordings
it kept, and says per camera whether a day was recorded fully, with gaps, or
not at all; with the oldest footage, the drive, alert delivery, camera clocks
and whether the latest recording opens. This module reads its answers.

No Qt: the Settings tab and the dialog use it, and tests read it directly.
"""

from __future__ import annotations

import re
from dataclasses import dataclass, field
from typing import Any

DEFAULT_SEND_TIME = "08:00"
WINDOW_YESTERDAY = "yesterday"
WINDOW_LAST_24H = "last_24h"
#: The choices of the dialog's period box: (window, label).
WINDOWS: tuple[tuple[str, str], ...] = (
    (WINDOW_LAST_24H, "Last 24 hours"),
    (WINDOW_YESTERDAY, "Yesterday"),
)
_TIME = re.compile(r"^([01]\d|2[0-3]):([0-5]\d)$")


def _dict(raw: object) -> dict[str, Any]:
    return raw if isinstance(raw, dict) else {}


def _text(raw: object, default: str = "") -> str:
    return raw if isinstance(raw, str) else default


def _int(raw: object) -> int | None:
    # bool is an int in Python; a flag is never a number here.
    if isinstance(raw, bool):
        return None
    if isinstance(raw, int):
        return raw
    if isinstance(raw, float) and raw.is_integer():
        return int(raw)
    return None


def _float(raw: object, default: float = 0.0) -> float:
    if isinstance(raw, bool):
        return default
    return float(raw) if isinstance(raw, int | float) else default


def time_problem(text: str) -> str | None:
    """Why ``text`` is not a send time, or ``None`` for a valid 24-hour HH:MM."""
    if _TIME.match(text.strip()):
        return None
    return "Enter the send time as HH:MM, from 00:00 to 23:59."


# -- settings ---------------------------------------------------------------


@dataclass
class DailyProofSettings:
    enabled: bool = False
    send_time: str = DEFAULT_SEND_TIME
    include_clock_check: bool = True
    #: The alert channels the digest goes to; empty means every enabled one.
    channel_ids: list[str] = field(default_factory=list)

    @classmethod
    def from_json(cls, raw: object) -> DailyProofSettings:
        data = _dict(raw)
        ids = data.get("channel_ids")
        return cls(
            enabled=bool(data.get("enabled", False)),
            send_time=_text(data.get("send_time"), DEFAULT_SEND_TIME) or DEFAULT_SEND_TIME,
            include_clock_check=bool(data.get("include_clock_check", True)),
            channel_ids=[i for i in ids if isinstance(i, str)] if isinstance(ids, list) else [],
        )

    def to_json(self) -> dict[str, Any]:
        return {
            "enabled": self.enabled,
            "send_time": self.send_time.strip(),
            "include_clock_check": self.include_clock_check,
            "channel_ids": list(self.channel_ids),
        }

    def problem(self) -> str | None:
        """What is wrong before saving, in words; ``None`` when it can be saved."""
        return time_problem(self.send_time)


@dataclass(frozen=True)
class ProofChannel:
    """An alert channel the digest can go to (no secrets)."""

    id: str
    name: str
    kind: str
    enabled: bool

    @classmethod
    def from_json(cls, raw: object) -> ProofChannel | None:
        data = _dict(raw)
        channel_id = _text(data.get("id"))
        if not channel_id:
            return None
        return cls(
            id=channel_id,
            name=_text(data.get("name")) or channel_id,
            kind=_text(data.get("kind")),
            enabled=bool(data.get("enabled", True)),
        )

    @property
    def label(self) -> str:
        kind = _CHANNEL_KINDS.get(self.kind, self.kind)
        text = f"{self.name} ({kind})" if kind else self.name
        return text if self.enabled else f"{text}, turned off"


_CHANNEL_KINDS = {
    "desktop": "desktop",
    "webhook": "webhook",
    "ntfy": "ntfy",
    "telegram": "Telegram",
}


@dataclass
class DailyProofConfigReply:
    """``recording.proof.config.get`` and ``config.set``."""

    settings: DailyProofSettings
    channels: list[ProofChannel]
    #: The recorder's time zone, as "Asia/Tokyo (JST)" or "UTC+05:30".
    timezone: str
    last_digest: DigestOutcome | None

    @classmethod
    def from_json(cls, raw: object) -> DailyProofConfigReply:
        data = _dict(raw)
        channels = [
            channel
            for channel in (ProofChannel.from_json(c) for c in data.get("channels") or [])
            if channel is not None
        ]
        return cls(
            settings=DailyProofSettings.from_json(data.get("config")),
            channels=channels,
            timezone=zone_text(data.get("timezone")),
            last_digest=DigestOutcome.from_json(data.get("last_digest")),
        )


def zone_text(raw: object) -> str:
    """The recorder's zone from ``local_time::effective`` as words."""
    data = _dict(raw)
    name = _text(data.get("name"))
    abbreviation = _text(data.get("abbreviation"))
    minutes = _int(data.get("utc_offset_minutes"))
    offset = ""
    if minutes is not None:
        sign = "+" if minutes >= 0 else "-"
        hours, rest = divmod(abs(minutes), 60)
        offset = f"UTC{sign}{hours:02d}:{rest:02d}"
    if name and abbreviation and abbreviation != name:
        return f"{name} ({abbreviation})"
    return name or offset or "the recorder's time zone"


# -- the report -------------------------------------------------------------


@dataclass(frozen=True)
class Gap:
    start_ms: int
    end_ms: int
    duration_secs: int
    label: str

    @classmethod
    def from_json(cls, raw: object) -> Gap | None:
        data = _dict(raw)
        start, end = _int(data.get("start_ts")), _int(data.get("end_ts"))
        if start is None or end is None:
            return None
        return cls(
            start_ms=start,
            end_ms=end,
            duration_secs=_int(data.get("duration_secs")) or max(0, (end - start) // 1000),
            label=_text(data.get("label")),
        )


@dataclass(frozen=True)
class ClockCheck:
    offset_secs: int | None
    note: str
    drifting: bool

    @classmethod
    def from_json(cls, raw: object) -> ClockCheck | None:
        if not isinstance(raw, dict):
            return None
        return cls(
            offset_secs=_int(raw.get("offset_secs")),
            note=_text(raw.get("note")),
            drifting=bool(raw.get("drifting", False)),
        )

    @property
    def text(self) -> str:
        if self.offset_secs is None:
            return self.note or "Not checked"
        return offset_text(self.offset_secs)


@dataclass(frozen=True)
class PlaybackCheck:
    status: str
    path: str
    start_ms: int | None
    end_ms: int | None
    size_bytes: int | None

    @classmethod
    def from_json(cls, raw: object) -> PlaybackCheck | None:
        if not isinstance(raw, dict):
            return None
        return cls(
            status=_text(raw.get("status")),
            path=_text(raw.get("path")),
            start_ms=_int(raw.get("start_ts")),
            end_ms=_int(raw.get("end_ts")),
            size_bytes=_int(raw.get("size_bytes")),
        )

    @property
    def ok(self) -> bool:
        return self.status == "verified"

    @property
    def text(self) -> str:
        return _PLAYBACK_TEXT.get(self.status, self.status or "Not checked")


_PLAYBACK_TEXT = {
    "verified": "Opens",
    "unreadable": "Does not open",
    "missing": "File missing",
    "empty": "File empty",
    "no_recent_file": "No recent file",
    "timed_out": "Drive too slow",
}

_SCHEDULE_TEXT = {
    "continuous": "Always",
    "scheduled": "On a schedule",
    "event_only": "Events only",
    "off": "Off",
}


@dataclass(frozen=True)
class CameraProof:
    id: str
    name: str
    schedule: str
    verdict: str
    scheduled_secs: int
    recorded_secs: int
    coverage_pct: float
    gaps: tuple[Gap, ...]
    note: str
    clock: ClockCheck | None
    playback: PlaybackCheck | None

    @classmethod
    def from_json(cls, raw: object) -> CameraProof | None:
        data = _dict(raw)
        camera_id = _text(data.get("id"))
        if not camera_id:
            return None
        gaps = tuple(g for g in (Gap.from_json(g) for g in data.get("gaps") or []) if g)
        return cls(
            id=camera_id,
            name=_text(data.get("name")) or camera_id,
            schedule=_text(data.get("schedule")),
            verdict=_text(data.get("verdict")),
            scheduled_secs=_int(data.get("scheduled_secs")) or 0,
            recorded_secs=_int(data.get("recorded_secs")) or 0,
            coverage_pct=_float(data.get("coverage_pct")),
            gaps=gaps,
            note=_text(data.get("note")),
            clock=ClockCheck.from_json(data.get("clock")),
            playback=PlaybackCheck.from_json(data.get("playback")),
        )

    @property
    def schedule_text(self) -> str:
        return _SCHEDULE_TEXT.get(self.schedule, self.schedule)

    @property
    def tone(self) -> str:
        """``success``, ``warning``, ``error`` or ``muted`` (theme tones)."""
        if self.verdict == "no_footage":
            return "error"
        if self.verdict == "gaps":
            return "warning"
        if self.verdict == "full":
            return "success"
        return "muted"

    @property
    def status_text(self) -> str:
        if self.verdict == "full":
            return f"Recorded fully ({self.coverage_pct:.0f}%)"
        if self.verdict == "gaps":
            return f"{gap_list(self.gaps)} ({self.coverage_pct:.1f}% recorded)"
        if self.verdict == "no_footage":
            return "No footage"
        if self.verdict == "event_only":
            return "Records events only"
        if self.verdict == "not_scheduled":
            return self.note or "Not scheduled to record"
        return self.verdict

    def preview_moment(self) -> int | None:
        """Where a Preview opens in Playback: the latest recording checked,
        else the start of the first gap (what came just before it), else none."""
        if self.playback is not None and self.playback.start_ms is not None:
            return self.playback.start_ms
        if self.gaps:
            return max(0, self.gaps[0].start_ms - 30_000)
        return None


@dataclass(frozen=True)
class DriveProof:
    path: str
    state: str
    free_bytes: int | None
    total_bytes: int | None
    reason: str

    @classmethod
    def from_json(cls, raw: object) -> DriveProof:
        data = _dict(raw)
        return cls(
            path=_text(data.get("path")),
            state=_text(data.get("state"), "unknown"),
            free_bytes=_int(data.get("free_bytes")),
            total_bytes=_int(data.get("total_bytes")),
            reason=_text(data.get("reason")),
        )


@dataclass(frozen=True)
class StorageProof:
    state: str
    drives: tuple[DriveProof, ...]
    free_bytes: int | None
    total_bytes: int | None
    error_events_24h: int | None

    @classmethod
    def from_json(cls, raw: object) -> StorageProof:
        data = _dict(raw)
        return cls(
            state=_text(data.get("state"), "unknown"),
            drives=tuple(DriveProof.from_json(d) for d in data.get("drives") or []),
            free_bytes=_int(data.get("free_bytes")),
            total_bytes=_int(data.get("total_bytes")),
            error_events_24h=_int(data.get("error_events_24h")),
        )

    @property
    def tone(self) -> str:
        if self.state == "missing":
            return "error"
        if self.state == "low" or (self.error_events_24h or 0) > 0:
            return "warning"
        if self.state == "ok":
            return "success"
        return "muted"

    @property
    def text(self) -> str:
        errors = self.error_events_24h or 0
        error_text = f"; {plural(errors, 'storage error')} in the last 24 hours" if errors else ""
        if self.state == "missing":
            reasons = [d.reason for d in self.drives if d.state == "missing" and d.reason]
            reason = reasons[0] if reasons else "a recording drive cannot be reached"
            return f"Missing: {reason}{error_text}"
        free = f"{bytes_text(self.free_bytes)} free" if self.free_bytes is not None else ""
        if self.total_bytes:
            free += f" of {bytes_text(self.total_bytes)}"
        if self.state == "low":
            return f"Almost full: {free}{error_text}"
        if self.state == "ok":
            return f"OK, {free}{error_text}" if free else f"OK{error_text}"
        return f"Not known{error_text}"


@dataclass(frozen=True)
class AlertDeliveryProof:
    state: str
    channels: int
    recent_ok: int
    recent_failed: int
    last_error: str

    @classmethod
    def from_json(cls, raw: object) -> AlertDeliveryProof:
        data = _dict(raw)
        return cls(
            state=_text(data.get("state"), "no_channels"),
            channels=_int(data.get("channels")) or 0,
            recent_ok=_int(data.get("recent_ok")) or 0,
            recent_failed=_int(data.get("recent_failed")) or 0,
            last_error=_text(data.get("last_error")),
        )

    @property
    def tone(self) -> str:
        return {"healthy": "success", "failing": "warning"}.get(self.state, "muted")

    @property
    def text(self) -> str:
        if self.state == "no_channels":
            return "No alert channels are set up"
        if self.state == "failing":
            text = f"{plural(self.recent_failed, 'recent failure')}"
            return f"{text}: {self.last_error}" if self.last_error else text
        if self.state == "quiet":
            return f"{plural(self.channels, 'channel')}; nothing sent in the last 24 hours"
        return f"{plural(self.channels, 'channel')}; {plural(self.recent_ok, 'alert')} delivered"


@dataclass(frozen=True)
class ProofReport:
    generated_at_ms: int
    window: str
    window_start_ms: int
    window_end_ms: int
    window_label: str
    cameras: tuple[CameraProof, ...]
    oldest_footage_ms: int | None
    oldest_footage_days: int | None
    storage: StorageProof
    alerts: AlertDeliveryProof
    clocks_checked: bool
    playback_checked: bool
    summary: str
    level: str

    @classmethod
    def from_json(cls, raw: object) -> ProofReport | None:
        if not isinstance(raw, dict):
            return None
        cameras = tuple(
            c for c in (CameraProof.from_json(c) for c in raw.get("cameras") or []) if c
        )
        level = _text(raw.get("level"), "ok")
        return cls(
            generated_at_ms=_int(raw.get("generated_at_ms")) or 0,
            window=_text(raw.get("window"), WINDOW_LAST_24H),
            window_start_ms=_int(raw.get("window_start_ms")) or 0,
            window_end_ms=_int(raw.get("window_end_ms")) or 0,
            window_label=_text(raw.get("window_label")),
            cameras=cameras,
            oldest_footage_ms=_int(raw.get("oldest_footage_ts")),
            oldest_footage_days=_int(raw.get("oldest_footage_days")),
            storage=StorageProof.from_json(raw.get("storage")),
            alerts=AlertDeliveryProof.from_json(raw.get("alerts")),
            clocks_checked=bool(raw.get("clocks_checked", False)),
            playback_checked=bool(raw.get("playback_checked", False)),
            summary=_text(raw.get("summary")),
            level=level if level in ("ok", "warning", "error") else "warning",
        )

    @property
    def tone(self) -> str:
        """The banner's tone: green, amber or red."""
        return {"ok": "success", "warning": "warning", "error": "error"}[self.level]

    @property
    def headline(self) -> str:
        if self.level == "ok":
            return "Everything checks out"
        if self.level == "error":
            return "Something needs attention now"
        return "Mostly fine, with a few things to look at"

    @property
    def oldest_footage_text(self) -> str:
        days = self.oldest_footage_days
        if days is None:
            return "No recordings yet"
        if days < 1:
            return "Less than a day"
        return plural(days, "day")


# -- the job ----------------------------------------------------------------


@dataclass(frozen=True)
class Delivery:
    channel_name: str
    ok: bool
    error: str

    @classmethod
    def from_json(cls, raw: object) -> Delivery:
        data = _dict(raw)
        return cls(
            channel_name=_text(data.get("channel_name")) or _text(data.get("channel_id")),
            ok=bool(data.get("ok", False)),
            error=_text(data.get("error")),
        )


@dataclass(frozen=True)
class DigestOutcome:
    sent_at_ms: int
    title: str
    summary: str
    test: bool
    deliveries: tuple[Delivery, ...]

    @classmethod
    def from_json(cls, raw: object) -> DigestOutcome | None:
        if not isinstance(raw, dict):
            return None
        return cls(
            sent_at_ms=_int(raw.get("sent_at_ms")) or 0,
            title=_text(raw.get("title")),
            summary=_text(raw.get("summary")),
            test=bool(raw.get("test", False)),
            deliveries=tuple(Delivery.from_json(d) for d in raw.get("deliveries") or []),
        )

    @property
    def ok(self) -> bool:
        return bool(self.deliveries) and all(d.ok for d in self.deliveries)

    @property
    def text(self) -> str:
        if not self.deliveries:
            return "The digest had nowhere to go: add an alert channel."
        failed = [d for d in self.deliveries if not d.ok]
        if not failed:
            names = ", ".join(d.channel_name for d in self.deliveries)
            return f"Digest sent to {names}."
        first = failed[0]
        reason = f": {first.error}" if first.error else ""
        return f"Not delivered to {first.channel_name}{reason}."


@dataclass(frozen=True)
class ProofJob:
    id: int
    state: str
    stage: str
    progress: float
    window: str
    error: str
    report: ProofReport | None
    digest: DigestOutcome | None

    @classmethod
    def from_json(cls, raw: object) -> ProofJob | None:
        if not isinstance(raw, dict):
            return None
        job_id = _int(raw.get("id"))
        if job_id is None:
            return None
        return cls(
            id=job_id,
            state=_text(raw.get("state"), "running"),
            stage=_text(raw.get("stage")),
            progress=min(1.0, max(0.0, _float(raw.get("progress")))),
            window=_text(raw.get("window"), WINDOW_LAST_24H),
            error=_text(raw.get("error")),
            report=ProofReport.from_json(raw.get("report")),
            digest=DigestOutcome.from_json(raw.get("digest")),
        )

    @property
    def running(self) -> bool:
        return self.state == "running"


# -- words ------------------------------------------------------------------


def plural(count: int, noun: str) -> str:
    return f"{count} {noun}" if count == 1 else f"{count} {noun}s"


def bytes_text(size: int | None) -> str:
    if size is None:
        return "?"
    gib = size / (1024**3)
    if gib >= 1000:
        return f"{gib / 1024:.1f} TB"
    if gib >= 10:
        return f"{gib:.0f} GB"
    if gib >= 1:
        return f"{gib:.1f} GB"
    return f"{size / (1024**2):.0f} MB"


def offset_text(secs: int) -> str:
    """A camera clock's offset: "+3m 12s", "-45s", "+1h 2m", "+0s"."""
    sign = "-" if secs < 0 else "+"
    left = abs(secs)
    hours, left = divmod(left, 3600)
    minutes, seconds = divmod(left, 60)
    if hours:
        return f"{sign}{hours}h {minutes}m"
    if minutes:
        return f"{sign}{minutes}m {seconds}s"
    return f"{sign}{seconds}s"


def gap_list(gaps: tuple[Gap, ...] | list[Gap], limit: int = 3) -> str:
    """ "2 gaps: 03:11–03:40, 14:02–14:09"; past ``limit``, "+N more"."""
    if not gaps:
        return "No gaps"
    shown = ", ".join(g.label for g in list(gaps)[:limit])
    more = len(gaps) - limit
    tail = f", +{more} more" if more > 0 else ""
    return f"{plural(len(gaps), 'gap')}: {shown}{tail}"
