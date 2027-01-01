"""The AI assistant on this computer: the local assistant server's setup.

``neurowatch mcp`` (``neurowatch.cloud.mcp_server``) lets an AI app on the
recorder's own computer (an MCP client that starts it over standard input
and output) use the recorder within the limits a local administrator chose.
It is off until that administrator turns it on, with ``neurowatch mcp
enable`` or in **Settings → Cloud**.

Turning it on adds a limited assistant device (``kind: "mcp"``) to the
recorder's list of approved devices (``cloud.devices.add_assistant``) with
a policy: which requests it may make, whether it may see pictures, and
which cameras. The recorder holds that policy and checks every request
against it (``mcp.call`` on the protected local connection, under the same
checks as an assistant reaching it through NeuroWatch Cloud), so the
policy kept here is only what this computer asked for and what the server
lists as tools.

The device's key is made here and its private half thrown away at once:
the local server names the device by its id on the protected local
connection and never signs anything, so nobody holds a key that could use
this device through NeuroWatch Cloud.

The approved device list belongs to the link to NeuroWatch Cloud (it is
created when the recorder is linked and removed when it is unlinked), so
the local assistant needs a linked recorder; an unlinked one is refused with
a message saying so. Approvals last at most 30 days: turning the assistant
on again (``--renew``) replaces the device with a new one, as the recorder
lets only a browser or phone renew an assistant.

What is kept here (``local-assistant.json`` in the per-user state folder,
readable by its owner only): whether the server is on, the device's id and
label, the policy asked for, its expiry, and devices still to remove from
the recorder. No secret.

No Qt: the command line and the server use this module on computers
without a display; the desktop panel runs it on a worker thread.
"""

from __future__ import annotations

import base64
import contextlib
import hashlib
import json
import logging
import os
import re
import secrets
import socket
import tempfile
import time
from collections.abc import Callable, Iterable
from dataclasses import dataclass, field, replace
from pathlib import Path
from typing import Any

from neurowatch.cloud.cloud_link import (
    ApprovedDevice,
    CloudLinkStatus,
    DeviceList,
    device_error,
    unix_time,
)
from neurowatch.utils.private_files import make_private_dir

logger = logging.getLogger(__name__)

#: ``(method, params, timeout)`` → result; raises on failure.
Rpc = Callable[[str, dict[str, Any], float], Any]

#: Every recorder method an assistant may ever call (the recorder's own
#: list, ``ASSISTANT_METHODS`` in ``cloud/mcp_policy.rs``).
ASSISTANT_METHODS: tuple[str, ...] = (
    "camera.list",
    "camera.update",
    "camera.remove",
    "camera.discovery.start",
    "camera.discovery.results",
    "camera.discovery.cancel",
    "camera.discovery.test",
    "camera.discovery.add",
    "events.list",
    "events.get",
    "events.thumbnail",
    "camera.snapshot",
    "alerts.get",
    "alerts.set",
)
#: Methods that return pictures: only with ``allow_pictures``.
PICTURE_METHODS: tuple[str, ...] = ("events.thumbnail", "camera.snapshot")
#: What "view" access allows (pictures come on top when allowed).
READ_METHODS: tuple[str, ...] = ("camera.list", "events.list", "events.get", "alerts.get")
#: "view" lets an assistant look; "manage" also lets it rename cameras,
#: change their recording, search for and add cameras and change alert rules.
ACCESS_LEVELS: tuple[str, ...] = ("view", "manage")
ACCESS_LABELS = {
    "view": "view cameras, events and alert rules",
    "manage": "view and manage cameras, camera search and alert rules",
    "custom": "a policy set elsewhere",
}

#: Longest approval the recorder gives an assistant, in days.
MAX_DAYS = 30
#: The recorder's limit for a device label.
MAX_LABEL_CHARS = 64
#: Shown when the approval ends within this many seconds.
RENEW_SOON_S = 3 * 86_400
#: The assistant's role on the recorder: listing and changing cameras and
#: alert rules need an admin; the policy is what limits it.
ASSISTANT_ROLE = "admin"

