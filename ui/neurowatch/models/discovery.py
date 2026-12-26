"""Camera search results from the backend (``camera.discovery.*``).

The backend searches the network and talks ONVIF; these types only read its
answers for the Add Camera dialog. Unknown fields and states are tolerated so
an older UI keeps working with a newer backend.
"""

from __future__ import annotations

import ipaddress
import re
from dataclasses import dataclass, field

from neurowatch.models.camera import CameraStream

MAX_SCAN_ADDRESSES = 1024

_STATUS = {
    "ready": "Ready",
    "credentials_needed": "Needs password",
    "unavailable": "Unavailable",
}
_ADDABLE = {"ready", "credentials_needed", "possible_match"}


def _text(value: object) -> str | None:
    return value if isinstance(value, str) and value else None


def _number(value: object) -> int | None:
    return value if isinstance(value, int) and not isinstance(value, bool) and value > 0 else None


def _flag(value: object) -> bool | None:
    return value if isinstance(value, bool) else None


# ---------------------------------------------------------------------------
# Cameras on another subnet, and changing their address
# ---------------------------------------------------------------------------

#: Camera families found on another subnet, by their makers' own discovery.
OFF_SUBNET_FAMILIES = (
    "Hikvision / Annke / EZVIZ",
    "Dahua / Amcrest / Lorex IP / Imou",
    "Xiongmai / XMeye / iCSee",
)
#: Camera families whose address the recorder can change with one click.
IP_FIX_FAMILIES = ("Hikvision / Annke / EZVIZ", "Xiongmai / XMeye / iCSee")

SUPPORTED_BRANDS_TEXT = (
    "Finds cameras on other subnets too: "
    + ", ".join(OFF_SUBNET_FAMILIES)
    + ", and ONVIF cameras that answer. Fix IP works for "
    + " and ".join(IP_FIX_FAMILIES)
    + "; Dahua-family cameras are found but their address is not changed. "
    "More brands will be added over time."
)


