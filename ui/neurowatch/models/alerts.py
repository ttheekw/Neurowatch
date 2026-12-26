"""Alert notification settings as the desktop edits them (``alerts.get`` /
``alerts.set``): channels (where alerts go) and rules (which events send
them). The recorder validates again and keeps secrets: a secret it already
holds comes back as ``KEPT_SECRET`` and is sent back unchanged to keep it.
No Qt here.

Snoozes and ignore spots ("This was nothing") come with the settings too,
but are changed one at a time (``alerts.snooze``, ``alerts.add_ignore_spot``
and so on), never by saving: :meth:`AlertSettings.to_dict` leaves them out,
and the recorder keeps what is not sent. They only keep alerts back;
recording, events and live view are not affected.
"""

from __future__ import annotations

import re
import time
from dataclasses import dataclass, field
from typing import Any

from neurowatch.models.event_sources import DEAD_KINDS
from neurowatch.models.events import ACTIVITY_KINDS, Event
from neurowatch.models.events import label as kind_label
from neurowatch.utils import recorder_time

KEPT_SECRET = "••••••••"
DEFAULT_NTFY_SERVER = "https://ntfy.sh"
DEFAULT_COOLDOWN_SEC = 60
#: "Snooze 1h": how long a one-tap snooze keeps a camera's alerts back.
SNOOZE_SEC = 3600
SNOOZE_TIP = (
    "No motion or detection alerts from this camera for an hour. Recording goes on, and "
    "problems (offline, covered, not recording) still alert."
)
#: Room left around an event's box when it becomes an ignore spot.
SPOT_MARGIN = 0.05
#: The smallest side of an ignore spot (the recorder refuses less).
MIN_SPOT_SIDE = 0.02
#: The largest ignore spot, as a share of the picture (the recorder refuses
#: more): beyond it "a spot" would turn the camera's alerts off.
MAX_SPOT_AREA = 0.3

#: Event kinds a rule can watch, in the order the editor lists them.
KIND_CHOICES: tuple[tuple[str, str], ...] = (
    ("motion", "Motion"),
    ("intrusion", "Intrusion"),
    ("line_crossing", "Line crossed"),
    ("tamper", "Camera tampering"),
    ("digital_input", "Alarm input"),
    ("camera_event", "Other camera events"),
    ("camera_offline", "Camera offline"),
    ("recording_failed", "Recording failed"),
    ("disk_low", "Recording drive almost full"),
    ("storage_missing", "Recording storage missing"),
    ("plugin_offline", "Plugin offline"),
    ("backup_failed", "Cloud Backup failed"),
    ("backup_stream_changed", "Backup stream changed"),
    ("plugin_lagging", "Plugin connection too slow"),
    ("recording_warning", "Recording problem"),
    ("archive_failed", "Archive failing"),
    ("index_failed", "Recording index not written"),
    ("camera_moved", "Camera address changed"),
    ("bookmark", "Bookmark added"),
    ("backend_started", "Recorder started"),
)
KIND_LABELS = dict(KIND_CHOICES)

#: Channel kinds: (kind, name in the editor, one-line explanation).
CHANNEL_KINDS: tuple[tuple[str, str, str], ...] = (
    ("desktop", "This computer", "A notification on this computer while NeuroWatch runs here."),
    (
        "ntfy",
        "ntfy push",
        "Push notifications to the ntfy app on your phone (ntfy.sh or your own server).",
    ),
    ("telegram", "Telegram", "Messages from your Telegram bot to a chat or channel."),
    (
        "webhook",
        "Webhook",
        "An HTTP POST with the alert as JSON (Home Assistant, Node-RED, scripts).",
    ),
)
CHANNEL_LABELS = {kind: name for kind, name, _ in CHANNEL_KINDS}
DAY_NAMES = ("Mon", "Tue", "Wed", "Thu", "Fri", "Sat", "Sun")


@dataclass
class Channel:
    id: str
    name: str
    kind: str
    enabled: bool = True
    attach_picture: bool = False
    #: Kind-specific fields: url/secret, server/topic/token, bot_token/chat_id.
    fields: dict[str, str] = field(default_factory=dict)
    attach_clip: bool = False

    @classmethod
    def from_dict(cls, raw: dict[str, Any]) -> Channel:
        common = {"id", "name", "kind", "enabled", "attach_picture", "attach_clip"}
        return cls(
            id=str(raw.get("id", "")),
            name=str(raw.get("name", "")),
            kind=str(raw.get("kind", "desktop")),
            enabled=bool(raw.get("enabled", True)),
            attach_picture=bool(raw.get("attach_picture", False)),
            attach_clip=bool(raw.get("attach_clip", False)),
            fields={k: str(v) for k, v in raw.items() if k not in common and v is not None},
        )

    def to_dict(self) -> dict[str, Any]:
        raw: dict[str, Any] = {
            "id": self.id,
            "name": self.name.strip(),
            "kind": self.kind,
            "enabled": self.enabled,
            "attach_picture": self.attach_picture,
        }
        if self.attach_clip:
            raw["attach_clip"] = True
        for name in FIELDS.get(self.kind, ()):
            value = self.fields.get(name, "").strip()
            if value or name in REQUIRED.get(self.kind, ()):
                raw[name] = value
        return raw


