"""Restreaming settings, addresses and status (``restream.get|update|status``).

The recorder offers every camera, and the Stitched, Motion and Smart views,
as RTSP streams on the local network. This module reads and writes what the
Restreaming page shows; it has no Qt, so tests read it directly.
"""

from __future__ import annotations

import ipaddress
from dataclasses import dataclass, field
from typing import Any
from urllib.parse import urlsplit

from neurowatch.models.mqtt import KEPT_SECRET

__all__ = [
    "DEFAULT_BIND_ADDRESS",
    "DEFAULT_FPS",
    "DEFAULT_INACTIVITY_SECS",
    "DEFAULT_PORT",
    "DEFAULT_RESOLUTION",
    "KEPT_SECRET",
    "MAX_FPS",
    "MAX_INACTIVITY_SECS",
    "MIN_INACTIVITY_SECS",
    "RESOLUTIONS",
    "VIDEO_FORMATS",
    "VIDEO_FORMAT_HINTS",
    "VIEW_HINTS",
    "VIEW_KEYS",
    "VIEW_LABELS",
    "CameraUrls",
    "RestreamSettings",
    "RestreamStatus",
    "RestreamUrls",
    "StreamStatus",
    "ViewUrl",
    "clients_text",
    "resolution_label",
]

DEFAULT_PORT = 8554
DEFAULT_BIND_ADDRESS = "0.0.0.0"
#: Composite view sizes the recorder accepts, smallest first.
RESOLUTIONS: tuple[tuple[int, int], ...] = ((640, 360), (1280, 720), (1920, 1080))
DEFAULT_RESOLUTION = (1280, 720)
#: How the composite views are encoded: the recorder's value, its label.
VIDEO_FORMATS: tuple[tuple[str, str], ...] = (
    ("auto", "Automatic"),
    ("h264", "H.264"),
    ("h265", "H.265"),
    ("vp8", "VP8"),
)
#: What each format means for the players and this computer.
VIDEO_FORMAT_HINTS: dict[str, str] = {
    "auto": "H.264 on the graphics hardware, or VP8 on the CPU without it.",
    "h264": "Plays almost everywhere. Encoded on the graphics hardware only.",
    "h265": "Uses less network than H.264, but fewer players and TVs open it. Encoded on the "
    "graphics hardware only.",
    "vp8": "Encoded on the CPU, on any computer. Some TVs cannot play it.",
}
DEFAULT_FPS = 10
MAX_FPS = 30
DEFAULT_INACTIVITY_SECS = 30
MIN_INACTIVITY_SECS = 5
MAX_INACTIVITY_SECS = 600
_MAX_NAME_CHARS = 64
_MAX_PASSWORD_CHARS = 200
_NAME_FORBIDDEN = ':"\\'
_TONES = {"running": "success", "starting": "info", "error": "error"}

VIEW_KEYS: tuple[str, ...] = ("stitched", "motion", "smart")
VIEW_LABELS: dict[str, str] = {
    "stitched": "Stitched View",
    "motion": "Motion View",
    "smart": "Smart View",
}
#: What each composite view shows, in a few words.
VIEW_HINTS: dict[str, str] = {
    "stitched": "every included camera, all the time",
    "motion": "cameras with recent motion",
    "smart": "every camera, with activity zoomed in",
}


def resolution_label(width: int, height: int) -> str:
    """``1280×720``."""
    return f"{width}×{height}"


def clients_text(count: int) -> str:
    """``no clients``, ``1 client``, ``3 clients``."""
    if count <= 0:
        return "no clients"
    return "1 client" if count == 1 else f"{count} clients"


def _int(value: object, low: int, high: int, default: int) -> int:
    """``value`` when it is a whole number in ``low..=high``; ``default`` otherwise."""
    if isinstance(value, int) and not isinstance(value, bool) and low <= value <= high:
        return value
    return default


def _str(value: object, default: str = "") -> str:
    return value if isinstance(value, str) else default


def _dict(value: object) -> dict[str, Any]:
    return value if isinstance(value, dict) else {}


def _valid_host(host: str) -> bool:
    """A host name, an IPv4 address or a bracketed IPv6 address; no scheme,
    port or path (as the recorder checks it)."""
    if not host or len(host) > 253:
        return False
    if host.startswith("["):
        if not host.endswith("]"):
            return False
        try:
            ipaddress.IPv6Address(host[1:-1])
        except ValueError:
            return False
        return True
    allowed = all(c.isascii() and (c.isalnum() or c in ".-_") for c in host)
    return allowed and not host.startswith((".", "-")) and not host.endswith("-")