STATE_FILE = "local-assistant.json"
_STATE_VERSION = 1
_MAX_STATE_BYTES = 64 * 1024
_STATUS_TIMEOUT_S = 5.0
_DEVICES_TIMEOUT_S = 15.0
_CAMERA_ID = re.compile(r"[A-Za-z0-9_-]{1,64}")
_DEVICE_ID = re.compile(r"[A-Za-z0-9_-]{1,128}")

#: How to start the server from an AI app.
SERVER_COMMAND = "neurowatch mcp"
ENABLE_HINT = (
    "A local administrator turns it on with: neurowatch mcp enable "
    "(or in NeuroWatch: Settings → Cloud → AI assistant on this computer)."
)


class AssistantError(Exception):
    """Why the local assistant could not be set up or used, in plain words."""


# ---------------------------------------------------------------------------
# The policy
# ---------------------------------------------------------------------------


@dataclass(frozen=True)
class AssistantPolicy:
    """What the local assistant may ask the recorder for: the recorder's
    policy (version 1) as this computer reads and writes it."""

    methods: frozenset[str] = frozenset(READ_METHODS)
    allow_pictures: bool = False
    #: ``None``: every camera.
    camera_ids: tuple[str, ...] | None = None

    @classmethod
    def preset(
        cls,
        access: str = "view",
        *,
        pictures: bool = False,
        camera_ids: Iterable[str] | None = None,
    ) -> AssistantPolicy:
        """``view`` or ``manage``, with or without pictures, for every camera
        or only ``camera_ids``."""
        if access not in ACCESS_LEVELS:
            raise AssistantError(f"Access must be one of: {', '.join(ACCESS_LEVELS)}")
        if access == "manage":
            methods = {m for m in ASSISTANT_METHODS if m not in PICTURE_METHODS}
        else:
            methods = set(READ_METHODS)
        if pictures:
            methods |= set(PICTURE_METHODS)
        return cls(
            methods=frozenset(methods),
            allow_pictures=pictures,
            camera_ids=_camera_list(camera_ids),
        )

    @classmethod
    def from_wire(cls, value: Any) -> AssistantPolicy:
        """The recorder's policy JSON; ``AssistantError`` if it is not one."""
        if not isinstance(value, dict) or value.get("v") != 1:
            raise AssistantError("The assistant policy has an unknown version")
        if set(value) != {"v", "methods", "allow_pictures", "camera_ids"}:
            raise AssistantError("The assistant policy is malformed")
        methods = value.get("methods")
        pictures = value.get("allow_pictures")
        cameras = value.get("camera_ids")
        if (
            not isinstance(methods, list)
            or not all(isinstance(m, str) and m in ASSISTANT_METHODS for m in methods)
            or not isinstance(pictures, bool)
            or not (cameras is None or isinstance(cameras, list))
        ):
            raise AssistantError("The assistant policy is malformed")
        return cls(
            methods=frozenset(methods),
            allow_pictures=pictures,
            camera_ids=_camera_list(cameras),
        )

    def to_wire(self) -> dict[str, Any]:
        return {
            "v": 1,
            "methods": sorted(self.methods),
            "allow_pictures": self.allow_pictures,
            "camera_ids": list(self.camera_ids) if self.camera_ids is not None else None,
        }

    @property
    def access(self) -> str:
        """``view``, ``manage`` or ``custom`` (a policy no preset makes)."""
        for level in ACCESS_LEVELS:
            preset = AssistantPolicy.preset(level, pictures=self.allow_pictures)
            if preset.methods == self.methods:
                return level
        return "custom"

    def allows(self, method: str) -> bool:
        """Whether the policy names ``method`` and, for a picture, allows
        pictures (what the recorder checks first)."""
        return method in self.methods and (method not in PICTURE_METHODS or self.allow_pictures)

    def with_changes(
        self,
        *,
        access: str | None = None,
        pictures: bool | None = None,
        camera_ids: Iterable[str] | None = None,
        all_cameras: bool = False,
    ) -> AssistantPolicy:
        """This policy with the options given changed, the rest kept."""
        pictures = self.allow_pictures if pictures is None else pictures
        if all_cameras:
            cameras: tuple[str, ...] | None = None
        elif camera_ids is not None:
            cameras = _camera_list(camera_ids)
        else:
            cameras = self.camera_ids
        if access is None and self.access == "custom":
            methods = set(self.methods) - set(PICTURE_METHODS)
            if pictures:
                methods |= set(PICTURE_METHODS)
            return AssistantPolicy(frozenset(methods), pictures, cameras)
        level = access or self.access
        return AssistantPolicy.preset(level, pictures=pictures, camera_ids=cameras)

    def describe(self) -> str:
        """``view cameras, events and alert rules; no pictures; every camera``."""
        pictures = "event pictures and snapshots" if self.allow_pictures else "no pictures"
        if self.camera_ids is None:
            cameras = "every camera"
        else:
            count = len(self.camera_ids)
            cameras = f"{count} camera{'s' if count != 1 else ''} ({', '.join(self.camera_ids)})"
        return f"{ACCESS_LABELS[self.access]}; {pictures}; {cameras}"