@dataclass(frozen=True)
class Candidate:
    """A device that answered a search."""

    candidate_id: str
    address: str
    state: str
    manufacturer: str | None = None
    model: str | None = None
    name: str | None = None
    firmware: str | None = None
    matched_name: str | None = None
    endpoint_reference: str | None = None
    #: How the recorder found it: "onvif", "sadp" (Hikvision), "dahua",
    #: "xiongmai", "rtsp".
    found_by: tuple[str, ...] = field(default=())
    serial: str | None = None
    mac: str | None = None
    #: False: a Hikvision device whose admin password was never set.
    activated: bool | None = None
    #: False: a Dahua-family device that was never initialised.
    initialized: bool | None = None
    subnet_mask: str | None = None
    gateway: str | None = None
    dhcp_enabled: bool | None = None
    #: It answered from a network this recorder is not on: it cannot be
    #: reached until its address changes.
    wrong_subnet: bool = False
    #: The recorder's own network (``192.168.1.20/24``), for a wrong-subnet
    #: device.
    recorder_network: str | None = None
    #: ``supported``, ``discovery_only`` or ``needs_activation``, for a
    #: wrong-subnet device.
    ip_fix_support: str | None = None
    #: Answers RTSP only; it can be added with a typed stream URL.
    stream_url_needed: bool = False
    note: str | None = None
    #: Whether it can pan, tilt or zoom (from its ONVIF profiles); None: unknown.
    ptz_supported: bool | None = None

    @classmethod
    def from_dict(cls, raw: dict) -> Candidate:
        matched = raw.get("matched_camera")
        found_by = raw.get("found_by")
        activated = raw.get("activated")
        return cls(
            candidate_id=str(raw.get("candidate_id", "")),
            address=str(raw.get("address", "")),
            state=str(raw.get("state", "")),
            manufacturer=_text(raw.get("manufacturer")),
            model=_text(raw.get("model")),
            name=_text(raw.get("name")),
            firmware=_text(raw.get("firmware")),
            matched_name=_text(matched.get("name")) if isinstance(matched, dict) else None,
            endpoint_reference=_text(raw.get("endpoint_reference")),
            found_by=tuple(str(f) for f in found_by if isinstance(f, str))
            if isinstance(found_by, list)
            else (),
            serial=_text(raw.get("serial")),
            mac=_text(raw.get("mac")),
            activated=activated if isinstance(activated, bool) else None,
            initialized=_flag(raw.get("initialized")),
            subnet_mask=_text(raw.get("subnet_mask")),
            gateway=_text(raw.get("gateway")),
            dhcp_enabled=_flag(raw.get("dhcp_enabled")),
            wrong_subnet=raw.get("wrong_subnet") is True,
            recorder_network=_text(raw.get("recorder_network")),
            ip_fix_support=_text(raw.get("ip_fix_support")),
            stream_url_needed=raw.get("stream_url_needed") is True,
            note=_text(raw.get("note")),
            ptz_supported=_flag(raw.get("ptz_supported")),
        )

    @property
    def title(self) -> str:
        brand = " ".join(part for part in (self.manufacturer, self.model) if part)
        if self.name or brand:
            return self.name or brand
        if self.found_by and "onvif" not in self.found_by:
            return "RTSP device" if "rtsp" in self.found_by else "Camera"
        return "ONVIF device"

    @property
    def details(self) -> str:
        """A tooltip: maker and model, serial number, how it was found, and the note."""
        how = {
            "onvif": "ONVIF",
            "sadp": "Hikvision SADP",
            "dahua": "Dahua DHDiscover",
            "xiongmai": "Xiongmai discovery",
            "rtsp": "RTSP port",
        }
        lines = [
            " ".join(p for p in (self.manufacturer, self.model) if p),
            self.wrong_subnet_text or "",
            f"Serial number {self.serial}" if self.serial else "",
            f"MAC {self.mac}" if self.mac else "",
            f"Subnet mask {self.subnet_mask}" if self.subnet_mask else "",
            f"Gateway {self.gateway}" if self.gateway else "",
            ""
            if self.dhcp_enabled is None
            else "Address from DHCP"
            if self.dhcp_enabled
            else "Fixed address",
            "Found by " + ", ".join(how.get(f, f) for f in self.found_by) if self.found_by else "",
            self.note or "",
        ]
        return "\n".join(line for line in lines if line)

    @property
    def wrong_subnet_text(self) -> str | None:
        """``Wrong subnet: camera is on 192.0.0.64, this recorder is on
        192.168.1.20/24``, for a device on another subnet."""
        if not self.wrong_subnet:
            return None
        where = f", this recorder is on {self.recorder_network}" if self.recorder_network else ""
        return f"Wrong subnet: camera is on {self.address}{where}"

    @property
    def status_text(self) -> str:
        if self.wrong_subnet:
            if self.activated is False:
                return "Wrong subnet · Not activated"
            if self.initialized is False:
                return "Wrong subnet · Not initialised"
            return "Wrong subnet"
        if self.activated is False:
            return "Not activated"
        if self.initialized is False:
            return "Not initialised"
        if self.stream_url_needed:
            return "Needs stream URL"
        if self.state == "already_added":
            return f"Added as {self.matched_name}" if self.matched_name else "Already added"
        if self.state == "possible_match":
            return f"May be {self.matched_name}" if self.matched_name else "Possible match"
        return _STATUS.get(self.state, "Unknown")

    @property
    def can_add(self) -> bool:
        return self.state in _ADDABLE and not self.wrong_subnet

    @property
    def can_fix_ip(self) -> bool:
        """The recorder can move it onto its own network (Fix IP)."""
        return self.wrong_subnet and self.ip_fix_support == "supported"

    @property
    def ip_fix_hint(self) -> str | None:
        """Why Fix IP is not offered for a wrong-subnet device, or what it does."""
        if not self.wrong_subnet:
            return None
        if self.ip_fix_support == "supported":
            return "Fix IP moves it onto this recorder's network, with its admin password."
        if self.ip_fix_support == "needs_activation":
            return (
                "Not activated yet: activate it first with its maker's tool or web page, "
                "then search again."
            )
        if "dahua" in self.found_by and "sadp" not in self.found_by:
            return (
                "Dahua-family cameras are found only: change its address with its maker's "
                "tool or web page, then search again."
            )
        return (
            "NeuroWatch cannot change this camera's address: use its maker's tool or web "
            "page, then search again."
        )

    @property
    def can_set_up(self) -> bool:
        """Can be set up by hand: an addable device, or one answering RTSP
        only (with its stream URL typed)."""
        return self.can_add or self.stream_url_needed


def _modes(value: object) -> tuple[str, ...]:
    if not isinstance(value, list):
        return ()
    return tuple(m for m in value if m in ("static", "dhcp"))