#: Fields each channel kind sends, and which must be filled in.
FIELDS: dict[str, tuple[str, ...]] = {
    "desktop": (),
    "webhook": ("url", "secret"),
    "ntfy": ("server", "topic", "token"),
    "telegram": ("bot_token", "chat_id"),
}
REQUIRED: dict[str, tuple[str, ...]] = {
    "webhook": ("url",),
    "ntfy": ("topic",),
    "telegram": ("bot_token", "chat_id"),
}
SECRETS = frozenset({"secret", "token", "bot_token"})


@dataclass
class Window:
    days: list[int]
    start: str
    end: str

    def text(self) -> str:
        days = sorted(set(self.days))
        if days == list(range(7)):
            when = "daily"
        elif days == [0, 1, 2, 3, 4]:
            when = "weekdays"
        elif days == [5, 6]:
            when = "weekends"
        else:
            when = ", ".join(DAY_NAMES[d] for d in days if 0 <= d < 7)
        return f"{self.start}–{self.end} {when}"


@dataclass
class Rule:
    id: str
    name: str
    kinds: list[str]
    channels: list[str]
    cameras: list[str] = field(default_factory=list)
    schedule: list[Window] = field(default_factory=list)
    cooldown_sec: int = DEFAULT_COOLDOWN_SEC
    enabled: bool = True
    #: Plugin ids whose events send this rule, or ``"*"`` for any plugin.
    plugins: list[str] = field(default_factory=list)

    @classmethod
    def from_dict(cls, raw: dict[str, Any]) -> Rule:
        return cls(
            id=str(raw.get("id", "")),
            name=str(raw.get("name", "")),
            kinds=[str(k) for k in raw.get("kinds", [])],
            channels=[str(c) for c in raw.get("channels", [])],
            cameras=[str(c) for c in raw.get("cameras", [])],
            schedule=[
                Window(
                    [int(d) for d in w.get("days", [])],
                    str(w.get("start", "")),
                    str(w.get("end", "")),
                )
                for w in raw.get("schedule", [])
                if isinstance(w, dict)
            ],
            cooldown_sec=int(raw.get("cooldown_sec", DEFAULT_COOLDOWN_SEC)),
            enabled=bool(raw.get("enabled", True)),
            plugins=[str(p) for p in raw.get("plugins") or []],
        )

    def to_dict(self) -> dict[str, Any]:
        raw: dict[str, Any] = {
            "id": self.id,
            "name": self.name.strip(),
            "enabled": self.enabled,
            "kinds": list(self.kinds),
            "cameras": list(self.cameras),
            "schedule": [
                {"days": sorted(set(w.days)), "start": w.start, "end": w.end} for w in self.schedule
            ],
            "cooldown_sec": self.cooldown_sec,
            "channels": list(self.channels),
        }
        # Left out when empty: a recorder without plugin choices never sees it.
        if self.plugins:
            raw["plugins"] = list(self.plugins)
        return raw


@dataclass
class IgnoreSpot:
    """A spot of one camera's picture where one kind of object sends no alert."""

    id: str
    camera_id: str
    object_kind: str
    #: Normalised ``(x1, y1, x2, y2)``.
    box: tuple[float, float, float, float]
    #: A plugin's class ("Person"); None: any.
    label: str | None = None
    note: str | None = None
    created_at_ms: int | None = None

    @classmethod
    def from_dict(cls, raw: Any) -> IgnoreSpot | None:
        if not isinstance(raw, dict):
            return None
        try:
            box = raw["box"]
            if not isinstance(box, list) or len(box) != 4:
                return None
            x1, y1, x2, y2 = (float(v) for v in box)
            label = raw.get("label")
            note = raw.get("note")
            created = raw.get("created_at_ms")
            spot_id, camera_id, kind = raw["id"], raw["camera_id"], raw["object_kind"]
            if not all(isinstance(v, str) and v for v in (spot_id, camera_id, kind)):
                return None
            return cls(
                id=spot_id,
                camera_id=camera_id,
                object_kind=kind,
                box=(x1, y1, x2, y2),
                label=label if isinstance(label, str) and label.strip() else None,
                note=note if isinstance(note, str) and note.strip() else None,
                created_at_ms=int(created) if isinstance(created, (int, float)) else None,
            )
        except (KeyError, TypeError, ValueError):
            return None

    def to_params(self) -> dict[str, Any]:
        """``alerts.add_ignore_spot``'s parameters (the recorder gives the id)."""
        params: dict[str, Any] = {
            "camera_id": self.camera_id,
            "object_kind": self.object_kind,
            "box": [round(v, 4) for v in self.box],
        }
        if self.label:
            params["label"] = self.label
        if self.note:
            params["note"] = self.note
        return params


