"""Restreaming settings, addresses and status (``restream.get|update|status``
and ``restream.add_stream|update_stream|remove_stream``).

The recorder offers every camera, and the combined streams the user added
(each a Stitched, Motion View or SMARTV of its own cameras), as RTSP streams on
the local network. This module reads and writes what the Restreaming page
shows; it has no Qt, so tests read it directly.
"""

from __future__ import annotations

import ipaddress
import secrets
from collections.abc import Collection
from dataclasses import dataclass
from typing import Any
from urllib.parse import urlsplit

from neurowatch.models.mqtt import KEPT_SECRET

__all__ = [
    "DEFAULT_BIND_ADDRESS",
    "DEFAULT_FPS",
    "DEFAULT_INACTIVITY_SECS",
    "DEFAULT_PORT",
    "DEFAULT_RESOLUTION",
    "DEFAULT_USERNAME",
    "ENLARGED",
    "KEPT_SECRET",
    "LOGINS",
    "MAX_FPS",
    "MAX_INACTIVITY_SECS",
    "MAX_STREAMS",
    "MAX_TILES",
    "MIN_INACTIVITY_SECS",
    "RESOLUTIONS",
    "VIDEO_FORMATS",
    "VIDEO_FORMAT_HINTS",
    "VIEW_HINTS",
    "VIEW_KEYS",
    "VIEW_LABELS",
    "CameraUrls",
    "CombinedStream",
    "RestreamSettings",
    "RestreamStatus",
    "RestreamUrls",
    "StreamStatus",
    "ViewUrl",
    "clients_text",
    "free_name",
    "free_path",
    "generate_password",
    "resolution_label",
]

DEFAULT_PORT = 8554
DEFAULT_BIND_ADDRESS = "0.0.0.0"
#: Combined stream sizes the recorder accepts, smallest first.
RESOLUTIONS: tuple[tuple[int, int], ...] = ((640, 360), (1280, 720), (1920, 1080))
DEFAULT_RESOLUTION = (1280, 720)
#: How a combined stream is encoded: the recorder's value, its label.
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
#: Most combined streams, and most cameras one has room for.
MAX_STREAMS = 32
MAX_TILES = 36
#: The user name offered with a generated password.
DEFAULT_USERNAME = "neurowatch"
#: Whose login a combined stream asks for: the recorder's value, its label.
LOGINS: tuple[tuple[str, str], ...] = (
    ("page", "Same as the cameras"),
    ("own", "Its own"),
    ("none", "None"),
)
_MAX_NAME_CHARS = 64
_MAX_SLUG = 48
#: Without letters and digits that look alike (l, 1, O, 0).
_PASSWORD_CHARS = "abcdefghijkmnpqrstuvwxyzABCDEFGHJKLMNPQRSTUVWXYZ23456789"
_MAX_PASSWORD_CHARS = 200
_NAME_FORBIDDEN = ':"\\'
_TONES = {"running": "success", "starting": "info", "error": "error"}

VIEW_KEYS: tuple[str, ...] = ("stitched", "motion", "smart")
VIEW_LABELS: dict[str, str] = {
    "stitched": "Stitched View",
    "motion": "Motion View",
    "smart": "SMARTV",
}
#: What each kind of combined stream shows.
VIEW_HINTS: dict[str, str] = {
    "stitched": "Every chosen camera in one grid, all the time.",
    "motion": "Only the cameras with recent motion.",
    "smart": "Every chosen camera, zooming in on those with motion or a detection.",
}
#: What a SMARTV shows of a camera it enlarges: the recorder's value, its
#: label, what it means.
ENLARGED: tuple[tuple[str, str, str], ...] = (
    (
        "main",
        "Main stream",
        "The sub stream is enlarged at once and the sharp main stream takes over when it is "
        "ready. Uses more CPU while a camera is large.",
    ),
    ("sub", "Sub stream", "Enlarges the sub stream only: less sharp, and no extra work."),
)
#: A combined stream's state: its words and tone.
_VIEW_STATES: dict[str, tuple[str, str]] = {
    "off": ("Off", "muted"),
    "loading": ("Loading…", "info"),
    "ready": ("Ready", "success"),
    "starting": ("Starting…", "info"),
    "running": ("Running", "success"),
    "error": ("Error", "error"),
}


def resolution_label(width: int, height: int) -> str:
    """``1280×720``."""
    return f"{width}×{height}"


def clients_text(count: int) -> str:
    """``no clients``, ``1 client``, ``3 clients``."""
    if count <= 0:
        return "no clients"
    return "1 client" if count == 1 else f"{count} clients"