@dataclass(frozen=True)
class IpFixPlan:
    """What Fix IP would do to a wrong-subnet camera
    (``camera.discovery.ip_fix_plan``)."""

    candidate_id: str
    family: str
    mac: str
    current_address: str
    recorder_network: str
    proposed_address: str
    subnet_mask: str
    gateway: str
    model: str | None = None
    #: ``static`` and, when the camera takes it, ``dhcp``.
    modes: tuple[str, ...] = ("static",)
    #: The most times one password is sent to this camera in ten minutes.
    max_attempts: int = 0
    #: How the change is sent, in plain words.
    how: str = ""

    @classmethod
    def from_dict(cls, raw: dict[str, object]) -> IpFixPlan:
        attempts = raw.get("max_attempts")
        return cls(
            candidate_id=str(raw.get("candidate_id") or ""),
            family=str(raw.get("family") or ""),
            mac=str(raw.get("mac") or ""),
            current_address=str(raw.get("current_address") or ""),
            recorder_network=str(raw.get("recorder_network") or ""),
            proposed_address=str(raw.get("proposed_address") or ""),
            subnet_mask=str(raw.get("subnet_mask") or ""),
            gateway=str(raw.get("gateway") or ""),
            model=_text(raw.get("model")),
            modes=_modes(raw.get("modes")) or ("static",),
            max_attempts=attempts
            if isinstance(attempts, int) and not isinstance(attempts, bool)
            else 0,
            how=str(raw.get("how") or ""),
        )

    @property
    def offers_dhcp(self) -> bool:
        return "dhcp" in self.modes

    @property
    def asks_username(self) -> bool:
        """Xiongmai-family cameras may use another admin user name."""
        return self.family.startswith("Xiongmai")


_IP_FIX_STATES = {"running", "succeeded", "refused", "failed", "cancelled"}


@dataclass(frozen=True)
class IpFixStatus:
    """A Fix IP job (``camera.discovery.ip_fix_status``). Never carries the
    password."""

    fix_id: str
    state: str
    mac: str = ""
    mode: str = "static"
    new_address: str | None = None
    message: str = ""

    @classmethod
    def from_dict(cls, raw: dict[str, object]) -> IpFixStatus:
        state = str(raw.get("state") or "")
        return cls(
            fix_id=str(raw.get("fix_id") or ""),
            state=state if state in _IP_FIX_STATES else "failed",
            mac=str(raw.get("mac") or ""),
            mode=str(raw.get("mode") or "static"),
            new_address=_text(raw.get("new_address")),
            message=str(raw.get("message") or ""),
        )

    @property
    def running(self) -> bool:
        return self.state == "running"

    @property
    def tone(self) -> str:
        return {
            "running": "muted",
            "succeeded": "success",
            "cancelled": "muted",
        }.get(self.state, "error")


def same_mac(a: str | None, b: str | None) -> bool:
    """Two MAC addresses, however written (``AA-BB-…`` or ``aa:bb:…``)."""
    if not a or not b:
        return False

    def digits(mac: str) -> str:
        return re.sub(r"[^0-9a-f]", "", mac.lower())

    return len(digits(a)) == 12 and digits(a) == digits(b)


def check_ip_fix(address: str, subnet_mask: str, gateway: str) -> str | None:
    """Why a typed static address cannot be used, or None. The recorder
    checks again (and that nothing else uses it)."""
    try:
        host = ipaddress.IPv4Address(address.strip())
    except ValueError:
        return "Enter the camera's new address, e.g. 192.168.1.64."
    try:
        network = ipaddress.IPv4Network(f"{host}/{subnet_mask.strip()}", strict=False)
    except ValueError:
        return "Enter a subnet mask, e.g. 255.255.255.0."
    if not 8 <= network.prefixlen <= 30:
        return "Enter a subnet mask between 255.0.0.0 and 255.255.255.252."
    if host in (network.network_address, network.broadcast_address):
        return f"{host} is not a device address on {network}."
    try:
        router = ipaddress.IPv4Address(gateway.strip())
    except ValueError:
        return "Enter the gateway, e.g. 192.168.1.1."
    if router not in network:
        return f"The gateway {router} is not on {network}."
    if router == host:
        return "The gateway cannot be the camera's own address."
    return None