def parse_snoozes(raw: Any) -> dict[str, int]:
    """``{camera_id: until_ms}`` from a reply's ``snoozes``."""
    if not isinstance(raw, dict):
        return {}
    out: dict[str, int] = {}
    for camera_id, snooze in raw.items():
        until = snooze.get("until_ms") if isinstance(snooze, dict) else None
        if isinstance(camera_id, str) and isinstance(until, (int, float)):
            out[camera_id] = int(until)
    return out


def parse_ignore_spots(raw: Any) -> list[IgnoreSpot]:
    if not isinstance(raw, list):
        return []
    return [spot for spot in (IgnoreSpot.from_dict(item) for item in raw) if spot is not None]


@dataclass
class AlertSettings:
    channels: list[Channel] = field(default_factory=list)
    rules: list[Rule] = field(default_factory=list)
    #: Snoozed cameras: ``{camera_id: until_ms}``. Never sent by Save.
    snoozes: dict[str, int] = field(default_factory=dict)
    #: Never sent by Save.
    ignore_spots: list[IgnoreSpot] = field(default_factory=list)
    #: The recorder explains alerts and keeps snoozes and ignore spots.
    explain_supported: bool = False

    @classmethod
    def from_dict(cls, raw: Any) -> AlertSettings:
        if not isinstance(raw, dict):
            return cls()
        return cls(
            channels=[Channel.from_dict(c) for c in raw.get("channels", []) if isinstance(c, dict)],
            rules=[Rule.from_dict(r) for r in raw.get("rules", []) if isinstance(r, dict)],
            snoozes=parse_snoozes(raw.get("snoozes")),
            ignore_spots=parse_ignore_spots(raw.get("ignore_spots")),
            explain_supported=raw.get("explain_supported") is True,
        )

    def to_dict(self) -> dict[str, Any]:
        return {
            "channels": [c.to_dict() for c in self.channels],
            "rules": [r.to_dict() for r in self.rules],
        }

    def remove_channel(self, channel_id: str) -> list[str]:
        """Remove a channel and its uses; names of rules left with no channel."""
        self.channels = [c for c in self.channels if c.id != channel_id]
        orphaned = []
        for rule in self.rules:
            if channel_id in rule.channels:
                rule.channels.remove(channel_id)
                if not rule.channels:
                    orphaned.append(rule.name)
        return orphaned


def new_id(name: str, taken: set[str]) -> str:
    """A unique id from a name: lowercase letters, digits and dashes."""
    base = re.sub(r"[^a-z0-9]+", "-", name.lower()).strip("-")[:32] or "item"
    candidate, n = base, 2
    while candidate in taken:
        candidate = f"{base}-{n}"
        n += 1
    return candidate


def channel_problem(channel: Channel) -> str | None:
    """What is missing before this channel can be saved (the recorder checks the rest)."""
    if not channel.name.strip():
        return "Give the channel a name."
    labels = {
        "url": "the webhook address",
        "topic": "the ntfy topic",
        "bot_token": "the bot token",
        "chat_id": "the chat id",
    }
    for name in REQUIRED.get(channel.kind, ()):
        if not channel.fields.get(name, "").strip():
            return f"Enter {labels.get(name, name)}."
    if channel.kind == "webhook" and not re.match(
        r"^https?://", channel.fields.get("url", "").strip()
    ):
        return "The webhook address starts with http:// or https://."
    if channel.kind == "ntfy" and not re.fullmatch(
        r"[A-Za-z0-9_-]{1,64}", channel.fields.get("topic", "").strip()
    ):
        return "An ntfy topic is 1–64 letters, digits, - or _."
    return None


def rule_problem(rule: Rule) -> str | None:
    if not rule.name.strip():
        return "Give the rule a name."
    if not rule.kinds and not rule.plugins:
        return "Choose at least one kind of event."
    if not rule.channels:
        return "Choose at least one channel to send to."
    for window in rule.schedule:
        if not window.days:
            return "Each time window needs at least one day."
        if window.start == window.end:
            return "A time window needs different start and end times."
    return None