@dataclass
class RestreamSettings:
    """The ``restream`` section as the page edits it.

    ``password`` is :data:`KEPT_SECRET` while a stored one is kept, empty when
    none is stored, or a new password typed in.
    """

    enabled: bool = False
    bind_address: str = DEFAULT_BIND_ADDRESS
    port: int = DEFAULT_PORT
    #: Empty: the recorder's detected LAN address goes into the addresses.
    advertise_host: str = ""
    require_login: bool = False
    username: str = ""
    password: str = ""
    width: int = DEFAULT_RESOLUTION[0]
    height: int = DEFAULT_RESOLUTION[1]
    fps: int = DEFAULT_FPS
    #: One of :data:`VIDEO_FORMATS`; None: the recorder has no such setting.
    codec: str | None = None
    inactivity_secs: int = DEFAULT_INACTIVITY_SECS
    #: Cameras left out of the composite views; new cameras are included.
    excluded_cameras: list[str] = field(default_factory=list)

    @classmethod
    def from_json(cls, raw: object) -> RestreamSettings:
        data = _dict(raw)
        access = _dict(data.get("access"))
        composite = _dict(data.get("composite"))
        width = composite.get("width")
        height = composite.get("height")
        size = next((r for r in RESOLUTIONS if r == (width, height)), DEFAULT_RESOLUTION)
        raw_excluded = composite.get("excluded_cameras")
        excluded = raw_excluded if isinstance(raw_excluded, list) else []
        return cls(
            enabled=data.get("enabled") is True,
            bind_address=_str(data.get("bind_address")).strip() or DEFAULT_BIND_ADDRESS,
            port=_int(data.get("port"), 1, 65535, DEFAULT_PORT),
            advertise_host=_str(data.get("advertise_host")).strip(),
            require_login=access.get("require_login") is True,
            username=_str(access.get("username")),
            password=_str(access.get("password")),
            width=size[0],
            height=size[1],
            fps=_int(composite.get("fps"), 1, MAX_FPS, DEFAULT_FPS),
            codec=next((key for key, _ in VIDEO_FORMATS if key == composite.get("codec")), None),
            inactivity_secs=_int(
                composite.get("inactivity_secs"),
                MIN_INACTIVITY_SECS,
                MAX_INACTIVITY_SECS,
                DEFAULT_INACTIVITY_SECS,
            ),
            excluded_cameras=[c for c in excluded if isinstance(c, str) and c.strip()],
        )

    def to_json(self) -> dict[str, Any]:
        """The section as ``restream.update`` takes it."""
        host = self.advertise_host.strip()
        excluded: list[str] = []
        for raw_id in self.excluded_cameras:
            camera_id = raw_id.strip()
            if camera_id and camera_id not in excluded:
                excluded.append(camera_id)
        return {
            "enabled": self.enabled,
            "bind_address": self.bind_address.strip() or DEFAULT_BIND_ADDRESS,
            "port": self.port,
            "advertise_host": host or None,
            "access": {
                "require_login": self.require_login,
                "username": self.username.strip(),
                "password": self.password,
            },
            "composite": {
                "width": self.width,
                "height": self.height,
                "fps": self.fps,
                **({"codec": self.codec} if self.codec is not None else {}),
                "inactivity_secs": self.inactivity_secs,
                "excluded_cameras": excluded,
            },
        }

    def problem(self) -> str | None:
        """What is wrong before sending, in words; ``None`` when it can be saved."""
        try:
            ipaddress.ip_address(self.bind_address.strip())
        except ValueError:
            return "The listen address is an IP address, such as 0.0.0.0 for every network."
        if not 1 <= self.port <= 65535:
            return "The RTSP port is 1–65535."
        host = self.advertise_host.strip()
        if host and not _valid_host(host):
            return "Enter the advertised host without rtsp://, a port or a path."
        name = self.username.strip()
        if name and (
            len(name) > _MAX_NAME_CHARS
            or any(c in _NAME_FORBIDDEN or not c.isprintable() for c in name)
        ):
            return f'The user name is 1–{_MAX_NAME_CHARS} printable characters, without : " or \\.'
        if self.password != KEPT_SECRET and (
            len(self.password) > _MAX_PASSWORD_CHARS
            or any(not c.isprintable() for c in self.password)
        ):
            return f"The password is at most {_MAX_PASSWORD_CHARS} printable characters."
        if self.require_login and not name:
            return "Enter a user name, or turn the login off."
        if self.require_login and not self.password:
            return "Enter a password, or turn the login off."
        if (self.width, self.height) not in RESOLUTIONS:
            sizes = ", ".join(resolution_label(w, h) for w, h in RESOLUTIONS)
            return f"The composite view size is one of {sizes}."
        if not 1 <= self.fps <= MAX_FPS:
            return f"The composite view frame rate is 1–{MAX_FPS} frames per second."
        if not MIN_INACTIVITY_SECS <= self.inactivity_secs <= MAX_INACTIVITY_SECS:
            return (
                f"A camera stays in the Motion and Smart views {MIN_INACTIVITY_SECS}–"
                f"{MAX_INACTIVITY_SECS} seconds after its last activity."
            )
        return None

    def password_reentry(self, saved: RestreamSettings) -> str | None:
        """Why the stored password must be typed again, in words; ``None``
        when it may be kept. It is kept for the user name it was set with."""
        if self.password != KEPT_SECRET or not saved.password:
            return None
        if self.username.strip() != saved.username.strip():
            return "Enter the password again for the new user name."
        return None

    def warning(self) -> str | None:
        """A note on settings that work but deserve a second look; given before
        restreaming is switched on too."""
        if self.require_login:
            return None
        can = "can" if self.enabled else "will be able to"
        return (
            f"Warning: no password is set. Anyone on your network {can} watch your "
            "cameras. Turn on Require a login under Access to ask players for a user "
            "name and password."
        )