@dataclass(frozen=True)
class StreamChoice:
    """One stream a device offers. ``url`` has no credentials."""

    stream_id: str
    name: str
    width: int | None = None
    height: int | None = None
    encoding: str | None = None
    source: str | None = None
    url: str | None = None
    #: The sound the stream carries (``AAC``, ``G.711 u-law``…), when known.
    audio_codec: str | None = None
    audio_sample_rate: int | None = None

    @classmethod
    def from_dict(cls, raw: dict) -> StreamChoice:
        return cls(
            stream_id=str(raw.get("stream_id", "")),
            name=str(raw.get("name") or ""),
            width=_number(raw.get("width")),
            height=_number(raw.get("height")),
            encoding=_text(raw.get("encoding")),
            source=_text(raw.get("source")),
            url=_text(raw.get("url")),
            audio_codec=_text(raw.get("audio_codec")),
            audio_sample_rate=_number(raw.get("audio_sample_rate")),
        )

    @property
    def pixels(self) -> int:
        return (self.width or 0) * (self.height or 0)

    @property
    def label(self) -> str:
        size = f"{self.width}×{self.height}" if self.width and self.height else None
        return " · ".join(part for part in (self.name, size, self.encoding) if part)


# ---------------------------------------------------------------------------
# Live steps of a check or a setup (``steps`` in their statuses)
# ---------------------------------------------------------------------------

#: The step states the recorder reports.
STEP_STATES = ("pending", "running", "ok", "warning", "failed", "skipped")


@dataclass(frozen=True)
class ProgressStep:
    """One step of a camera check or setup, as the recorder reports it."""

    step_id: str
    label: str
    #: ``pending``, ``running``, ``ok``, ``warning``, ``failed`` or ``skipped``.
    status: str
    detail: str | None = None
    #: What the operator can do about it.
    hint: str | None = None

    @classmethod
    def from_dict(cls, raw: dict) -> ProgressStep:
        status = str(raw.get("status") or "")
        return cls(
            step_id=str(raw.get("id") or ""),
            label=str(raw.get("label") or ""),
            status=status if status in STEP_STATES else "pending",
            detail=_text(raw.get("detail")),
            hint=_text(raw.get("hint")),
        )


def _steps(raw: object) -> tuple[ProgressStep, ...]:
    if not isinstance(raw, list):
        return ()
    return tuple(ProgressStep.from_dict(s) for s in raw if isinstance(s, dict))


def audio_text(codec: str | None, rate: int | None) -> str:
    """``AAC, 16 kHz``; ``No audio`` without a codec."""
    if not codec:
        return "No audio"
    if not rate:
        return codec
    khz = f"{rate // 1000}" if rate % 1000 == 0 else f"{rate / 1000:.1f}"
    return f"{codec}, {khz} kHz"


def ptz_text(supported: bool | None) -> str:
    if supported is True:
        return "Supported"
    if supported is False:
        return "Not supported"
    return "Unknown (the camera did not answer ONVIF)"


def media_summary(stream: StreamChoice | None, ptz_supported: bool | None) -> str:
    """``Audio: AAC, 16 kHz · PTZ: Supported`` for the chosen main stream."""
    audio = audio_text(stream.audio_codec, stream.audio_sample_rate) if stream else "Unknown"
    return f"Audio: {audio} · PTZ: {ptz_text(ptz_supported)}"


# ---------------------------------------------------------------------------
# Finding a typed-in camera's streams (``camera.discovery.detect``)
# ---------------------------------------------------------------------------


@dataclass(frozen=True)
class AutoEnableOffer:
    """The recorder can turn this camera's RTSP on with its local sign-in."""

    #: ``reolink`` or ``ezviz``.
    brand: str
    label: str
    #: The camera named its maker (or its API answered); else its ports look like it.
    confirmed: bool = False
    how: str = ""

    @classmethod
    def from_dict(cls, raw: object) -> AutoEnableOffer | None:
        if not isinstance(raw, dict):
            return None
        brand = _text(raw.get("brand"))
        if brand not in ("reolink", "ezviz"):
            return None
        return cls(
            brand=brand,
            label=_text(raw.get("label")) or brand.capitalize(),
            confirmed=raw.get("confirmed") is True,
            how=str(raw.get("how") or ""),
        )


