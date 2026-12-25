"""A camera's security check (backend ``camera.security.*``).

The recorder checks each camera for a default or weak saved password, streams
without encryption, its ``rtsps://`` certificate's trust, firmware changes and
a public internet address, and says in plain words what to do. These are the
values and words the Diagnostics view shows; nothing here talks to the
recorder. A report never carries a password, username or stream address.
"""

from __future__ import annotations

from collections.abc import Iterable
from dataclasses import dataclass

from neurowatch.utils import recorder_time

#: Severities from least to most serious, as the recorder names them.
SEVERITIES = ("not_applicable", "ok", "info", "warn", "critical")

#: Severity → how it is labelled.
SEVERITY_LABELS = {
    "not_applicable": "N/A",
    "ok": "OK",
    "info": "Info",
    "warn": "Warning",
    "critical": "Critical",
}

#: Severity → colour, matching the Diagnostics view's own status colours.
SEVERITY_COLORS = {
    "not_applicable": "#7878a0",
    "ok": "#3fbf6f",
    "info": "#5aa0e0",
    "warn": "#e0a020",
    "critical": "#d0453d",
}

#: Check → its heading, when the recorder sent none.
CHECK_TITLES = {
    "default_password": "Default password",
    "transport": "Encrypted connection",
    "certificate": "Certificate",
    "firmware": "Firmware",
    "exposure": "Internet exposure",
}

UNAVAILABLE_TEXT = "Couldn't check right now. The last results are shown."
NO_CAMERAS_TEXT = "No cameras to check."


def severity_rank(severity: str) -> int:
    """Position of ``severity`` in :data:`SEVERITIES`; unknown ones rank as N/A."""
    try:
        return SEVERITIES.index(severity)
    except ValueError:
        return 0


def _severity(value: object) -> str:
    return value if isinstance(value, str) and value in SEVERITIES else "not_applicable"


def _text(value: object) -> str:
    return value.strip() if isinstance(value, str) else ""


def _int(value: object) -> int | None:
    if isinstance(value, bool) or not isinstance(value, int):
        return None
    return value


@dataclass(frozen=True)
class SecurityFinding:
    """One check's outcome."""

    check: str
    severity: str
    title: str
    summary: str
    fix_steps: tuple[str, ...] = ()

    @classmethod
    def from_json(cls, data: object) -> SecurityFinding | None:
        if not isinstance(data, dict):
            return None
        check = _text(data.get("check"))
        summary = _text(data.get("summary"))
        if not check or not summary:
            return None
        steps = data.get("fix_steps")
        fix_steps = tuple(
            step.strip() for step in (steps if isinstance(steps, list) else []) if _text(step)
        )
        return cls(
            check=check,
            severity=_severity(data.get("severity")),
            title=_text(data.get("title")) or CHECK_TITLES.get(check, check),
            summary=summary,
            fix_steps=fix_steps,
        )

    @property
    def needs_attention(self) -> bool:
        return self.severity in ("warn", "critical")


@dataclass(frozen=True)
class FirmwareInfo:
    """The firmware version a camera reported, and its last change."""

    current: str | None = None
    previous: str | None = None
    changed_at_ms: int | None = None
    seen_at_ms: int | None = None

    @classmethod
    def from_json(cls, data: object) -> FirmwareInfo:
        if not isinstance(data, dict):
            return cls()
        return cls(
            current=_text(data.get("current")) or None,
            previous=_text(data.get("previous")) or None,
            changed_at_ms=_int(data.get("changed_at_ms")),
            seen_at_ms=_int(data.get("seen_at_ms")),
        )

    def text(self) -> str:
        """``Firmware V5.5``, with its change when one was seen."""
        if not self.current:
            return "Firmware: not known yet"
        if not self.previous:
            return f"Firmware {self.current}"
        when = recorder_time.format_ms(self.changed_at_ms, "%Y-%m-%d", fallback="")
        on = f" on {when}" if when else ""
        return f"Firmware {self.current} (changed from {self.previous}{on})"


@dataclass(frozen=True)
class SecurityReport:
    """A camera's security check, as the recorder reported it."""

    camera_id: str
    overall: str
    findings: tuple[SecurityFinding, ...]
    firmware: FirmwareInfo
    checked_at_ms: int | None = None
    refreshing: bool = False

    @classmethod
    def from_json(cls, data: object) -> SecurityReport | None:
        """From one ``camera.security.report``; ``None`` for anything else."""
        if not isinstance(data, dict):
            return None
        camera_id = _text(data.get("camera_id"))
        if not camera_id:
            return None
        raw = data.get("findings")
        parsed = (
            SecurityFinding.from_json(item) for item in (raw if isinstance(raw, list) else [])
        )
        findings = tuple(finding for finding in parsed if finding is not None)
        overall = data.get("overall")
        if not isinstance(overall, str) or overall not in SEVERITIES:
            overall = max(
                (f.severity for f in findings), key=severity_rank, default="not_applicable"
            )
        refreshing = data.get("refreshing")
        return cls(
            camera_id=camera_id,
            overall=overall,
            findings=findings,
            firmware=FirmwareInfo.from_json(data.get("firmware")),
            checked_at_ms=_int(data.get("checked_at_ms")),
            refreshing=refreshing is True,
        )

    @property
    def needs_attention(self) -> bool:
        return self.overall in ("warn", "critical")


def parse_report_all(reply: object) -> dict[str, SecurityReport] | None:
    """From ``camera.security.report_all`` (camera id → report); ``None`` for
    anything that is not one (an error, an older recorder)."""
    if not isinstance(reply, dict):
        return None
    reports: dict[str, SecurityReport] = {}
    for camera_id, data in reply.items():
        report = SecurityReport.from_json(data)
        if report is not None and isinstance(camera_id, str) and report.camera_id == camera_id:
            reports[camera_id] = report
    return reports


def any_refreshing(reports: Iterable[SecurityReport]) -> bool:
    return any(report.refreshing for report in reports)


def summary_text(reports: dict[str, SecurityReport]) -> str:
    """``2 of 6 cameras need attention``, or that all look fine."""
    if not reports:
        return NO_CAMERAS_TEXT
    total = len(reports)
    attention = sum(1 for report in reports.values() if report.needs_attention)
    noun = "camera" if total == 1 else "cameras"
    if attention == 0:
        return f"No problems found on {total} {noun}"
    verb = "needs" if attention == 1 else "need"
    return f"{attention} of {total} {noun} {verb} attention"


def summary_severity(reports: dict[str, SecurityReport]) -> str:
    """The most serious camera's severity (``not_applicable`` for none)."""
    return max((r.overall for r in reports.values()), key=severity_rank, default="not_applicable")


def checked_text(reports: dict[str, SecurityReport]) -> str:
    """``Last checked 14:05``, from the newest report."""
    times = [r.checked_at_ms for r in reports.values() if r.checked_at_ms is not None]
    if not times:
        return ""
    when = recorder_time.format_ms(max(times), "%H:%M", fallback="")
    return f"Last checked {when}" if when else ""
