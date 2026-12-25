"""Cameras found again at a new address after their IP address changed.

The recorder recognises a camera by the serial number or MAC address it
learned while the camera streamed. When an offline camera answers at another
address it either asks first (``camera.relocate.list`` lists the
suggestion; ``camera.relocate.apply`` or ``camera.relocate.dismiss``
answers it) or, for a camera set to follow its address, moves it by itself.
``camera.relocate.find`` searches for one camera on request.
"""

from __future__ import annotations

import ipaddress
from dataclasses import dataclass
from typing import Any
from urllib.parse import urlsplit

METHOD_LIST = "camera.relocate.list"
METHOD_APPLY = "camera.relocate.apply"
METHOD_DISMISS = "camera.relocate.dismiss"
METHOD_FIND = "camera.relocate.find"

#: A search on request listens to the network and may check one device:
#: well past the IPC default.
FIND_TIMEOUT_S = 75.0
#: Applying a move checks nothing on the network, but saves and reconnects.
APPLY_TIMEOUT_S = 30.0

AUTO_FOLLOW_TEXT = "Auto-follow IP address changes"
AUTO_FOLLOW_TIP = (
    "When this camera goes offline and answers at another address with the same "
    "serial number or MAC address, update its address without asking. Off: the "
    "recorder asks first."
)
FIND_ACTION_TEXT = "Find Camera…"

#: Camera states in which a search may run (the recorder refuses one for a
#: camera that streams).
FINDABLE_STATES = frozenset(
    {"offline", "reconnecting", "unauthorized", "certificate_changed", "error"}
)

#: Schemes of stream URLs that point at a network address.
_NETWORK_SCHEMES = frozenset({"rtsp", "rtsps", "rtspt", "rtmp", "rtmps", "http", "https"})

_MATCHED_BY = {
    "serial": "serial number",
    "mac": "MAC address",
    "serial_and_mac": "serial number and MAC address",
}

#: Find outcome → message dialog kind.
_FIND_KINDS = {
    "found": "info",
    "updated": "success",
    "ambiguous": "warning",
    "auth_refused": "warning",
    "not_found": "info",
    "no_identity": "info",
    "unverified": "warning",
}


def _text(value: object) -> str:
    return value.strip() if isinstance(value, str) else ""


def _ipv4(value: object) -> str:
    """``value`` as a dotted IPv4 address, or empty."""
    try:
        return str(ipaddress.IPv4Address(_text(value)))
    except ValueError:
        return ""


def matched_by_text(matched_by: str) -> str:
    """``serial_and_mac`` → "serial number and MAC address"."""
    return _MATCHED_BY.get(matched_by, "hardware identity")


def network_ipv4(url: str) -> str:
    """The IPv4 address a network stream URL points at, or empty (USB, file,
    host names, IPv6)."""
    try:
        parts = urlsplit(url.strip())
        host = parts.hostname or ""
    except ValueError:
        return ""
    if parts.scheme.lower() not in _NETWORK_SCHEMES:
        return ""
    return _ipv4(host)


def can_find(url: str, state: str) -> bool:
    """Whether "Find Camera" applies: a camera at an IPv4 address that does
    not stream now."""
    return state in FINDABLE_STATES and bool(network_ipv4(url))


@dataclass(frozen=True)
class MoveSuggestion:
    """A camera found at another address, waiting for an administrator."""

    camera_id: str
    camera_name: str
    old_ip: str
    new_ip: str
    matched_by: str
    detected_at: int = 0

    @classmethod
    def from_dict(cls, raw: object) -> MoveSuggestion | None:
        if not isinstance(raw, dict):
            return None
        camera_id = _text(raw.get("camera_id"))
        new_ip = _ipv4(raw.get("new_ip"))
        if not camera_id or not new_ip:
            return None
        detected = raw.get("detected_at")
        return cls(
            camera_id=camera_id,
            camera_name=_text(raw.get("camera_name")) or camera_id,
            old_ip=_text(raw.get("old_ip")),
            new_ip=new_ip,
            matched_by=_text(raw.get("matched_by")),
            detected_at=detected if isinstance(detected, int) else 0,
        )

    @property
    def key(self) -> tuple[str, str]:
        return (self.camera_id, self.new_ip)

    def prompt(self) -> str:
        """The question shown (the recorder's own wording)."""
        return f"Camera '{self.camera_name}' moved to {self.new_ip}. Update address?"

    def detail(self) -> str:
        """Why the recorder thinks it is the same camera."""
        before = f" (was {self.old_ip})" if self.old_ip else ""
        return (
            f"Recognised by its {matched_by_text(self.matched_by)}{before}. "
            "Update Address keeps its recordings, settings and login."
        )