@dataclass(frozen=True)
class ViewUrl:
    """A composite view's address."""

    key: str
    label: str
    path: str
    url: str

    @property
    def hint(self) -> str:
        return VIEW_HINTS.get(self.key, "")


@dataclass(frozen=True)
class CameraUrls:
    """A camera's addresses: its main stream, and its sub stream when it has one."""

    camera_id: str
    name: str
    main: str
    sub: str | None = None
    slug: str = ""
    #: Why the address cannot be played now; ``None`` when it can.
    main_unavailable: str | None = None
    sub_unavailable: str | None = None

    @property
    def main_path(self) -> str:
        return f"/cameras/{self.slug}" if self.slug else _path_of(self.main)

    @property
    def sub_path(self) -> str | None:
        if self.sub is None:
            return None
        return f"/cameras/{self.slug}/sub" if self.slug else _path_of(self.sub)


def _path_of(url: str) -> str:
    try:
        return urlsplit(url).path.rstrip("/") or "/"
    except ValueError:
        return ""


@dataclass(frozen=True)
class RestreamUrls:
    """Every address ``restream.get`` lists: the views, then each camera."""

    views: tuple[ViewUrl, ...] = ()
    cameras: tuple[CameraUrls, ...] = ()

    @classmethod
    def from_json(cls, raw: object) -> RestreamUrls:
        data = _dict(raw)
        views: list[ViewUrl] = []
        raw_views = data.get("views")
        for item in raw_views if isinstance(raw_views, list) else []:
            view = _dict(item)
            key, url = _str(view.get("key")), _str(view.get("url"))
            if not key or not url:
                continue
            views.append(
                ViewUrl(
                    key=key,
                    label=_str(view.get("label")) or VIEW_LABELS.get(key, key),
                    path=_str(view.get("path")) or _path_of(url),
                    url=url,
                )
            )
        cameras: list[CameraUrls] = []
        raw_cameras = data.get("cameras")
        for item in raw_cameras if isinstance(raw_cameras, list) else []:
            camera = _dict(item)
            camera_id, main = _str(camera.get("camera_id")), _str(camera.get("main"))
            if not camera_id or not main:
                continue
            sub = camera.get("sub")
            cameras.append(
                CameraUrls(
                    camera_id=camera_id,
                    name=_str(camera.get("name")) or camera_id,
                    main=main,
                    sub=sub if isinstance(sub, str) and sub else None,
                    slug=_str(camera.get("slug")),
                    main_unavailable=_str(camera.get("main_unavailable")) or None,
                    sub_unavailable=_str(camera.get("sub_unavailable")) or None,
                )
            )
        return cls(views=tuple(views), cameras=tuple(cameras))


