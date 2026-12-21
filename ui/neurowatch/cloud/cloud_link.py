"""Cloud-link enrollment-code parsing and backend link-status presentation.

The web portal shows a one-time *enrollment code*
(``<tenant_id>.<enrollment_id>.<transfer_proof>``) after an owner/admin creates
an enrollment. The backend links to NeuroWatch Cloud (a development build to
its development portal), so the operator only pastes this code and names the
node; the address is never shown. The backend remains the authority and
re-validates everything.

Once linked, the web portal's settings, camera management, event and plugin
requests are served only for browsers and phones on the recorder's own list
of approved devices. This module also reads that list (``cloud.devices.*``)
and the pairing codes that add to it, for the desktop panel and the command
line alike.
"""

from __future__ import annotations

import re
import uuid
from dataclasses import dataclass
from datetime import UTC, datetime, tzinfo
from typing import Any

_PROOF = re.compile(r"[A-Za-z0-9_\-]{8,128}")
# Mirrors the node and cloud display-label rules (ASCII, starts alphanumeric,
# at most 64 characters) so obviously invalid names fail before any RPC.
_NODE_NAME = re.compile(r"[A-Za-z0-9][A-Za-z0-9 ._()#&'\-]{0,63}")
_INVALID_CODE = "The enrollment code is not valid. Copy it again from the web portal."


def parse_enrollment_code(text: str) -> str:
    """Return the normalized enrollment code; raise ``ValueError`` if malformed."""
    code = text.strip()
    parts = code.split(".")
    if len(parts) != 3:
        raise ValueError(_INVALID_CODE)
    tenant_id, enrollment_id, proof = parts
    for value in (tenant_id, enrollment_id):
        try:
            canonical = str(uuid.UUID(value))
        except ValueError as exc:
            raise ValueError(_INVALID_CODE) from exc
        if canonical != value:
            raise ValueError(_INVALID_CODE)
    if not _PROOF.fullmatch(proof):
        raise ValueError(_INVALID_CODE)
    return code


def begin_params(code: str, node_name: str) -> dict[str, str]:
    """Build ``cloud.begin`` params from a parsed enrollment code and a node name."""
    name = node_name.strip()
    if not _NODE_NAME.fullmatch(name):
        raise ValueError(
            "Node name must be 1–64 letters, digits, spaces or . _ ( ) # & ' - "
            "and start with a letter or digit."
        )
    return {"enrollment_code": code, "display_label": name}


_SUMMARIES = {
    "unlinked": "Not linked. Cloud services are off; everything local keeps working.",
    "awaiting_claim": "Linking started; waiting for the cloud to accept the claim.",
    "awaiting_local_confirmation": "Linking did not finish. Press Link to finish it.",
    "linked": "Linked to NeuroWatch Cloud.",
}

# Cloud setup is an installer/deployment concern. The operator at the wall can
# neither read nor set the backend's environment, so its variable names never
# reach the UI; they would only be copied into a support ticket verbatim.
_NOT_SET_UP = (
    "NeuroWatch Cloud is not set up on this computer. Ask whoever installed "
    "NeuroWatch to finish cloud setup; local viewing, recording and playback "
    "keep working without it."
)
_NOT_CONFIGURED = "Cloud is not configured on this computer."
_EXPIRED = (
    "The enrollment code expired before linking finished. Create a new enrollment "
    "code in the web portal and link again."
)
_INTERNAL_MARKERS = ("NW_CLOUD",)
# The portal answers 404 for any enrollment code it will not accept: expired
# (codes last five minutes), already used or cancelled, or mistyped.
_CODE_REFUSED = (
    "The web portal did not accept this enrollment code. It may have expired "
    "(codes last five minutes), been used already, or been mistyped. Create a "
    "new enrollment code in the web portal and link again."
)


# The backend judges a code's expiry by NeuroWatch Cloud's clock once it has
# heard from the cloud; an "expired" code that was just created means this
# computer's clock or time zone is wrong (older backends said "cloud timestamp
# has expired").
_CODE_EXPIRED = (
    "The enrollment code has expired (codes last five minutes). Create a new "
    "enrollment code in the web portal and link again. If you just created it, "
    "check this computer's date, time and time zone."
)
_EXPIRED_MARKERS = ("ENROLLMENT CODE HAS EXPIRED", "CLOUD TIMESTAMP HAS EXPIRED")