@dataclass(frozen=True)
class AppliedMove:
    """A move the recorder made."""

    camera_id: str
    camera_name: str
    old_ip: str
    new_ip: str
    automatic: bool = False
    at: int = 0

    @classmethod
    def from_dict(cls, raw: object) -> AppliedMove | None:
        if not isinstance(raw, dict):
            return None
        camera_id = _text(raw.get("camera_id"))
        new_ip = _ipv4(raw.get("new_ip"))
        if not camera_id or not new_ip:
            return None
        at = raw.get("at")
        return cls(
            camera_id=camera_id,
            camera_name=_text(raw.get("camera_name")) or camera_id,
            old_ip=_text(raw.get("old_ip")),
            new_ip=new_ip,
            automatic=raw.get("automatic") is True,
            at=at if isinstance(at, int) else 0,
        )

    def describe(self) -> str:
        """The event's text (the recorder's own wording)."""
        if self.automatic:
            return f"Camera '{self.camera_name}' moved to {self.new_ip} (updated automatically)"
        return f"Camera '{self.camera_name}' moved from {self.old_ip} to {self.new_ip}"


@dataclass(frozen=True)
class MoveList:
    """``camera.relocate.list``."""

    pending: tuple[MoveSuggestion, ...] = ()
    moved: tuple[AppliedMove, ...] = ()
    revision: int = 0

    @classmethod
    def from_dict(cls, raw: object) -> MoveList:
        if not isinstance(raw, dict):
            return cls()
        pending = raw.get("pending")
        moved = raw.get("moved")
        revision = raw.get("revision")
        return cls(
            pending=tuple(
                s
                for s in (
                    MoveSuggestion.from_dict(item)
                    for item in (pending if isinstance(pending, list) else [])
                )
                if s is not None
            ),
            moved=tuple(
                m
                for m in (
                    AppliedMove.from_dict(item)
                    for item in (moved if isinstance(moved, list) else [])
                )
                if m is not None
            ),
            revision=revision if isinstance(revision, int) and revision >= 0 else 0,
        )


@dataclass(frozen=True)
class FindResult:
    """``camera.relocate.find``."""

    status: str
    camera_id: str
    message: str
    new_ip: str = ""
    matched_by: str = ""

    @classmethod
    def from_dict(cls, raw: object) -> FindResult | None:
        if not isinstance(raw, dict):
            return None
        status = _text(raw.get("status"))
        if status not in _FIND_KINDS:
            return None
        return cls(
            status=status,
            camera_id=_text(raw.get("camera_id")),
            message=_text(raw.get("message")),
            new_ip=_ipv4(raw.get("new_ip")),
            matched_by=_text(raw.get("matched_by")),
        )

    @property
    def kind(self) -> str:
        """The message dialog kind for this outcome."""
        return _FIND_KINDS.get(self.status, "info")

    @property
    def suggests(self) -> bool:
        """A suggestion now waits for an answer."""
        return self.status == "found" and bool(self.new_ip)

    @property
    def moved(self) -> bool:
        """The camera's address was updated already."""
        return self.status == "updated"


def find_summary(result: FindResult, camera_name: str) -> str:
    """One sentence for the outcome; the recorder's message when it sent one."""
    if result.message:
        return result.message
    name = camera_name or result.camera_id
    fallback = {
        "found": f"Camera '{name}' was found at {result.new_ip}.",
        "updated": f"Camera '{name}' moved to {result.new_ip} (updated automatically).",
        "ambiguous": f"More than one device could be '{name}': nothing was changed.",
        "auth_refused": f"The device found for '{name}' refused its login: nothing was changed.",
        "not_found": f"Camera '{name}' was not found on the network.",
        "no_identity": (
            f"'{name}' has no serial number or MAC address saved yet, so it cannot be "
            "recognised at another address."
        ),
        "unverified": f"A device that could be '{name}' did not confirm it: nothing was changed.",
    }
    return fallback.get(result.status, f"The search for '{name}' ended.")


def error_text(error: object) -> str:
    """A failed call, in words."""
    message = getattr(error, "message", None)
    if isinstance(message, str) and message:
        return message
    text = str(error)
    return text or "The recorder did not answer."


def params(camera_id: str, new_ip: str | None = None) -> dict[str, Any]:
    """The parameters of a relocate call."""
    body: dict[str, Any] = {"camera_id": camera_id}
    if new_ip is not None:
        body["new_ip"] = new_ip
    return body
