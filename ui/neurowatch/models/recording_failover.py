"""The failover recording folder (``recording.failover_path``) and what the
recorder says about it (``recording.failover_status``). No Qt.

While the recording folder cannot be used (its drive is missing, cannot be
written or is full), the recorder records to the failover folder and goes
back once the recording folder works again."""

from __future__ import annotations

from dataclasses import dataclass

from neurowatch.utils import recorder_time


def supports_failover(config: object) -> bool:
    """Whether the recorder that sent ``config`` (``config.get``) has a
    failover folder setting: older recorders do not report the field."""
    if not isinstance(config, dict):
        return False
    recording = config.get("recording")
    return isinstance(recording, dict) and "failover_path" in recording


def failover_path(config: object) -> str:
    """The configured failover folder ("" when off or unknown)."""
    if not supports_failover(config):
        return ""
    value = config["recording"].get("failover_path")  # type: ignore[index]
    return value.strip() if isinstance(value, str) else ""


def _text(value: object) -> str:
    return value if isinstance(value, str) else ""


def _clock(ms: int) -> str:
    """``14:03`` in the recorder's time zone."""
    return recorder_time.format_ms(ms, "%H:%M")


@dataclass(frozen=True)
class FailedOverLocation:
    """A recording folder whose cameras record to the failover folder now."""

    path: str
    reason: str
    since_ms: int
    cameras: tuple[str, ...] = ()


@dataclass(frozen=True)
class FailoverStatus:
    """What ``recording.failover_status`` reports."""

    configured: bool = False
    path: str = ""
    ready: bool = False
    reason: str = ""
    locations: tuple[FailedOverLocation, ...] = ()

    @classmethod
    def from_json(cls, data: object) -> FailoverStatus:
        if not isinstance(data, dict):
            return cls()
        locations = []
        for item in data.get("locations") or []:
            if not isinstance(item, dict):
                continue
            since = item.get("since_ms")
            cameras = item.get("cameras")
            locations.append(
                FailedOverLocation(
                    path=_text(item.get("path")),
                    reason=_text(item.get("reason")),
                    since_ms=since if isinstance(since, int) and not isinstance(since, bool) else 0,
                    cameras=tuple(c for c in cameras if isinstance(c, str))
                    if isinstance(cameras, list)
                    else (),
                )
            )
        return cls(
            configured=bool(data.get("configured", False)),
            path=_text(data.get("path")),
            ready=bool(data.get("ready", False)),
            reason=_text(data.get("reason")),
            locations=tuple(locations),
        )

    @property
    def active(self) -> bool:
        return bool(self.locations)

    def summary(self) -> str:
        """One or two sentences for Settings and the headless command."""
        if not self.configured:
            return "No failover folder: recording stops if the recording folder cannot be used."
        lines = []
        for location in self.locations:
            since = f" since {_clock(location.since_ms)}" if location.since_ms > 0 else ""
            why = f" ({location.reason})" if location.reason else ""
            lines.append(
                f"Recording to the failover folder{since}: {location.path} cannot be used{why}."
            )
        if not self.ready:
            why = f": {self.reason}" if self.reason else ""
            lines.append(f"The failover folder is not available{why}.")
        elif not lines:
            lines.append("Ready. Recording goes to the failover folder only if needed.")
        return "\n".join(lines)