@dataclass(frozen=True)
class DetectStatus:
    """A stream check of a typed-in camera: ONVIF first, else the usual RTSP
    stream addresses. Never carries credentials; stream URLs have none."""

    detect_id: str
    running: bool
    stage: str
    done: int = 0
    total: int = 0
    message: str = ""
    #: ``found``, ``credentials_rejected``, ``sign_in_unconfirmed``,
    #: ``credentials_needed``, ``password_text_needed``, ``unsupported_sign_in``,
    #: ``no_rtsp_port``, ``no_stream_found``, ``unreachable``, ``cancelled`` or
    #: ``timed_out``.
    outcome: str | None = None
    #: ``onvif`` or ``rtsp``, when streams were found.
    method: str | None = None
    brand: str | None = None
    open_ports: tuple[int, ...] = ()
    #: The ONVIF device service, only when it accepted the password (or
    #: needed none).
    onvif_device_url: str | None = None
    #: ONVIF did not accept the password: do not set the camera up to use
    #: ONVIF with it.
    onvif_rejected: bool = False
    #: Requests carrying the password the camera did not accept (this check
    #: and the recorder's checks of the last ten minutes).
    sign_ins_unaccepted: int = 0
    candidate: Candidate | None = None
    streams: tuple[StreamChoice, ...] = ()
    main_stream_id: str | None = None
    sub_stream_id: str | None = None
    #: What the check did so far, step by step.
    steps: tuple[ProgressStep, ...] = ()
    #: The maker identified: a key of ``camera_brands.BRANDS``.
    brand_id: str | None = None
    #: Offered when no RTSP port answered on a camera the recorder can set up.
    auto_enable: AutoEnableOffer | None = None
    audio_codec: str | None = None
    audio_sample_rate: int | None = None
    #: None: unknown (found without ONVIF).
    ptz_supported: bool | None = None

    @classmethod
    def from_dict(cls, raw: dict[str, object]) -> DetectStatus:
        candidate = raw.get("candidate")
        streams = raw.get("streams")
        ports = raw.get("open_ports")
        done, total = raw.get("done"), raw.get("total")
        unaccepted = raw.get("sign_ins_unaccepted")
        return cls(
            detect_id=str(raw.get("detect_id") or ""),
            running=raw.get("status") == "running",
            stage=str(raw.get("stage") or ""),
            done=done if isinstance(done, int) and not isinstance(done, bool) else 0,
            total=total if isinstance(total, int) and not isinstance(total, bool) else 0,
            message=str(raw.get("message") or ""),
            outcome=_text(raw.get("outcome")),
            method=_text(raw.get("method")),
            brand=_text(raw.get("brand")),
            open_ports=tuple(p for p in ports if _number(p)) if isinstance(ports, list) else (),
            onvif_device_url=_text(raw.get("onvif_device_url")),
            onvif_rejected=raw.get("onvif_rejected") is True,
            sign_ins_unaccepted=unaccepted
            if isinstance(unaccepted, int) and not isinstance(unaccepted, bool)
            else 0,
            candidate=Candidate.from_dict(candidate) if isinstance(candidate, dict) else None,
            streams=tuple(StreamChoice.from_dict(s) for s in streams if isinstance(s, dict))
            if isinstance(streams, list)
            else (),
            main_stream_id=_text(raw.get("main_stream_id")),
            sub_stream_id=_text(raw.get("sub_stream_id")),
            steps=_steps(raw.get("steps")),
            brand_id=_text(raw.get("brand_id")),
            auto_enable=AutoEnableOffer.from_dict(raw.get("auto_enable")),
            audio_codec=_text(raw.get("audio_codec")),
            audio_sample_rate=_number(raw.get("audio_sample_rate")),
            ptz_supported=_flag(raw.get("ptz_supported")),
        )

    def url_of(self, stream_id: str | None) -> str | None:
        """The URL of one of the streams found."""
        return next((s.url for s in self.streams if s.stream_id == stream_id), None)


def detect_outcome_text(status: DetectStatus) -> tuple[str, str]:
    """(tone, text) for the end of a stream check, in plain words."""
    ports = ", ".join(str(p) for p in status.open_ports)
    outcome = status.outcome
    if outcome == "found":
        if status.method == "onvif":
            text = "Found over ONVIF. Check the streams, then Add Camera."
        else:
            brand = f"{status.brand} addresses" if status.brand else "usual addresses"
            text = f"Found over RTSP ({brand}). Check the streams, then Add Camera."
        if status.candidate and status.candidate.state == "already_added":
            return "warning", f"{text} {status.candidate.status_text}."
        return "success", text
    if outcome in ("credentials_rejected", "sign_in_unconfirmed"):
        # The recorder says where it was refused and how often it was sent.
        return "error", status.message or "The camera did not accept that username and password."
    if outcome == "credentials_needed":
        return "warning", "The camera asks for a username and password."
    if outcome == "password_text_needed":
        return "warning", (
            "This camera only accepts a password sent unencrypted. Tick 'Allow sending the "
            "password unencrypted' if that is acceptable on this network, then Load Streams again."
        )
    if outcome == "unsupported_sign_in":
        return "error", (
            "The camera asks for a kind of sign-in NeuroWatch cannot answer. "
            "Enter its stream URL under Stream URLs."
        )
    if outcome == "no_rtsp_port":
        # The backend names the ports it tried.
        return "error", status.message or (
            "No RTSP port answered. Check the address, or enter the stream URL under Stream URLs."
        )
    if outcome == "no_stream_found":
        where = f" on port {ports}" if ports else ""
        return "warning", status.message or (
            f"RTSP answers{where}, but none of the usual stream addresses worked. "
            "Enter the stream URL under Stream URLs."
        )
    if outcome == "unreachable":
        return "error", (
            "The camera did not answer at that address. Check the address and that the "
            "camera is on."
        )
    if outcome == "timed_out":
        return "warning", (
            "The camera took too long to answer. Try again, or enter the stream URL under "
            "Stream URLs."
        )
    if outcome == "cancelled":
        return "muted", "Stopped."
    return "error", status.message or "The camera's streams could not be found."