def operator_error(message: str) -> str:
    """Return a backend error message that is safe to show to an operator.

    Backend cloud errors name the environment variables an installer has to
    set. Those are replaced wholesale by plain user text; anything else is
    passed through so real failures stay diagnosable.
    """
    upper = message.upper()
    if any(marker in upper for marker in _INTERNAL_MARKERS):
        return _NOT_SET_UP
    if "HTTP 404" in upper:
        return _CODE_REFUSED
    if any(marker in upper for marker in _EXPIRED_MARKERS):
        return _CODE_EXPIRED
    return message


def local_time(value: str | None, *, local_zone: tzinfo | None = None) -> str:
    """Show a backend UTC time (RFC 3339, e.g. ``2026-10-25T12:06:00Z``) in this
    computer's local time with its zone, e.g. ``2026-10-25 17:36 IST`` (or
    ``UTC+05:30`` where the zone has only a long name). Times stay UTC in IPC;
    only display converts. Anything that is not such a time is returned
    unchanged.

    ``local_zone`` is for tests; the default is this computer's zone. Cloud
    account and device times stay in this computer's zone on purpose; recorder
    times (events, recordings) follow the recorder's (``recorder_time``).
    """
    if not value:
        return ""
    try:
        parsed = datetime.fromisoformat(value.strip().replace("Z", "+00:00"))
    except ValueError:
        return value
    if parsed.tzinfo is None:
        return value  # not a cloud time: those always carry their offset
    shown = parsed.astimezone(local_zone)
    zone = shown.tzname() or ""
    # Windows names zones in full ("Sri Lanka Standard Time"); an offset is
    # shorter and unambiguous.
    if not zone or " " in zone:
        zone = shown.strftime("UTC%z")
        zone = f"{zone[:-2]}:{zone[-2:]}" if len(zone) == 8 else zone
    return f"{shown:%Y-%m-%d %H:%M} {zone}"


#: Roles a browser or phone can have, most rights first.
DEVICE_ROLES: tuple[str, ...] = ("owner", "admin", "viewer")
#: Kinds of device a pairing code can be made for.
PAIRING_KINDS: tuple[str, ...] = ("browser", "phone")
#: How long a pairing code is valid when the recorder does not say.
PAIRING_LIFETIME_S = 10 * 60

_ROLE_LABELS = {"owner": "Owner", "admin": "Admin", "viewer": "Viewer"}
_KIND_LABELS = {
    "browser": "Browser",
    "phone": "Phone",
    "recovery": "Recovery key",
    "mcp": "AI assistant",
}
#: Who added a device to the list (``added_by.origin``).
_ORIGINS = {
    "local": "at the recorder",
    "device": "from the web portal",
    "recovery": "with a recovery key",
    "relay": "through NeuroWatch Cloud",
}
_PROBLEMS = {
    "rolled_back": (
        "The approved device list on this recorder is older than the last one it "
        "saved (for example, an older copy of its database was restored)."
    ),
    "damaged": "The approved device list on this recorder is damaged and cannot be read.",
    "unavailable": "The approved device list on this recorder cannot be opened.",
}
_PAUSED = (
    "Until the list is reset, the web portal's settings, camera management, event and "
    "plugin requests are paused on this recorder. Resetting starts an empty list; every "
    "browser and phone must then be paired again. Local viewing, recording and playback "
    "keep working."
)


def role_label(role: str | None) -> str:
    """``owner`` → ``Owner``; no role (a recovery key) → an em dash."""
    if not role:
        return "—"
    return _ROLE_LABELS.get(role, role.replace("_", " ").capitalize())


def kind_label(kind: str | None) -> str:
    if not kind:
        return "Device"
    return _KIND_LABELS.get(kind, kind.replace("_", " ").capitalize())


def default_pairing_role(active_owners: int) -> str:
    """The role a new pairing code suggests: owner while no browser or phone
    is an owner, else viewer (the recorder's own default)."""
    return "owner" if active_owners <= 0 else "viewer"


def list_problem_text(problem: str | None) -> str | None:
    """Why portal requests are paused and what to do, for a list ``problem``
    (``rolled_back``, ``damaged`` or ``unavailable``); ``None`` when there is none."""
    if not problem:
        return None
    reason = _PROBLEMS.get(
        problem, f"The approved device list on this recorder is {problem.replace('_', ' ')}."
    )
    return f"{reason} {_PAUSED}"