def _slug(name: str) -> str:
    """``name`` as the last part of an address, as the recorder makes it;
    empty when it has no letter or digit."""
    words = "".join(c.lower() if c.isascii() and c.isalnum() else " " for c in name).split()
    return "-".join(words)[:_MAX_SLUG].rstrip("-")


def free_path(name: str, kind: str, taken: Collection[str]) -> str:
    """An address made from ``name`` that no other combined stream has."""
    base = _slug(name) or kind
    path, number = base, 2
    while path in taken:
        path = f"{base[:42].rstrip('-')}-{number}"
        number += 1
    return path


def free_name(kind: str, taken: Collection[str]) -> str:
    """``SMARTV``, or ``SMARTV 2`` when there is one."""
    base = VIEW_LABELS[kind]
    name, number = base, 2
    while name in taken:
        name = f"{base} {number}"
        number += 1
    return name


def generate_password() -> str:
    """A password nobody can guess, short enough to type into a TV."""
    return "".join(secrets.choice(_PASSWORD_CHARS) for _ in range(14))


def _login_problem(name: str, password: str) -> str | None:
    """What the recorder would refuse in a user name or password."""
    if name and (
        len(name) > _MAX_NAME_CHARS
        or any(c in _NAME_FORBIDDEN or not c.isprintable() for c in name)
    ):
        return f'The user name is 1–{_MAX_NAME_CHARS} printable characters, without : " or \\.'
    if password != KEPT_SECRET and (
        len(password) > _MAX_PASSWORD_CHARS or any(not c.isprintable() for c in password)
    ):
        return f"The password is at most {_MAX_PASSWORD_CHARS} printable characters."
    return None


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