def _camera_list(ids: Iterable[str] | None) -> tuple[str, ...] | None:
    if ids is None:
        return None
    cameras = sorted({str(camera).strip() for camera in ids if str(camera).strip()})
    bad = [camera for camera in cameras if not _CAMERA_ID.fullmatch(camera)]
    if bad:
        raise AssistantError(f"Not a camera ID: {bad[0]!r}")
    if not cameras:
        raise AssistantError("Name at least one camera, or allow every camera")
    if len(cameras) > 256:
        raise AssistantError("An assistant can be limited to at most 256 cameras")
    return tuple(cameras)


# ---------------------------------------------------------------------------
# What is kept on this computer
# ---------------------------------------------------------------------------


@dataclass(frozen=True)
class LocalAssistantState:
    """The local assistant server's settings on this computer."""

    enabled: bool = False
    device_id: str = ""
    label: str = ""
    policy: AssistantPolicy = field(default_factory=AssistantPolicy)
    expires_at: int | None = None
    #: Devices turned off here that the recorder has not removed yet.
    revoke_pending: tuple[str, ...] = ()
    #: Why the settings file could not be read (it is then treated as off).
    problem: str | None = None

    def to_json(self) -> dict[str, Any]:
        return {
            "v": _STATE_VERSION,
            "enabled": self.enabled,
            "device_id": self.device_id,
            "label": self.label,
            "policy": self.policy.to_wire(),
            "expires_at": self.expires_at,
            "revoke_pending": list(self.revoke_pending),
        }

    @classmethod
    def from_json(cls, value: Any) -> LocalAssistantState:
        if not isinstance(value, dict) or value.get("v") != _STATE_VERSION:
            raise AssistantError("unknown version")
        enabled = value.get("enabled")
        device_id = value.get("device_id")
        label = value.get("label")
        expires_at = value.get("expires_at")
        pending = value.get("revoke_pending")
        if (
            not isinstance(enabled, bool)
            or not isinstance(device_id, str)
            or (device_id and not _DEVICE_ID.fullmatch(device_id))
            or not isinstance(label, str)
            or not (expires_at is None or _is_int(expires_at))
            or not isinstance(pending, list)
            or not all(isinstance(d, str) and _DEVICE_ID.fullmatch(d) for d in pending)
        ):
            raise AssistantError("malformed")
        return cls(
            enabled=enabled and bool(device_id),
            device_id=device_id,
            label=label,
            policy=AssistantPolicy.from_wire(value.get("policy")),
            expires_at=expires_at,
            revoke_pending=tuple(pending),
        )


def _is_int(value: Any) -> bool:
    return isinstance(value, int) and not isinstance(value, bool)


def default_state_path() -> Path:
    """``local-assistant.json`` in this user's NeuroWatch state folder
    (``~/.local/state/neurowatch`` on Linux, ``%LOCALAPPDATA%\\Neurowatch``
    on Windows), which only this user can read."""
    from neurowatch.service.paths import state_dir

    return state_dir() / STATE_FILE