_DEVICE_ERROR_PREFIXES = ("invalid params: ", "unsafe or invalid cloud configuration: ")
_METHOD_NOT_FOUND = -32601


def device_error(exc: Exception | str) -> str:
    """A ``cloud.devices.*`` failure in plain words: the recorder's reason
    without its wire prefixes, or why the recorder cannot do this at all."""
    if getattr(exc, "code", None) == _METHOD_NOT_FOUND:
        return (
            "The running recorder does not offer approved devices: NeuroWatch Cloud is not "
            "running on it, or it is older than this app."
        )
    message = str(exc).strip()
    for prefix in _DEVICE_ERROR_PREFIXES:
        message = message.removeprefix(prefix)
    if "NOT PERMITTED IN THE CURRENT STATE" in message.upper():
        return "This recorder is not linked to NeuroWatch Cloud; link it first."
    message = operator_error(message)
    return message[:1].upper() + message[1:] if message else "Unknown error"


def unix_time(value: int | None, *, local_zone: tzinfo | None = None) -> str:
    """A cloud device time (approved, expires) in seconds since 1970 in this
    computer's local time, e.g. ``2026-12-19 14:05 CET``; empty for none."""
    if value is None:
        return ""
    try:
        shown = datetime.fromtimestamp(value, tz=UTC)
    except (OverflowError, OSError, ValueError):
        return ""
    return local_time(shown.isoformat(), local_zone=local_zone)


def _whole(value: Any) -> int | None:
    return value if isinstance(value, int) and not isinstance(value, bool) else None


def _str(value: Any) -> str:
    return value if isinstance(value, str) else ""


@dataclass(frozen=True)
class DevicesSummary:
    """``devices`` in ``cloud.status``: how many devices are approved, how
    many of them are owners, and what is wrong with the list, if anything."""

    count: int = 0
    owners: int = 0
    problem: str | None = None

    @classmethod
    def from_result(cls, value: Any) -> DevicesSummary | None:
        if not isinstance(value, dict):
            return None
        return cls(
            count=max(0, _whole(value.get("count")) or 0),
            owners=max(0, _whole(value.get("owners")) or 0),
            problem=_str(value.get("problem")) or None,
        )

    @property
    def problem_text(self) -> str | None:
        return list_problem_text(self.problem)

    @property
    def text(self) -> str:
        """``2 approved devices (1 owner)``."""
        devices = "device" if self.count == 1 else "devices"
        owners = "owner" if self.owners == 1 else "owners"
        line = f"{self.count} approved {devices} ({self.owners} {owners})"
        return line if not self.problem else f"{line}; the list needs a reset"


