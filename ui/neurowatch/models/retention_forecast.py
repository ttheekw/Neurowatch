"""The retention forecast (``storage.retention_forecast``) and the retention
targets (``recording.retention_target``). No Qt."""

from __future__ import annotations

from dataclasses import dataclass, field

from neurowatch.models.archive import format_size

#: Longest retention target, in days (the recorder's limit).
MAX_TARGET_DAYS = 3650


def parse_target_days(text: str) -> int | None:
    """A typed retention target: ``None`` when empty (no target), else whole
    days from 1 to ``MAX_TARGET_DAYS``. Raises ``ValueError`` with a message
    to show otherwise."""
    value = text.strip()
    if not value:
        return None
    if value.lower().endswith("days"):
        value = value[:-4].strip()
    elif value.lower().endswith("day"):
        value = value[:-3].strip()
    if not value.isdigit():
        raise ValueError("Enter a whole number of days, or leave it empty for no target.")
    days = int(value)
    if not 1 <= days <= MAX_TARGET_DAYS:
        raise ValueError(f"A target is 1 to {MAX_TARGET_DAYS} days.")
    return days


def _number(value: object) -> float | None:
    if isinstance(value, bool) or not isinstance(value, (int, float)):
        return None
    return float(value)


def _count(value: object) -> int:
    number = _number(value)
    return max(0, int(number)) if number is not None else 0


def _text(value: object) -> str | None:
    return value if isinstance(value, str) and value else None


def _days(value: int | None) -> int | None:
    return value if isinstance(value, int) and 1 <= value <= MAX_TARGET_DAYS else None


def about_days(days: float | None) -> str:
    """``about 21 days``, ``less than a day``, or ``—`` when unknown."""
    if days is None:
        return "—"
    if days < 1:
        return "less than a day"
    whole = int(days)
    return "about 1 day" if whole == 1 else f"about {whole} days"


def per_day(size: int | None) -> str:
    """``40.0 GB/day``, or ``—`` when unknown."""
    return "—" if size is None else f"{format_size(size)}/day"


@dataclass(frozen=True)
class RetentionTarget:
    """``recording.retention_target`` as the Settings dialog edits it."""

    days: int | None = None
    cameras: dict[str, int] = field(default_factory=dict)

    @classmethod
    def from_json(cls, data: object) -> RetentionTarget:
        if not isinstance(data, dict):
            return cls()
        raw = data.get("days")
        cameras = data.get("cameras")
        return cls(
            days=_days(raw if isinstance(raw, int) and not isinstance(raw, bool) else None),
            cameras={
                str(key): value
                for key, value in (cameras.items() if isinstance(cameras, dict) else [])
                if isinstance(value, int) and not isinstance(value, bool) and _days(value)
            },
        )

    def to_json(self) -> dict:
        return {"days": self.days, "cameras": dict(sorted(self.cameras.items()))}


@dataclass(frozen=True)
class CameraForecast:
    """One camera's row."""

    id: str
    name: str
    oldest_text: str | None = None
    days_kept: float | None = None
    bytes: int = 0
    bytes_per_day: int | None = None
    rate_estimated: bool = False
    share_percent: float = 0.0
    projected_days: float | None = None
    state: str = "no_data"
    quota_bytes: int | None = None
    warning: str | None = None

    @classmethod
    def from_json(cls, data: dict) -> CameraForecast:
        rate = _number(data.get("bytes_per_day"))
        quota = _number(data.get("quota_bytes"))
        return cls(
            id=str(data.get("id", "")),
            name=_text(data.get("name")) or str(data.get("id", "")),
            oldest_text=_text(data.get("oldest_text")),
            days_kept=_number(data.get("days_kept")),
            bytes=_count(data.get("bytes")),
            bytes_per_day=int(rate) if rate is not None else None,
            rate_estimated=data.get("rate_estimated") is True,
            share_percent=_number(data.get("share_percent")) or 0.0,
            projected_days=_number(data.get("projected_days")),
            state=_text(data.get("state")) or "no_data",
            quota_bytes=int(quota) if quota is not None else None,
            warning=_text(data.get("warning")),
        )

    def kept_text(self) -> str:
        if self.oldest_text is None:
            return "No recordings"
        return f"Since {self.oldest_text} · {about_days(self.days_kept)}"

    def rate_text(self) -> str:
        text = per_day(self.bytes_per_day)
        if self.rate_estimated and self.bytes_per_day is not None:
            text += " (early estimate)"
        return text

    def projected_text(self) -> str:
        if self.state == "no_data" or self.projected_days is None:
            return "Not enough data yet" if self.oldest_text else "—"
        text = about_days(self.projected_days)
        if self.quota_bytes:
            text += f" (limit {format_size(self.quota_bytes)})"
        return text


@dataclass(frozen=True)
class RetentionForecast:
    """What ``storage.retention_forecast`` reports."""

    available: bool = False
    summary: str = ""
    state: str = "no_data"
    fills_in_days: float | None = None
    projected_days: float | None = None
    bytes_per_day: int | None = None
    rate_estimated: bool = False
    cameras: tuple[CameraForecast, ...] = ()
    warnings: tuple[str, ...] = ()
    causes: tuple[str, ...] = ()
    notes: tuple[str, ...] = ()
    message: str = ""

    @classmethod
    def from_json(cls, data: object) -> RetentionForecast:
        if not isinstance(data, dict):
            return cls(message="The retention forecast is not available.")
        if data.get("available") is not True:
            return cls(
                message=_text(data.get("message")) or "The retention forecast is not available yet."
            )
        raw_overall = data.get("overall")
        overall: dict = raw_overall if isinstance(raw_overall, dict) else {}
        rate = _number(overall.get("bytes_per_day"))

        def texts(key: str) -> tuple[str, ...]:
            raw = data.get(key)
            if not isinstance(raw, list):
                return ()
            return tuple(item for item in raw if isinstance(item, str) and item)

        cameras = data.get("cameras")
        return cls(
            available=True,
            summary=_text(data.get("summary")) or "",
            state=_text(overall.get("state")) or "no_data",
            fills_in_days=_number(overall.get("fills_in_days")),
            projected_days=_number(overall.get("projected_days")),
            bytes_per_day=int(rate) if rate is not None else None,
            rate_estimated=overall.get("rate_estimated") is True,
            cameras=tuple(
                CameraForecast.from_json(item)
                for item in (cameras if isinstance(cameras, list) else [])
                if isinstance(item, dict) and item.get("id")
            ),
            warnings=texts("warnings"),
            causes=texts("causes"),
            notes=texts("notes"),
        )

    def detail_text(self) -> str:
        """The line under the summary: write rate and when the drive fills."""
        if not self.available or self.state == "no_data":
            return ""
        parts = []
        if self.bytes_per_day is not None:
            rate = f"Recording about {per_day(self.bytes_per_day)}"
            if self.rate_estimated:
                rate += " (early estimate)"
            parts.append(rate)
        if self.state == "steady":
            parts.append("the drive is full, so the oldest footage is deleted to make room")
        elif self.fills_in_days is not None:
            parts.append(f"the drive fills in {about_days(self.fills_in_days)}")
        text = "; ".join(parts)
        return f"{text}." if text else ""