class AssistantStore:
    """Reads and writes the settings file, owner-only."""

    def __init__(self, path: str | os.PathLike[str] | None = None) -> None:
        self._path = Path(path) if path is not None else None

    @property
    def path(self) -> Path:
        if self._path is None:
            self._path = default_state_path()
        return self._path

    def load(self) -> LocalAssistantState:
        """The settings; off when there are none, and off (with ``problem``)
        when the file cannot be read: a damaged file never turns it on."""
        path = self.path
        try:
            with path.open("rb") as file:
                data = file.read(_MAX_STATE_BYTES + 1)
        except FileNotFoundError:
            return LocalAssistantState()
        except OSError as exc:
            logger.warning("Cannot read %s: %s", path, exc)
            return LocalAssistantState(problem=f"its settings file cannot be read ({exc})")
        try:
            if len(data) > _MAX_STATE_BYTES:
                raise AssistantError("too large")
            return LocalAssistantState.from_json(json.loads(data.decode("utf-8")))
        except (AssistantError, UnicodeDecodeError, ValueError) as exc:
            logger.warning("Ignoring the damaged local assistant settings %s: %s", path, exc)
            return LocalAssistantState(problem="its settings file is damaged; turn it on again")

    def save(self, state: LocalAssistantState) -> None:
        """Write the settings at once (a new owner-only file put in place)."""
        path = self.path
        folder = path.parent
        make_private_dir(folder)
        text = json.dumps(state.to_json(), indent=2, sort_keys=True) + "\n"
        fd, temporary = tempfile.mkstemp(prefix=".local-assistant-", dir=folder)
        try:
            if os.name != "nt":
                os.fchmod(fd, 0o600)
            with os.fdopen(fd, "w", encoding="utf-8") as file:
                file.write(text)
                file.flush()
                os.fsync(file.fileno())
            os.replace(temporary, path)
        except BaseException:
            with contextlib.suppress(OSError):
                os.unlink(temporary)
            raise


# ---------------------------------------------------------------------------
# The device key
# ---------------------------------------------------------------------------