@dataclass(frozen=True)
class ApprovedDevice:
    """One device on the list, as ``cloud.devices.list`` returns it."""

    device_id: str
    label: str = ""
    kind: str = ""
    role: str | None = None
    user_id: str = ""
    added_at: int | None = None
    added_by: str = ""
    expires_at: int | None = None
    expired: bool = False
    revoked: bool = False
    #: An AI assistant's policy (``kind`` ``mcp``): what it may ask for.
    policy: dict[str, Any] | None = None
    #: When an AI assistant was first approved (its renewals end 180 days on).
    first_added_at: int | None = None

    @classmethod
    def from_result(cls, value: Any) -> ApprovedDevice | None:
        if not isinstance(value, dict) or not _str(value.get("device_id")):
            return None
        added_by = value.get("added_by")
        return cls(
            device_id=value["device_id"],
            label=_str(value.get("label")),
            kind=_str(value.get("kind")),
            role=_str(value.get("role")) or None,
            user_id=_str(value.get("user_id")),
            added_at=_whole(value.get("added_at")),
            added_by=_str(added_by.get("origin")) if isinstance(added_by, dict) else "",
            expires_at=_whole(value.get("expires_at")),
            expired=value.get("expired") is True,
            revoked=value.get("revoked") is True,
            policy=value.get("policy") if isinstance(value.get("policy"), dict) else None,
            first_added_at=_whole(value.get("first_added_at")),
        )

    @property
    def status(self) -> str:
        """``active``, ``expired`` or ``revoked``."""
        if self.revoked:
            return "revoked"
        return "expired" if self.expired else "active"

    @property
    def name(self) -> str:
        return self.label or kind_label(self.kind)

    @property
    def can_change_role(self) -> bool:
        # An AI assistant keeps the role it was approved with.
        return self.status == "active" and self.role in DEVICE_ROLES and self.kind != "mcp"

    def policy_text(self) -> str:
        """What an AI assistant may do, in a few words (empty for other kinds):
        ``3 kinds of request, no pictures, every camera``."""
        if self.kind != "mcp" or self.policy is None:
            return ""
        methods = self.policy.get("methods")
        count = len(methods) if isinstance(methods, list) else 0
        requests = f"{count} kind{'s' if count != 1 else ''} of request"
        pictures = "pictures" if self.policy.get("allow_pictures") is True else "no pictures"
        cameras = self.policy.get("camera_ids")
        if isinstance(cameras, list):
            where = f"{len(cameras)} camera{'s' if len(cameras) != 1 else ''}"
        else:
            where = "every camera"
        return f"{requests}, {pictures}, {where}"

    def expiry_text(self, *, local_zone: tzinfo | None = None) -> str:
        """``never expires``, ``expires …`` or ``expired …``."""
        if self.expires_at is None:
            return "never expires"
        when = unix_time(self.expires_at, local_zone=local_zone)
        return f"expired {when}" if self.expired else f"expires {when}"

    def status_text(self, *, local_zone: tzinfo | None = None) -> str:
        """``active, never expires``, ``active, expires …``, ``expired …`` or
        ``revoked``."""
        if self.status == "active":
            return f"active, {self.expiry_text(local_zone=local_zone)}"
        if self.status == "expired":
            return self.expiry_text(local_zone=local_zone) if self.expires_at else "expired"
        return self.status

    def added_text(self, *, local_zone: tzinfo | None = None) -> str:
        """``added 2026-12-19 14:05 CET at the recorder``, or what of it is known."""
        when = unix_time(self.added_at, local_zone=local_zone)
        origin = _ORIGINS.get(self.added_by, "")
        return " ".join(part for part in ("added", when, origin) if part) if when or origin else ""


@dataclass(frozen=True)
class DeviceList:
    """``cloud.devices.list``: the recorder's fingerprint, its approved
    devices, what is wrong with the list (if anything) and the active
    pairing code's role and kind (never the code itself)."""

    fingerprint: str = ""
    problem: str | None = None
    devices: tuple[ApprovedDevice, ...] = ()
    pairing: dict[str, Any] | None = None

    @classmethod
    def from_result(cls, value: Any) -> DeviceList:
        if not isinstance(value, dict):
            return cls()
        raw = value.get("devices")
        devices = (
            tuple(
                device
                for device in (ApprovedDevice.from_result(item) for item in raw or [])
                if device is not None
            )
            if isinstance(raw, list)
            else ()
        )
        pairing = value.get("pairing")
        return cls(
            fingerprint=_str(value.get("fingerprint")),
            problem=_str(value.get("problem")) or None,
            devices=devices,
            pairing=pairing if isinstance(pairing, dict) else None,
        )

    @property
    def active_owners(self) -> int:
        return sum(
            1
            for device in self.devices
            if device.status == "active" and device.role == "owner" and device.kind in PAIRING_KINDS
        )

    @property
    def problem_text(self) -> str | None:
        return list_problem_text(self.problem)


@dataclass(frozen=True)
class PairingCode:
    """A one-time pairing code from ``cloud.devices.pair_code``."""

    code: str
    url: str = ""
    svg: str = ""
    terminal: str = ""
    role: str = ""
    kind: str = ""
    expires_in_s: int = PAIRING_LIFETIME_S
    fingerprint: str = ""

    @classmethod
    def from_result(cls, value: Any) -> PairingCode | None:
        if not isinstance(value, dict) or not _str(value.get("code")):
            return None
        expires = _whole(value.get("expires_in_secs"))
        return cls(
            code=value["code"],
            url=_str(value.get("qr_url")),
            svg=_str(value.get("qr_svg")),
            terminal=_str(value.get("qr_terminal")),
            role=_str(value.get("role")),
            kind=_str(value.get("kind")),
            expires_in_s=expires if expires and expires > 0 else PAIRING_LIFETIME_S,
            fingerprint=_str(value.get("fingerprint")),
        )

    @property
    def expiry_text(self) -> str:
        minutes = max(1, round(self.expires_in_s / 60))
        unit = "minute" if minutes == 1 else "minutes"
        return f"Valid for {minutes} {unit}, for one device"