#: What the web shows of combined streams while no graphics card encodes them
#: (``web_picture``), as (value, words).
WEB_PICTURES = (
    ("reduced", "Smaller picture (less processor use)"),
    ("full", "Full picture"),
    ("off", "Do not show on the web"),
)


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
    #: One of :data:`WEB_PICTURES`.
    web_picture: str = "reduced"

    @classmethod
    def from_json(cls, raw: object) -> RestreamSettings:
        data = _dict(raw)
        access = _dict(data.get("access"))
        web_picture = _str(data.get("web_picture"))
        return cls(
            enabled=data.get("enabled") is True,
            bind_address=_str(data.get("bind_address")).strip() or DEFAULT_BIND_ADDRESS,
            port=_int(data.get("port"), 1, 65535, DEFAULT_PORT),
            advertise_host=_str(data.get("advertise_host")).strip(),
            require_login=access.get("require_login") is True,
            username=_str(access.get("username")),
            password=_str(access.get("password")),
            web_picture=web_picture if web_picture in dict(WEB_PICTURES) else "reduced",
        )

    def to_json(self) -> dict[str, Any]:
        """The section as ``restream.update`` takes it."""
        host = self.advertise_host.strip()
        return {
            "enabled": self.enabled,
            "bind_address": self.bind_address.strip() or DEFAULT_BIND_ADDRESS,
            "port": self.port,
            "advertise_host": host or None,
            "web_picture": self.web_picture,
            "access": {
                "require_login": self.require_login,
                "username": self.username.strip(),
                "password": self.password,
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
        if problem := _login_problem(name, self.password):
            return problem
        if self.require_login and not name:
            return "Enter a user name, or turn the login off."
        if self.require_login and not self.password:
            return "Enter a password, or turn the login off."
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


@dataclass
class CombinedStream:
    """One combined stream as its window edits it; an empty ``id`` is a new
    one."""

    id: str = ""
    name: str = ""
    #: One of :data:`VIEW_KEYS`.
    kind: str = VIEW_KEYS[0]
    #: The last part of its address (``/views/<path>``).
    path: str = ""
    #: One of :data:`LOGINS`.
    login: str = "page"
    username: str = ""
    #: As :attr:`RestreamSettings.password`.
    password: str = ""
    #: The cameras it shows; None: every camera, new ones too.
    cameras: list[str] | None = None
    width: int = DEFAULT_RESOLUTION[0]
    height: int = DEFAULT_RESOLUTION[1]
    fps: int = DEFAULT_FPS
    #: One of :data:`VIDEO_FORMATS`.
    codec: str = "auto"
    inactivity_secs: int = DEFAULT_INACTIVITY_SECS
    #: One of :data:`ENLARGED`.
    enlarged: str = "main"
    #: Each camera's name is drawn on its picture.
    show_names: bool = True
    #: Shown on the desktop's video wall (SMARTV only).
    on_wall: bool = False

    @classmethod
    def from_json(cls, raw: object) -> CombinedStream:
        data = _dict(raw)
        access = _dict(data.get("access"))
        kind, login, codec = data.get("kind"), access.get("mode"), data.get("codec")
        wanted = (data.get("width"), data.get("height"))
        size = next((r for r in RESOLUTIONS if r == wanted), DEFAULT_RESOLUTION)
        cameras = data.get("cameras")
        return cls(
            id=_str(data.get("id")),
            name=_str(data.get("name")),
            kind=next((key for key in VIEW_KEYS if key == kind), VIEW_KEYS[0]),
            path=_str(data.get("path")),
            login=next((key for key, _ in LOGINS if key == login), "page"),
            username=_str(access.get("username")),
            password=_str(access.get("password")),
            cameras=[c for c in cameras if isinstance(c, str) and c.strip()]
            if isinstance(cameras, list)
            else None,
            width=size[0],
            height=size[1],
            fps=_int(data.get("fps"), 1, MAX_FPS, DEFAULT_FPS),
            codec=next((key for key, _ in VIDEO_FORMATS if key == codec), "auto"),
            inactivity_secs=_int(
                data.get("inactivity_secs"),
                MIN_INACTIVITY_SECS,
                MAX_INACTIVITY_SECS,
                DEFAULT_INACTIVITY_SECS,
            ),
            enlarged="sub" if data.get("enlarged") == "sub" else "main",
            show_names=data.get("show_names") is not False,
            on_wall=_dict(data.get("wall")).get("shown") is True,
        )

    def to_json(self) -> dict[str, Any]:
        """The stream as ``restream.add_stream|update_stream`` take it."""
        own = self.login == "own"
        return {
            "name": self.name.strip(),
            "kind": self.kind,
            "path": self.path.strip().lower(),
            "access": {
                "mode": self.login,
                "username": self.username.strip() if own else "",
                "password": self.password if own else "",
            },
            "cameras": self.cameras,
            "width": self.width,
            "height": self.height,
            "fps": self.fps,
            "codec": self.codec,
            "inactivity_secs": self.inactivity_secs,
            "enlarged": self.enlarged,
            "show_names": self.show_names,
            # Its place on the wall is left out, so it stays.
            "wall": {"shown": self.on_wall and self.kind == "smart"},
        }

    def problem(self, others: Collection[CombinedStream] = ()) -> str | None:
        """What is wrong before sending, in words; ``None`` when it can be
        saved. ``others``: the streams whose addresses it may not take."""
        name = self.name.strip()
        if not name:
            return "Enter a name."
        if len(name) > _MAX_NAME_CHARS or not name.isprintable():
            return f"The name is at most {_MAX_NAME_CHARS} printable characters."
        path = self.path.strip().lower()
        if not path or _slug(path) != path:
            return (
                f"The address ends in up to {_MAX_SLUG} letters and digits, with single "
                "dashes between them."
            )
        if any(other.path == path and other.id != self.id for other in others):
            return f"Another combined stream already uses the address /views/{path}."
        if self.cameras is not None and not self.cameras:
            return "Tick at least one camera."
        if self.login == "own":
            username = self.username.strip()
            if not username:
                return "Enter a user name, or choose another login."
            if problem := _login_problem(username, self.password):
                return problem
            if not self.password:
                return "Enter a password, or choose another login."
        return None

    def password_reentry(self, saved: CombinedStream) -> str | None:
        """As :meth:`RestreamSettings.password_reentry`."""
        if self.login != "own" or self.password != KEPT_SECRET or not saved.password:
            return None
        if self.username.strip() != saved.username.strip():
            return "Enter the password again for the new user name."
        return None


@dataclass(frozen=True)
class ViewUrl:
    """A combined stream's address (``key``: the stream's id)."""

    key: str
    label: str
    path: str
    url: str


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
    """Every address ``restream.get`` lists: the combined streams, then each
    camera."""

    views: tuple[ViewUrl, ...] = ()
    cameras: tuple[CameraUrls, ...] = ()

    @property
    def base(self) -> str:
        """How every address begins: ``rtsp://192.168.1.20:8554``; empty when
        none is listed."""
        for url in (*(c.main for c in self.cameras), *(v.url for v in self.views)):
            return url.removesuffix(_path_of(url))
        return ""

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
                    label=_str(view.get("label")) or _path_of(url),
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
    #: What encodes a running combined stream; ``None`` for cameras.
    encoder: str | None = None
    #: What encodes it for the web while somebody watches it there.
    web_encoder: str | None = None
    #: It is played in its tile on a video wall (SMARTV only).
    on_wall: bool = False
    #: A combined stream's id, kind (:data:`VIEW_KEYS`) and state (``off``,
    #: ``loading``, ``ready``, ``starting``, ``running``, ``error``).
    id: str = ""
    view: str = ""
    state: str = ""
    #: Why it is at ``error``.
    detail: str | None = None
    #: Cameras a combined stream includes, and those it has no room for.
    cameras: int = 0
    cameras_left_out: int = 0

    @property
    def state_text(self) -> str:
        return _VIEW_STATES.get(self.state, (self.state, "muted"))[0]

    @property
    def tone(self) -> str:
        return _VIEW_STATES.get(self.state, ("", "muted"))[1]

    @property
    def summary(self) -> str:
        """``SMARTV · 12 cameras``; empty when it cannot be read."""
        if self.view not in VIEW_LABELS:
            return ""
        cameras = "1 camera" if self.cameras == 1 else f"{self.cameras} cameras"
        return f"{VIEW_LABELS[self.view]} · {cameras}"

    @property
    def note(self) -> str:
        """What the user should know about its state; empty when nothing."""
        if self.state == "error":
            return f"{(self.detail or 'It cannot run').rstrip('.')}."
        if self.cameras_left_out > 0:
            left = self.cameras_left_out
            cameras = "camera is" if left == 1 else "cameras are"
            return (
                f"{left} {cameras} not shown: a combined stream has room for {MAX_TILES}. "
                "Press Edit to choose which."
            )
        return ""


@dataclass(frozen=True)
class RestreamStatus:
    """``restream.status``: the server's state and who watches what."""

    state: str = "off"
    detail: str | None = None
    bind: str | None = None
    host: str = ""
    port: int = DEFAULT_PORT
    total_clients: int = 0
    streams: tuple[StreamStatus, ...] = ()

    @classmethod
    def from_json(cls, raw: object) -> RestreamStatus:
        data = _dict(raw)
        state, detail, bind = data.get("state"), data.get("detail"), data.get("bind")
        streams: list[StreamStatus] = []
        raw_streams = data.get("streams")
        for item in raw_streams if isinstance(raw_streams, list) else []:
            stream = _dict(item)
            path, stream_id = _str(stream.get("path")), _str(stream.get("id"))
            if not path and not stream_id:
                continue
            camera_id, encoder = stream.get("camera_id"), stream.get("encoder")
            web_encoder = _str(stream.get("web_encoder")) or None
            streams.append(
                StreamStatus(
                    path=path,
                    kind=_str(stream.get("kind"), "camera"),
                    name=_str(stream.get("name")),
                    camera_id=camera_id if isinstance(camera_id, str) else None,
                    clients=_int(stream.get("clients"), 0, 1 << 31, 0),
                    encoder=encoder if isinstance(encoder, str) and encoder else None,
                    web_encoder=web_encoder,
                    on_wall=stream.get("on_wall") is True,
                    id=stream_id,
                    view=_str(stream.get("view")),
                    state=_str(stream.get("state")),
                    detail=_str(stream.get("detail")) or None,
                    cameras=_int(stream.get("cameras"), 0, 1 << 31, 0),
                    cameras_left_out=_int(stream.get("cameras_left_out"), 0, 1 << 31, 0),
                )
            )
        return cls(
            state=state if isinstance(state, str) and state else "off",
            detail=detail if isinstance(detail, str) and detail else None,
            bind=bind if isinstance(bind, str) and bind else None,
            host=_str(data.get("host")),
            port=_int(data.get("port"), 1, 65535, DEFAULT_PORT),
            total_clients=_int(data.get("total_clients"), 0, 1 << 31, 0),
            streams=tuple(streams),
        )

    @property
    def views(self) -> tuple[StreamStatus, ...]:
        """Every combined stream in the settings, also one that cannot be
        read, in their order."""
        return tuple(s for s in self.streams if s.kind == "view")

    @property
    def running_views(self) -> tuple[StreamStatus, ...]:
        """The combined streams being made now."""
        return tuple(
            s for s in self.views if s.encoder or s.web_encoder or s.on_wall or s.clients > 0
        )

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
    def encoder_text(self) -> str:
        """What encodes each running combined stream, in words."""
        running = [
            f"{stream.name or stream.path}: {stream.encoder}"
            for stream in self.views
            if stream.encoder
        ]
        running += [
            f"{stream.name or stream.path} for the web: {stream.web_encoder}"
            for stream in self.views
            if stream.web_encoder
        ]
        if not running:
            return "Combined streams are encoded only while a player watches them."
        return "Encoding " + ", ".join(running) + "."