# Ed25519 (RFC 8032, section 5.1.5) for the one public key the recorder needs.
# Only the public half is ever used: the private half is thrown away at once
# and never signs anything, so plain integer arithmetic is enough here.
_P = 2**255 - 19
_D = -121665 * pow(121666, _P - 2, _P) % _P
_SQRT_M1 = pow(2, (_P - 1) // 4, _P)


def _recover_x(y: int, sign: int) -> int:
    x2 = (y * y - 1) * pow(_D * y * y + 1, _P - 2, _P) % _P
    x = pow(x2, (_P + 3) // 8, _P)
    if (x * x - x2) % _P:
        x = x * _SQRT_M1 % _P
    if x & 1 != sign:
        x = _P - x
    return x


_GY = 4 * pow(5, _P - 2, _P) % _P
_GX = _recover_x(_GY, 0)
_BASE = (_GX, _GY, 1, _GX * _GY % _P)


def _add(a: tuple[int, int, int, int], b: tuple[int, int, int, int]) -> tuple[int, int, int, int]:
    ea = (a[1] - a[0]) * (b[1] - b[0]) % _P
    eb = (a[1] + a[0]) * (b[1] + b[0]) % _P
    c = 2 * a[3] * b[3] * _D % _P
    d = 2 * a[2] * b[2] % _P
    e, f, g, h = eb - ea, d - c, d + c, eb + ea
    return (e * f % _P, g * h % _P, f * g % _P, e * h % _P)


def ed25519_public_key(seed: bytes) -> bytes:
    """The Ed25519 public key of the 32-byte private key ``seed``."""
    if len(seed) != 32:
        raise ValueError("an Ed25519 private key is 32 bytes")
    digest = hashlib.sha512(seed).digest()
    scalar = int.from_bytes(digest[:32], "little")
    scalar &= (1 << 254) - 8
    scalar |= 1 << 254
    point, result = _BASE, (0, 1, 1, 0)
    while scalar:
        if scalar & 1:
            result = _add(result, point)
        point = _add(point, point)
        scalar >>= 1
    z_inv = pow(result[2], _P - 2, _P)
    x, y = result[0] * z_inv % _P, result[1] * z_inv % _P
    return (y | ((x & 1) << 255)).to_bytes(32, "little")


def new_device_key() -> str:
    """A new device's public key, base64url without padding; the private
    half is made from fresh randomness and forgotten here."""
    public = ed25519_public_key(secrets.token_bytes(32))
    return base64.urlsafe_b64encode(public).rstrip(b"=").decode("ascii")


def default_label() -> str:
    """``Assistant on <computer>``, within the recorder's label rules."""
    host = (socket.gethostname().split(".")[0] or "this computer").strip()
    host = "".join(ch for ch in host if ch.isprintable())[:40] or "this computer"
    return f"Assistant on {host}"[:MAX_LABEL_CHARS]


def clean_label(label: str) -> str:
    text = " ".join("".join(ch for ch in label if ch.isprintable()).split())
    if not text:
        raise AssistantError("The assistant's name must not be empty")
    if len(text) > MAX_LABEL_CHARS:
        raise AssistantError(f"The assistant's name is longer than {MAX_LABEL_CHARS} characters")
    return text


# ---------------------------------------------------------------------------
# The recorder
# ---------------------------------------------------------------------------


@dataclass(frozen=True)
class AssistantStatus:
    """The local assistant as this computer and the recorder see it."""

    state: LocalAssistantState
    #: ``linked``, ``unlinked``, ``not_configured``, ``list_problem`` or
    #: ``unreachable`` (the recorder could not be asked); ``None`` when not asked.
    recorder: str | None = None
    #: The device on the recorder's list; ``None`` when it is not there.
    device: ApprovedDevice | None = None
    #: Why the recorder could not be asked, or what is wrong with its list.
    detail: str = ""

    @property
    def device_state(self) -> str:
        """``active``, ``expired``, ``revoked``, ``missing`` (not on the
        recorder's list) or ``unknown`` (not asked, or no device)."""
        if not self.state.device_id or self.recorder != "linked":
            return "unknown"
        if self.device is None:
            return "missing"
        return self.device.status

    @property
    def policy(self) -> AssistantPolicy:
        """The recorder's policy for the device when known, else the one asked for."""
        if self.device is not None and self.device.policy is not None:
            with contextlib.suppress(AssistantError):
                return AssistantPolicy.from_wire(self.device.policy)
        return self.state.policy

    @property
    def expires_at(self) -> int | None:
        if self.device is not None and self.device.expires_at is not None:
            return self.device.expires_at
        return self.state.expires_at

    @property
    def serving(self) -> bool:
        """Whether ``neurowatch mcp`` serves requests (the recorder still
        decides each one)."""
        return self.state.enabled and bool(self.state.device_id)

    def renew_soon(self, now: float | None = None) -> bool:
        expires = self.expires_at
        current = time.time() if now is None else now
        return expires is not None and expires - current < RENEW_SOON_S

    def lines(self, *, now: float | None = None, cli: bool = True) -> list[str]:
        """What ``neurowatch mcp status`` prints; with ``cli`` false, worded
        for the desktop panel (its buttons instead of commands)."""
        state = self.state
        lines: list[str] = []
        if state.problem:
            lines.append(f"Local assistant server: off ({state.problem})")
        elif self.serving:
            lines.append("Local assistant server: on")
        else:
            lines.append("Local assistant server: off" + (". " + ENABLE_HINT if cli else ""))
        if state.device_id:
            name = state.label or "Assistant"
            lines.append(f"Assistant: {name} (device {state.device_id})")
        lines.append(f"May ask for: {self.policy.describe()}")
        lines.extend(self._recorder_lines(now, cli))
        if state.revoke_pending:
            retry = "neurowatch mcp disable" if cli else "Turn off"
            lines.append(
                "Not yet removed from the recorder: "
                + ", ".join(state.revoke_pending)
                + f" ({retry} tries again)"
            )
        if self.serving and cli:
            lines.append(f"To connect an AI app on this computer, run: {SERVER_COMMAND}")
        return lines

    def _recorder_lines(self, now: float | None, cli: bool) -> list[str]:
        if self.recorder is None:
            return []
        if self.recorder == "unreachable":
            return [f"Recorder: cannot be asked ({self.detail})"]
        if self.recorder == "not_configured":
            return ["Recorder: NeuroWatch Cloud is not available in this recorder"]
        if self.recorder == "unlinked":
            how = " (neurowatch cloud link)" if cli else ""
            return [
                "Recorder: not linked to NeuroWatch Cloud. The local assistant is approved on "
                "the recorder's device list, which exists only while the recorder is linked: "
                f"link it first{how}."
            ]
        if self.recorder == "list_problem":
            return [f"Recorder: {self.detail}"]
        if not self.state.device_id:
            return []
        expires = unix_time(self.expires_at) if self.expires_at else ""
        renew = "neurowatch mcp enable --renew" if cli else "Renew"
        again = "neurowatch mcp enable" if cli else "Turn on again"
        device_state = self.device_state
        if device_state == "active":
            line = f"Recorder: approved until {expires}" if expires else "Recorder: approved"
            if self.renew_soon(now):
                line += f"; renew it soon with: {renew}"
            return [line]
        if device_state == "expired":
            how = renew if cli else again
            return [f"Recorder: the approval expired {expires}; renew it with: {how}"]
        if device_state == "revoked":
            return ["Recorder: this assistant was removed from the approved devices"]
        return [
            "Recorder: this assistant is not on the recorder's device list (it was removed, "
            f"or the recorder was unlinked or its list reset); turn it on again with: {again}"
        ]


def _cloud_status(rpc: Rpc) -> CloudLinkStatus:
    result = rpc("cloud.status", {}, _STATUS_TIMEOUT_S)
    return CloudLinkStatus.from_result(result if isinstance(result, dict) else {})


def _link_state(status: CloudLinkStatus) -> tuple[str, str]:
    if not status.cloud_configured:
        return "not_configured", ""
    if status.phase != "linked":
        return "unlinked", ""
    problem = status.devices.problem_text if status.devices is not None else None
    if problem:
        return "list_problem", problem
    return "linked", ""


def _device_list(rpc: Rpc) -> DeviceList:
    try:
        listed = DeviceList.from_result(rpc("cloud.devices.list", {}, _DEVICES_TIMEOUT_S))
    except Exception as exc:
        raise AssistantError(device_error(exc)) from exc
    if listed.problem_text:
        raise AssistantError(listed.problem_text)
    return listed


def _find(devices: DeviceList, device_id: str) -> ApprovedDevice | None:
    return next(
        (d for d in devices.devices if d.device_id == device_id and d.kind == "mcp"),
        None,
    )


def read_status(rpc: Rpc | None, store: AssistantStore) -> AssistantStatus:
    """The settings here and, with ``rpc``, what the recorder says."""
    state = store.load()
    if rpc is None:
        return AssistantStatus(state)
    try:
        link, detail = _link_state(_cloud_status(rpc))
    except Exception as exc:
        return AssistantStatus(state, "unreachable", detail=device_error(exc))
    if link != "linked" or not state.device_id:
        return AssistantStatus(state, link, detail=detail)
    try:
        listed = _device_list(rpc)
    except AssistantError as exc:
        return AssistantStatus(state, "unreachable", detail=str(exc))
    return AssistantStatus(state, "linked", device=_find(listed, state.device_id))


def status_from_list(store: AssistantStore, devices: DeviceList) -> AssistantStatus:
    """``read_status`` for a linked recorder whose list was just read (the
    desktop panel has it already)."""
    state = store.load()
    if devices.problem_text:
        return AssistantStatus(state, "list_problem", detail=devices.problem_text)
    device = _find(devices, state.device_id) if state.device_id else None
    return AssistantStatus(state, "linked", device=device)


def _require_linked(rpc: Rpc) -> None:
    try:
        status = _cloud_status(rpc)
    except Exception as exc:
        raise AssistantError(f"Cannot reach the recorder: {device_error(exc)}") from exc
    link, detail = _link_state(status)
    if link == "not_configured":
        raise AssistantError("NeuroWatch Cloud is not available in this recorder")
    if link == "unlinked":
        raise AssistantError(
            "This recorder is not linked to NeuroWatch Cloud. The local assistant is "
            "approved on the recorder's list of approved devices, which exists only while "
            "it is linked: link it first (Settings → Cloud, or neurowatch cloud link)."
        )
    if link == "list_problem":
        raise AssistantError(detail)


def _revoke(rpc: Rpc, device_ids: Iterable[str]) -> tuple[str, ...]:
    """Remove each device from the recorder; the ids that could not be."""
    left: list[str] = []
    for device_id in dict.fromkeys(device_ids):
        try:
            rpc("cloud.devices.revoke", {"device_id": device_id}, _DEVICES_TIMEOUT_S)
        except Exception as exc:
            message = str(exc).lower()
            if "no such device" in message or "not permitted in the current state" in message:
                # Gone already: removed, or its list went with an unlink or a reset.
                continue
            logger.warning("Could not remove assistant %s: %s", device_id, exc)
            left.append(device_id)
    return tuple(left)


def enable(
    rpc: Rpc,
    store: AssistantStore,
    *,
    policy: AssistantPolicy | None = None,
    days: int = MAX_DAYS,
    renew: bool = False,
    label: str | None = None,
) -> LocalAssistantState:
    """Turn the local assistant server on.

    Keeps an approved, unexpired device (changing its policy to ``policy``
    if given); otherwise, or with ``renew`` or a new ``label``, approves a
    new device for ``days`` days and removes the old one. Raises ``AssistantError`` when
    the recorder is unreachable, unlinked or refuses.
    """
    if not 1 <= days <= MAX_DAYS:
        raise AssistantError(f"An approval lasts 1 to {MAX_DAYS} days")
    _require_linked(rpc)
    state = store.load()
    name = clean_label(label) if label else (state.label or default_label())
    current = None
    if state.device_id:
        current = _find(_device_list(rpc), state.device_id)
    recorder_policy = None
    if current is not None and current.policy is not None:
        with contextlib.suppress(AssistantError):
            recorder_policy = AssistantPolicy.from_wire(current.policy)
    # Without a policy asked for, the recorder's (it may have been changed
    # elsewhere) is kept, else the one kept here.
    wanted = policy or recorder_policy or state.policy
    if current is not None and current.status == "active" and not renew and label is None:
        if recorder_policy != wanted:
            _set_recorder_policy(rpc, state.device_id, wanted)
        state = replace(
            state,
            enabled=True,
            policy=wanted,
            expires_at=current.expires_at,
            label=current.label or name,
            problem=None,
        )
        store.save(state)
        return state
    params = {
        "pub": new_device_key(),
        "label": name,
        "policy": wanted.to_wire(),
        "expires_in_days": days,
        "role": ASSISTANT_ROLE,
    }
    try:
        result = rpc("cloud.devices.add_assistant", params, _DEVICES_TIMEOUT_S)
    except Exception as exc:
        raise AssistantError(
            f"The recorder did not approve the assistant: {device_error(exc)}"
        ) from exc
    device_id = result.get("device_id") if isinstance(result, dict) else None
    outcome = result.get("result") if isinstance(result, dict) else None
    if not isinstance(device_id, str) or not _DEVICE_ID.fullmatch(device_id):
        raise AssistantError("The recorder's answer names no device")
    if outcome not in ("accept", "applied"):
        raise AssistantError(f"The recorder did not approve the assistant ({outcome})")
    expires = result.get("expires_at")
    old = [d for d in (*state.revoke_pending, state.device_id) if d and d != device_id]
    state = LocalAssistantState(
        enabled=True,
        device_id=device_id,
        label=name,
        policy=wanted,
        expires_at=expires if _is_int(expires) else None,
        revoke_pending=tuple(old),
    )
    store.save(state)
    if old:
        state = replace(state, revoke_pending=_revoke(rpc, old))
        store.save(state)
    return state


def _set_recorder_policy(rpc: Rpc, device_id: str, policy: AssistantPolicy) -> None:
    try:
        rpc(
            "cloud.devices.set_policy",
            {"device_id": device_id, "policy": policy.to_wire()},
            _DEVICES_TIMEOUT_S,
        )
    except Exception as exc:
        raise AssistantError(
            f"The recorder did not change the policy: {device_error(exc)}"
        ) from exc


def disable(rpc: Rpc | None, store: AssistantStore) -> LocalAssistantState:
    """Turn the local assistant server off at once, then remove its device
    from the recorder. Raises ``AssistantError`` (with the server already
    off here) when the recorder could not remove it; turning it off again
    tries again."""
    state = store.load()
    pending = tuple(d for d in (*state.revoke_pending, state.device_id) if d)
    state = LocalAssistantState(
        enabled=False,
        label=state.label,
        policy=state.policy,
        revoke_pending=pending,
    )
    store.save(state)
    if not pending:
        return state
    if rpc is None:
        raise AssistantError("Turned off here; the recorder was not asked to remove the assistant")
    left = _revoke(rpc, pending)
    state = replace(state, revoke_pending=left)
    store.save(state)
    if left:
        raise AssistantError(
            "Turned off here, but the recorder could not remove the assistant yet; "
            "try again with: neurowatch mcp disable"
        )
    return state


def set_policy(rpc: Rpc, store: AssistantStore, policy: AssistantPolicy) -> LocalAssistantState:
    """Change what the local assistant may ask for: on the recorder when it
    is on, and here (for the next time it is turned on) in any case."""
    state = store.load()
    if state.enabled and state.device_id:
        _require_linked(rpc)
        if _find(_device_list(rpc), state.device_id) is None:
            raise AssistantError(
                "This assistant is not on the recorder's device list; turn it on again with: "
                "neurowatch mcp enable"
            )
        _set_recorder_policy(rpc, state.device_id, policy)
    state = replace(state, policy=policy, problem=None)
    store.save(state)
    return state


def expiry_text(expires_at: int | None) -> str:
    return unix_time(expires_at) if expires_at else ""


# ---------------------------------------------------------------------------
# The server's view of the recorder
# ---------------------------------------------------------------------------


class AssistantSession:
    """What ``neurowatch mcp`` asks the recorder: the assistant's current
    policy (for the tool list) and its requests (``mcp.call``)."""

    #: Generous for camera searches, stream tests and pictures.
    CALL_TIMEOUT_S = 45.0

    def __init__(self, rpc: Rpc, store: AssistantStore) -> None:
        self._rpc = rpc
        self._store = store

    def state(self) -> LocalAssistantState:
        return self._store.load()

    def policy(self) -> AssistantPolicy:
        """The recorder's policy for this assistant when it can be read,
        else the one asked for here."""
        state = self._store.load()
        if state.device_id:
            try:
                listed = DeviceList.from_result(
                    self._rpc("cloud.devices.list", {}, _STATUS_TIMEOUT_S)
                )
                device = _find(listed, state.device_id)
                if device is not None and device.policy is not None:
                    return AssistantPolicy.from_wire(device.policy)
            except Exception as exc:  # the stored policy is good enough to list tools
                logger.info("Using the stored assistant policy: %s", exc)
        return state.policy

    def call(self, method: str, params: dict[str, Any]) -> Any:
        """One request of the assistant; raises ``AssistantError`` when the
        server is off here, else what the IPC client raises."""
        state = self._store.load()
        if not state.enabled or not state.device_id:
            raise AssistantError("The local assistant server was turned off. " + ENABLE_HINT)
        return self._rpc(
            "mcp.call",
            {"device_id": state.device_id, "method": method, "params": params},
            self.CALL_TIMEOUT_S,
        )