#: Outcomes after which turning RTSP on may help.
AUTO_ENABLE_OUTCOMES = ("no_rtsp_port",)


def onvif_failure_may_fall_back(message: str) -> bool:
    """After a search pick's ONVIF read failed with ``message``: may the
    usual RTSP stream addresses be tried? Not when the camera refused or asked
    for the password (that would only spend more of its sign-in tries)."""
    lowered = message.lower()
    return not any(
        words in lowered
        for words in ("refused that username", "username and password", "not authorized")
    )


# ---------------------------------------------------------------------------
# Turning a camera's RTSP on (``camera.setup.*``)
# ---------------------------------------------------------------------------


@dataclass(frozen=True)
class SetupStatus:
    """A job turning a camera's local RTSP (and ONVIF) on. Never carries
    credentials."""

    setup_id: str
    running: bool
    brand: str
    label: str
    steps: tuple[ProgressStep, ...] = ()
    #: ``enabled``, ``already_enabled``, ``enabled_not_ready``,
    #: ``credentials_rejected``, ``sign_in_unconfirmed``,
    #: ``encryption_unavailable``, ``not_this_brand``, ``unsupported``,
    #: ``change_failed``, ``unreachable``, ``failed``, ``cancelled``, ``timed_out``.
    outcome: str | None = None
    message: str = ""
    hint: str | None = None
    rtsp_ready: bool = False
    rtsp_port: int | None = None
    sign_ins_unaccepted: int = 0

    @classmethod
    def from_dict(cls, raw: dict[str, object]) -> SetupStatus:
        unaccepted = raw.get("sign_ins_unaccepted")
        return cls(
            setup_id=str(raw.get("setup_id") or ""),
            running=raw.get("status") == "running",
            brand=str(raw.get("brand") or ""),
            label=str(raw.get("label") or raw.get("brand") or "camera"),
            steps=_steps(raw.get("steps")),
            outcome=_text(raw.get("outcome")),
            message=str(raw.get("message") or ""),
            hint=_text(raw.get("hint")),
            rtsp_ready=raw.get("rtsp_ready") is True,
            rtsp_port=_number(raw.get("rtsp_port")),
            sign_ins_unaccepted=unaccepted
            if isinstance(unaccepted, int) and not isinstance(unaccepted, bool)
            else 0,
        )

    @property
    def turned_on(self) -> bool:
        """RTSP is on (or was), so the streams can be loaded again."""
        return self.outcome in ("enabled", "already_enabled", "enabled_not_ready")


def setup_outcome_text(status: SetupStatus) -> tuple[str, str]:
    """(tone, text) for the end of a setup, in plain words."""
    outcome = status.outcome
    if outcome in ("enabled", "already_enabled"):
        return "success", status.message or "RTSP is on. Loading the streams…"
    if outcome == "enabled_not_ready":
        return "warning", status.message or (
            "The setting was changed, but the camera's RTSP port did not open yet. "
            "Load Streams again in a minute."
        )
    if outcome == "cancelled":
        return "muted", "Stopped."
    text = status.message or "RTSP could not be turned on."
    if status.hint and status.hint not in text:
        text = f"{text} {status.hint}"
    tone = "warning" if outcome in ("encryption_unavailable", "timed_out") else "error"
    return tone, text


# ---------------------------------------------------------------------------
# Typed searches: the same rules as the backend (``net::HostSet::parse``).
# ---------------------------------------------------------------------------