@dataclass(frozen=True)
class StreamStatus:
    """One address's players now."""

    path: str
    kind: str = "camera"
    name: str = ""
    camera_id: str | None = None
    clients: int = 0
    #: What encodes a running composite view; ``None`` for cameras.
    encoder: str | None = None
    #: Why a composite view could not be made when a player asked for it.
    problem: str | None = None


@dataclass(frozen=True)
class RestreamStatus:
    """``restream.status``: the server's state and who watches what."""

    state: str = "off"
    detail: str | None = None
    bind: str | None = None
    host: str = ""
    port: int = DEFAULT_PORT
    total_clients: int = 0
    #: Included cameras the composite views have no room for.
    cameras_left_out: int = 0
    streams: tuple[StreamStatus, ...] = ()

    @classmethod
    def from_json(cls, raw: object) -> RestreamStatus:
        data = _dict(raw)
        state, detail, bind = data.get("state"), data.get("detail"), data.get("bind")
        streams: list[StreamStatus] = []
        raw_streams = data.get("streams")
        for item in raw_streams if isinstance(raw_streams, list) else []:
            stream = _dict(item)
            path = _str(stream.get("path"))
            if not path:
                continue
            camera_id, encoder = stream.get("camera_id"), stream.get("encoder")
            streams.append(
                StreamStatus(
                    path=path,
                    kind=_str(stream.get("kind"), "camera"),
                    name=_str(stream.get("name")),
                    camera_id=camera_id if isinstance(camera_id, str) else None,
                    clients=_int(stream.get("clients"), 0, 1 << 31, 0),
                    encoder=encoder if isinstance(encoder, str) and encoder else None,
                    problem=_str(stream.get("problem")) or None,
                )
            )
        return cls(
            state=state if isinstance(state, str) and state else "off",
            detail=detail if isinstance(detail, str) and detail else None,
            bind=bind if isinstance(bind, str) and bind else None,
            host=_str(data.get("host")),
            port=_int(data.get("port"), 1, 65535, DEFAULT_PORT),
            total_clients=_int(data.get("total_clients"), 0, 1 << 31, 0),
            cameras_left_out=_int(data.get("cameras_left_out"), 0, 1 << 31, 0),
            streams=tuple(streams),
        )

    @property
    def view_problem(self) -> str:
        """Why a composite view cannot be made; empty when nothing is wrong."""
        problem = next((s.problem for s in self.streams if s.problem), None)
        return f"{problem}." if problem else ""

    @property
    def running_views(self) -> tuple[StreamStatus, ...]:
        """The composite views being made now."""
        return tuple(s for s in self.streams if s.kind == "view" and (s.encoder or s.clients > 0))

    def camera_players(self, camera_id: str, stream: str) -> int:
        """Players of a camera's own address; ``stream``: ``main``, ``sub`` or
        ``main+sub`` (one connection serving both)."""
        return sum(
            s.clients
            for s in self.streams
            if s.kind == "camera"
            and s.camera_id == camera_id
            and ("sub" if s.path.endswith("/sub") else "main") in stream.split("+")
        )

    def clients_for(self, path: str) -> int:
        """Players of the address with ``path`` now (0 when none is listed)."""
        return sum(stream.clients for stream in self.streams if stream.path == path)

    @property
    def text(self) -> str:
        if self.state == "running":
            where = f" on {self.bind}" if self.bind else ""
            return f"Running{where} · {clients_text(self.total_clients)}"
        if self.state == "starting":
            return "Starting…"
        if self.state == "error":
            return f"Not running: {self.detail or 'unknown problem'}."
        return "Off. Turn on restreaming to offer these streams on your network."

    @property
    def tone(self) -> str:
        return _TONES.get(self.state, "muted")

    @property
    def left_out_text(self) -> str:
        """Which cameras do not fit on the composite views; empty when all do."""
        count = self.cameras_left_out
        if count <= 0:
            return ""
        cameras = "camera is" if count == 1 else "cameras are"
        return (
            f"{count} {cameras} not shown: a combined view holds 36, and the last ones "
            "in your camera list are left out. Untick cameras below to choose which."
        )

    @property
    def encoder_text(self) -> str:
        """What encodes each running composite view, in words."""
        running = [
            f"{stream.name or stream.path}: {stream.encoder}"
            for stream in self.streams
            if stream.kind == "view" and stream.encoder
        ]
        if not running:
            return "Composite views are encoded only while a player watches them."
        return "Encoding " + ", ".join(running) + "."