def channel_summary(channel: Channel) -> str:
    kind = CHANNEL_LABELS.get(channel.kind, channel.kind)
    detail = ""
    if channel.kind == "ntfy":
        server = channel.fields.get("server", "").strip() or DEFAULT_NTFY_SERVER
        detail = (
            f"{re.sub(r'^https?://', '', server).rstrip('/')}/{channel.fields.get('topic', '')}"
        )
    elif channel.kind == "telegram":
        detail = f"chat {channel.fields.get('chat_id', '')}"
    elif channel.kind == "webhook":
        detail = re.sub(r"^https?://", "", channel.fields.get("url", ""))[:48]
    parts = [kind] + ([detail] if detail else [])
    if channel.attach_clip:
        parts.append("with event clip")
    elif channel.attach_picture and channel.kind != "desktop":
        parts.append("with picture")
    if not channel.enabled:
        parts.append("off")
    return " · ".join(parts)


def cooldown_text(seconds: int) -> str:
    if seconds <= 0:
        return "every event"
    if seconds % 3600 == 0:
        return f"at most every {seconds // 3600} h"
    if seconds % 60 == 0:
        return f"at most every {seconds // 60} min"
    return f"at most every {seconds} s"


def rule_summary(
    rule: Rule,
    camera_names: dict[str, str],
    channel_names: dict[str, str],
    plugin_names: dict[str, str] | None = None,
) -> str:
    """One line: what, where, when → to whom."""
    plugin_names = plugin_names or {}
    named = [KIND_LABELS.get(k, k) for k in rule.kinds if k not in DEAD_KINDS]
    named += [
        "Any plugin that raises events" if p == "*" else plugin_names.get(p, p)
        for p in rule.plugins
    ]
    if any(k in DEAD_KINDS for k in rule.kinds) and "*" not in rule.plugins:
        named.append("Any plugin that raises events")  # the recorder reads them so
    what = ", ".join(named) or "No events"
    where = (
        ", ".join(camera_names.get(c, c) for c in rule.cameras) if rule.cameras else "every camera"
    )
    when = "; ".join(w.text() for w in rule.schedule) if rule.schedule else "any time"
    to = ", ".join(channel_names.get(c, c) for c in rule.channels) or "nobody"
    return f"{what} · {where} · {when} · {cooldown_text(rule.cooldown_sec)} → {to}"


def suggest_ignore_spot(event: Event) -> IgnoreSpot | None:
    """The spot "This was nothing" offers for ``event``: its box with a little
    room around it, for its kind (and a plugin's class); None without a
    camera, an activity kind or a box. Saved only once the user confirms."""
    if not event.camera_id or event.kind not in ACTIVITY_KINDS or event.bbox is None:
        return None
    x, y, w, h = event.bbox
    if w <= 0 or h <= 0:
        return None

    def clamp(value: float) -> float:
        return min(1.0, max(0.0, value))

    margin = SPOT_MARGIN
    if w * h <= MAX_SPOT_AREA < (w + 2 * margin) * (h + 2 * margin):
        margin = 0.0  # the box fits, the room around it does not
    x1, y1 = clamp(x - margin), clamp(y - margin)
    x2, y2 = clamp(x + w + margin), clamp(y + h + margin)
    if x2 - x1 < MIN_SPOT_SIDE or y2 - y1 < MIN_SPOT_SIDE:
        return None
    detail = (event.detail or "").strip()
    return IgnoreSpot(
        id="",
        camera_id=event.camera_id,
        object_kind=event.kind,
        box=(x1, y1, x2, y2),
        label=detail[:60] if event.kind == "object" and detail else None,
    )


def spot_too_large(spot: IgnoreSpot) -> bool:
    x1, y1, x2, y2 = spot.box
    return (x2 - x1) * (y2 - y1) > MAX_SPOT_AREA


def spot_kind_text(spot: IgnoreSpot) -> str:
    """What a spot ignores: a plugin's class ("Person"), else the kind."""
    return spot.label or kind_label(spot.object_kind)


def spot_area_text(box: tuple[float, float, float, float]) -> str:
    """``left 12–40%, top 30–70% of the picture``."""
    x1, y1, x2, y2 = (round(v * 100) for v in box)
    return f"left {x1}–{x2}%, top {y1}–{y2}% of the picture"


def snooze_text(until_ms: int | None) -> str:
    """``Snoozed until 15:04`` (a later day names it)."""
    if until_ms is None:
        return ""
    until = recorder_time.to_local(until_ms)
    now = recorder_time.to_local(time.time() * 1000)
    if until.date() == now.date():
        return f"Snoozed until {until:%H:%M}"
    return f"Snoozed until {until:%d %b %H:%M}"


def explanation_text(reply: Any) -> str:
    """``alerts.explain``'s answer as plain text: the summary, then a line for
    each rule that had a say."""
    if not isinstance(reply, dict):
        return "No explanation available."
    summary = reply.get("summary")
    lines = [str(summary).strip()] if isinstance(summary, str) and summary.strip() else []
    raw_lines = reply.get("lines")
    if isinstance(raw_lines, list):
        lines += [
            f"• {line.strip()}" for line in raw_lines if isinstance(line, str) and line.strip()
        ]
    return "\n".join(lines) or "No explanation available."