#: Most networks, ranges and addresses one search may list.
MAX_RANGE_PARTS = 64
_EXAMPLES = "Try 192.168.1.x, 192.168.1.0/24, 192.168.1.10-50 or 192.168.1.64."
_WILDCARDS = {"*", "x", "X"}


@dataclass(frozen=True)
class SearchRange:
    """What a typed search covers. ``spans`` are inclusive (first, last)
    address pairs, sorted and merged."""

    label: str
    spans: tuple[tuple[int, int], ...]

    @property
    def count(self) -> int:
        return sum(last - first + 1 for first, last in self.spans)

    @property
    def first(self) -> str:
        return str(ipaddress.IPv4Address(self.spans[0][0]))

    @property
    def last(self) -> str:
        return str(ipaddress.IPv4Address(self.spans[-1][1]))

    @property
    def single(self) -> str | None:
        """The address, when the search is one device."""
        return self.first if self.count == 1 else None

    @property
    def summary(self) -> str:
        """``Searches 192.168.1.1 – 192.168.1.254 · 254 addresses``."""
        if self.single:
            return f"Searches {self.single} only"
        if len(self.spans) == 1:
            return f"Searches {self.first} – {self.last} · {self.count} addresses"
        return (
            f"Searches {self.count} addresses in {len(self.spans)} ranges, "
            f"{self.first} – {self.last}"
        )


def _octet(text: str) -> int | None:
    if not text or len(text) > 3 or not text.isascii() or not text.isdigit():
        return None
    if len(text) > 1 and text.startswith("0"):
        return None
    value = int(text)
    return value if value <= 255 else None


def _address(text: str) -> int | None:
    parts = text.split(".")
    if len(parts) != 4:
        return None
    value = 0
    for part in parts:
        octet = _octet(part)
        if octet is None:
            return None
        value = value << 8 | octet
    return value


def _pieces(text: str) -> list[str]:
    text = text.replace("–", "-").replace("—", "-")
    text = re.sub(r"\s*-\s*", "-", text)
    return [piece for piece in re.split(r"[,;\s]+", text) if piece]


def _network(base: int, prefix: int) -> tuple[str, tuple[int, int], tuple[int, int]]:
    """(label, hosts, bounds) of the network of ``base``."""
    mask = (0xFFFFFFFF << (32 - prefix)) & 0xFFFFFFFF if prefix else 0
    first = base & mask
    last = first | (~mask & 0xFFFFFFFF)
    hosts = (first + 1, last - 1) if prefix <= 30 else (first, last)
    label = str(ipaddress.IPv4Address(first)) + ("" if prefix == 32 else f"/{prefix}")
    return label, hosts, (first, last)


def _part(piece: str) -> tuple[str, tuple[int, int], tuple[int, int]]:
    """(label, hosts, bounds) of one typed piece; ValueError says why not."""
    bad = ValueError(f"“{piece}” is not a network, range or address. {_EXAMPLES}")
    if "/" in piece:
        address, _, prefix = piece.partition("/")
        base = _address(address)
        if base is None or not prefix.isascii() or not prefix.isdigit() or len(prefix) > 2:
            raise bad
        if int(prefix) > 32:
            raise bad
        return _network(base, int(prefix))
    if "-" in piece:
        start_text, _, end_text = piece.partition("-")
        start = _address(start_text)
        if start is None:
            raise bad
        end = _address(end_text)
        if end is None:
            last = _octet(end_text)
            if last is None:
                raise bad
            end = (start & 0xFFFFFF00) | last
        if end < start:
            raise ValueError(
                f"“{piece}” ends before it starts. Put the lower address first, "
                "e.g. 192.168.1.10-50."
            )
        low, high = ipaddress.IPv4Address(start), ipaddress.IPv4Address(end)
        if start == end:
            label = str(low)
        elif start >> 8 == end >> 8:
            label = f"{low}-{end & 0xFF}"
        else:
            label = f"{low}-{high}"
        return label, (start, end), (start, end)
    octets = piece.split(".")
    if len(octets) == 3 or (len(octets) == 4 and (octets[3] in _WILDCARDS or octets[3] == "0")):
        values = [_octet(o) for o in octets[:3]]
        if any(v is None for v in values):
            raise bad
        first, second, third = (v or 0 for v in values)
        return _network(first << 24 | second << 16 | third << 8, 24)
    base = _address(piece)
    if base is None:
        raise bad
    return _network(base, 32)


def _special(value: int) -> bool:
    address = ipaddress.IPv4Address(value)
    return (
        address.is_loopback
        or address.is_multicast
        or address.is_unspecified
        or value == 0xFFFFFFFF
        or address.is_link_local
        or value >= 0xF0000000
    )