@dataclass(frozen=True)
class CloudLinkStatus:
    phase: str
    tenant_id: str | None = None
    node_id: str | None = None
    last_check_in: str | None = None
    cloud_endpoint: str | None = None
    cloud_configured: bool = True
    pending_expired: bool = False
    error: str | None = None
    clock_warning: str | None = None
    clock_offset_sec: int | None = None
    #: The recorder's fingerprint (``XXXXX-XXXXX-XXXXX-XXXXX``), if reported.
    fingerprint: str | None = None
    #: The approved devices in short, if reported.
    devices: DevicesSummary | None = None

    @classmethod
    def from_result(cls, result: dict[str, Any]) -> CloudLinkStatus:
        def text(key: str) -> str | None:
            value = result.get(key)
            return value if isinstance(value, str) else None

        def flag(key: str, default: bool) -> bool:
            value = result.get(key)
            return value if isinstance(value, bool) else default

        offset = result.get("clock_offset_sec")

        return cls(
            phase=text("phase") or "unknown",
            tenant_id=text("tenant_id"),
            node_id=text("node_id"),
            last_check_in=text("last_check_in"),
            cloud_endpoint=text("cloud_endpoint"),
            # A backend from before the flag existed reports only the URL.
            cloud_configured=flag("cloud_configured", True),
            pending_expired=flag("pending_expired", False),
            error=text("error"),
            clock_warning=text("clock_warning"),
            clock_offset_sec=(
                offset if isinstance(offset, int) and not isinstance(offset, bool) else None
            ),
            fingerprint=text("fingerprint") or None,
            devices=DevicesSummary.from_result(result.get("devices")),
        )

    @property
    def can_begin(self) -> bool:
        if not self.cloud_configured:
            return False
        # An expired pending enrollment cannot be approved, but a fresh code can
        # replace it without unlinking first.
        return self.phase == "unlinked" or self.pending_expired

    @property
    def can_confirm(self) -> bool:
        """A claimed link can be finished without a new code (``cloud.confirm``)."""
        return (
            self.cloud_configured
            and not self.pending_expired
            and self.phase == "awaiting_local_confirmation"
        )

    @property
    def can_unlink(self) -> bool:
        return self.phase == "linked"

    @property
    def summary(self) -> str:
        if not self.cloud_configured:
            return _NOT_SET_UP
        if self.pending_expired:
            return _EXPIRED
        base = _SUMMARIES.get(self.phase, f"Unknown link state ({self.phase}).")
        if self.phase == "linked":
            check_in = local_time(self.last_check_in) or "not yet"
            return f"{base} Last check-in: {check_in}."
        return base

    @property
    def cloud_description(self) -> str:
        """A hint when this computer cannot link at all; otherwise nothing
        (the cloud's address is not shown)."""
        return "" if self.cloud_configured else _NOT_CONFIGURED


@dataclass(frozen=True)
class CloudIndicator:
    """Bottom-bar cloud light: ``offline`` (red), ``connected`` (green) or
    ``active`` (blinking green: live video or recorded playback is being sent
    to NeuroWatch Cloud)."""

    state: str
    tooltip: str


def clock_warning(status: dict[str, Any] | None) -> str | None:
    """The backend's advice when this computer's clock is more than a minute
    off NeuroWatch Cloud's, else ``None``."""
    if not isinstance(status, dict):
        return None
    warning = status.get("clock_warning")
    return warning if isinstance(warning, str) and warning else None


def cloud_indicator(status: dict[str, Any] | None) -> CloudIndicator:
    """Map a ``cloud.status`` result (``None`` if it could not be read)."""
    if not isinstance(status, dict) or status.get("phase") != "linked":
        return CloudIndicator("offline", "NeuroWatch Cloud: not linked")
    if status.get("cloud_reachable") is not True:
        return CloudIndicator("offline", "NeuroWatch Cloud: linked, but can't reach the cloud")
    media = status.get("media_publish")
    sessions = media.get("sessions") if isinstance(media, dict) else None
    publishing = (
        sum(1 for state in sessions.values() if state == "publishing")
        if isinstance(sessions, dict)
        else 0
    )
    if publishing:
        noun = "stream" if publishing == 1 else "streams"
        return CloudIndicator("active", f"NeuroWatch Cloud: connected, sending {publishing} {noun}")
    return CloudIndicator("connected", "NeuroWatch Cloud: connected")