def parse_range(text: str) -> SearchRange:
    """A typed search: networks (``192.168.1.0/24``, ``192.168.1``,
    ``192.168.1.x``), ranges (``192.168.1.10-50``) and addresses, separated
    by commas. ValueError says what is wrong, as the backend would."""
    pieces = _pieces(text)
    if not pieces:
        raise ValueError(
            "Enter a network, range or address to search, e.g. 192.168.1.x or 192.168.1.10-50."
        )
    if len(pieces) > MAX_RANGE_PARTS:
        raise ValueError(
            f"Enter at most {MAX_RANGE_PARTS} networks, ranges or addresses at a time."
        )
    parts = [_part(piece) for piece in pieces]
    spans: list[tuple[int, int]] = []
    for first, last in sorted(hosts for _label, hosts, _bounds in parts):
        if spans and first <= spans[-1][1] + 1:
            spans[-1] = (spans[-1][0], max(spans[-1][1], last))
        else:
            spans.append((first, last))
    labels = [label for label, _hosts, _bounds in parts]
    shown = labels[:4] + ([f"and {len(labels) - 4} more"] if len(labels) > 4 else [])
    found = SearchRange(label=", ".join(shown), spans=tuple(spans))
    if found.count > MAX_SCAN_ADDRESSES:
        raise ValueError(
            f"{found.label} covers {found.count} addresses; a search covers at most "
            f"{MAX_SCAN_ADDRESSES} (for example 192.168.1.x, or a /22). Search a smaller range."
        )
    for label, _hosts, bounds in parts:
        if any(_special(v) for v in bounds):
            raise ValueError(f"{label} cannot be searched: it is not a camera network")
    return found


def check_range(text: str) -> str | None:
    """Why ``text`` cannot be searched, or None. The backend checks again."""
    try:
        parse_range(text)
    except ValueError as e:
        return str(e)
    return None


def widen_to_network(address: str) -> str:
    """``192.168.1.64`` → ``192.168.1.x``: the network a lone camera is on."""
    return address.rsplit(".", 1)[0] + ".x"


@dataclass(frozen=True)
class RangeSuggestion:
    """A one-click search: ``text`` goes in the box, ``label`` on the chip."""

    text: str
    label: str
    tooltip: str


#: Where cameras sit out of the box (before anyone gives them an address).
FACTORY_NETWORKS = (
    RangeSuggestion(
        "192.168.1.x",
        "192.168.1.x",
        "Factory network of Hikvision (192.168.1.64) and Dahua (192.168.1.108) cameras",
    ),
    RangeSuggestion("192.168.0.x", "192.168.0.x", "A common factory and home-router network"),
)


def range_suggestions(interfaces: list[dict]) -> list[RangeSuggestion]:
    """Chips for the recorder's own networks, then common camera factory
    networks, each network once."""
    found: list[RangeSuggestion] = []
    seen: set[str] = set()
    for iface in interfaces:
        cidr, address = iface.get("cidr"), iface.get("address")
        if not isinstance(cidr, str) or not isinstance(address, str):
            continue
        try:
            network = ipaddress.IPv4Network(cidr, strict=False)
        except ValueError:
            continue
        if network.prefixlen >= 24 or network.num_addresses > MAX_SCAN_ADDRESSES + 2:
            # Small enough as it is, or too big: the /24 around the recorder.
            text = widen_to_network(address) if network.prefixlen <= 24 else cidr
        else:
            text = cidr
        if text in seen:
            continue
        seen.add(text)
        name = str(iface.get("name") or "")
        tooltip = f"This recorder's network ({name})" if name else "This recorder's network"
        factory = next((f for f in FACTORY_NETWORKS if f.text == text), None)
        if factory is not None:
            tooltip = f"{tooltip}. {factory.tooltip}"
        found.append(RangeSuggestion(text, text, tooltip))
    for factory in FACTORY_NETWORKS:
        if factory.text not in seen:
            seen.add(factory.text)
            found.append(factory)
    return found


def discovered_streams(choices: list[StreamChoice]) -> list[CameraStream]:
    """The camera's stream list: highest resolution first, as most NVRs number them."""
    with_url = [c for c in choices if c.url]
    ordered = sorted(with_url, key=lambda c: -c.pixels)
    return [
        CameraStream(
            id=str(index + 1), url=c.url or "", name=c.name, width=c.width, height=c.height
        )
        for index, c in enumerate(ordered)
    ]
