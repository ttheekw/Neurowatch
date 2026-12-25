"""Camera configuration model."""

from __future__ import annotations

import copy
import uuid
from dataclasses import asdict, dataclass, field
from typing import Any

from neurowatch.models.privacy import valid_masks
from neurowatch.models.watermark import camera_mode


def connection_status(state: str) -> str:
    """Map pipeline readiness to connectivity without changing the IPC contract.

    recording_ready means a streaming pipeline opened its recording segment;
    recording.status_all remains responsible for the separate recording badge.
    """
    return "streaming" if state == "recording_ready" else state


HARDWARE_FIELDS = ("mac", "serial", "manufacturer", "model")


def hardware_identity(value: object) -> dict[str, str] | None:
    """The text fields of a backend ``HardwareIdentity``, or None when empty."""
    if not isinstance(value, dict):
        return None
    found = {
        key: value[key].strip()
        for key in HARDWARE_FIELDS
        if isinstance(value.get(key), str) and value[key].strip()
    }
    return found or None


@dataclass
class WallPosition:
    """Top-left cell of a camera's wall tile, and the cells it covers."""

    page: int = 0
    row: int = 0
    col: int = 0
    row_span: int = 1
    col_span: int = 1


@dataclass
class LocalRecordingDest:
    enabled: bool = False
    storage_path: str | None = None
    quota_gb: int | None = None


@dataclass
class CameraRecordingConfig:
    schedule: str | None = None
    local: LocalRecordingDest = field(default_factory=LocalRecordingDest)
    mode: str | None = None
    weekly_rules: list[dict] | None = None
    event_pre_sec: int | None = None
    event_post_sec: int | None = None
    non_event_keep_hours: int | None = None


MAIN_STREAM = "main"
SUB_STREAM = "sub"


@dataclass
class CameraStream:
    """One selectable video stream of a camera (an ONVIF profile or a URL).

    ``id`` is ``"1"``, ``"2"``, … in list order, never a role name.
    """

    id: str
    url: str
    name: str = ""
    width: int | None = None
    height: int | None = None

    @property
    def pixels(self) -> int:
        return (self.width or 0) * (self.height or 0)

    def label(self) -> str:
        """Menu text such as ``Stream 2 · 640×360 · SubStream``."""
        parts = [f"Stream {self.id}"]
        if self.width and self.height:
            parts.append(f"{self.width}×{self.height}")
        if self.name:
            parts.append(self.name)
        return " · ".join(parts)


@dataclass
class DiscoveryIdentity:
    """How a camera was found by a network search (backend `DiscoveryIdentity`).

    Kept so later searches show the camera as already added; ``source`` is the
    ONVIF profile token, which tells an NVR's channels apart.
    """

    endpoint_reference: str
    source: str | None = None


@dataclass
class CameraConfig:
    id: str = field(default_factory=lambda: str(uuid.uuid4()))
    name: str = ""
    url: str = ""
    sub_url: str = ""
    username: str = ""
    # Only ever a password typed for this request: the recorder never sends a
    # saved one back (``has_password`` says whether there is one). Left out
    # of updates when empty, so the recorder keeps the saved password; it is
    # cleared with the username.
    password_b64: str = ""
    # Whether the recorder has a password saved for this camera (in its login
    # fields or, for older cameras, in a stream URL). Never sent back.
    has_password: bool = False
    transport: str = "tcp"
    protocol: str = "auto"
    notes: str = ""
    wall_position: WallPosition | None = None
    recording: CameraRecordingConfig = field(default_factory=CameraRecordingConfig)
    # Every stream the camera offers. ``url`` stays the highest-resolution
    # stream (recorded, single-view default), ``sub_url`` the grid default.
    streams: list[CameraStream] = field(default_factory=list)
    # Absent for cameras entered by hand.
    discovery: DiscoveryIdentity | None = None
    # Motion settings (``motion.configure``) and the camera's ONVIF service,
    # kept as the backend sent them so an edit never drops them. Empty / None:
    # left out of updates, so the backend keeps what it has.
    motion: dict[str, Any] = field(default_factory=dict)
    onvif: dict[str, Any] | None = None
    # Export and snapshot watermark: "inherit" (the recorder's setting),
    # "on" or "off". Always sent, so choosing "inherit" again takes effect.
    watermark: str = "inherit"
    # Streams the recorder keeps decoding for analytics plugins whether or not
    # a desktop shows them: "main", "sub" or a stream id.
    always_decode: list[str] = field(default_factory=list)
    # Areas blacked out of everything the recorder shows and records
    # (``models.privacy``). Sent only once edited (``privacy_masks_edited``):
    # a copy of the camera from before another change never undoes it.
    privacy_masks: list[dict[str, Any]] = field(default_factory=list)
    privacy_masks_edited: bool = False
    # rtsps:// certificate trust (``models.certificate``): ``pinned_sha256``
    # as the backend saved it, and ``skip_check``. Empty: left out of updates.
    tls: dict[str, Any] = field(default_factory=dict)
    # Follow the camera to a new address on its own when its hardware
    # identity is found there (``models.camera_move``). Off: the recorder
    # asks first. Always sent, so turning it off takes effect.
    auto_follow_ip: bool = False
    # Serial number and MAC address the camera was recognised by (backend
    # ``HardwareIdentity``). Sent only when adding a camera found by a search;
    # the recorder keeps its own copy on later updates.
    hardware: dict[str, str] | None = None

    def stream_options(self) -> list[CameraStream]:
        """Streams a viewer may pick; main and sub for a camera without a list."""
        if self.streams:
            return list(self.streams)
        options = [CameraStream(id="1", url=self.url, name="Main")]
        if self.sub_url:
            options.append(CameraStream(id="2", url=self.sub_url, name="Sub"))
        return options

    @property
    def tile_span(self) -> tuple[int, int]:
        """(rows, cols) of grid cells this camera's wall tile covers."""
        wp = self.wall_position
        if wp is None:
            return (1, 1)
        return (max(1, int(wp.row_span)), max(1, int(wp.col_span)))

    def set_tile_span(self, span: tuple[int, int]) -> None:
        if self.wall_position is None:
            self.wall_position = WallPosition()
        self.wall_position.row_span, self.wall_position.col_span = span

    def to_dict(self) -> dict:
        d = asdict(self)
        d.pop("has_password")
        if not d.get("password_b64"):
            d.pop("password_b64", None)
        for key in (
            "mode",
            "weekly_rules",
            "event_pre_sec",
            "event_post_sec",
            "non_event_keep_hours",
        ):
            if d["recording"].get(key) is None:
                d["recording"].pop(key, None)
        if d.get("discovery") is None:
            d.pop("discovery", None)
        if not d.get("motion"):
            d.pop("motion", None)
        if d.get("onvif") is None:
            d.pop("onvif", None)
        if not d.pop("privacy_masks_edited"):
            d.pop("privacy_masks", None)
        if not d.get("tls"):
            d.pop("tls", None)
        if not d.get("hardware"):
            d.pop("hardware", None)
        d["auto_follow_ip"] = bool(d.get("auto_follow_ip"))
        return d

    @classmethod
    def from_dict(cls, d: dict) -> CameraConfig:
        data = dict(d)
        wp = data.pop("wall_position", None)
        rec = data.pop("recording", None)
        streams = data.pop("streams", None)
        discovery = data.pop("discovery", None)
        motion = data.pop("motion", None)
        onvif = data.pop("onvif", None)
        tls = data.pop("tls", None)
        watermark = data.pop("watermark", None)
        hardware = data.pop("hardware", None)
        auto_follow = data.pop("auto_follow_ip", None)
        obj = cls(**{k: v for k, v in data.items() if k in cls.__dataclass_fields__})
        obj.watermark = camera_mode(watermark)
        obj.auto_follow_ip = auto_follow is True
        obj.hardware = hardware_identity(hardware)
        if isinstance(motion, dict):
            obj.motion = copy.deepcopy(motion)
        if isinstance(onvif, dict):
            obj.onvif = dict(onvif)
        obj.privacy_masks = valid_masks(d.get("privacy_masks"))
        obj.privacy_masks_edited = False
        if isinstance(tls, dict):
            obj.tls = dict(tls)
        always = d.get("always_decode")
        obj.always_decode = (
            [item for item in always if isinstance(item, str)] if isinstance(always, list) else []
        )
        if isinstance(wp, dict):
            fields = WallPosition.__dataclass_fields__
            obj.wall_position = WallPosition(**{k: v for k, v in wp.items() if k in fields})
        if isinstance(discovery, dict) and isinstance(discovery.get("endpoint_reference"), str):
            source = discovery.get("source")
            obj.discovery = DiscoveryIdentity(
                endpoint_reference=discovery["endpoint_reference"],
                source=source if isinstance(source, str) else None,
            )
        if isinstance(streams, list):
            obj.streams = [
                CameraStream(
                    id=str(item.get("id", index + 1)),
                    url=str(item.get("url", "")),
                    name=str(item.get("name") or ""),
                    width=item.get("width"),
                    height=item.get("height"),
                )
                for index, item in enumerate(streams)
                if isinstance(item, dict) and item.get("url")
            ]
        if isinstance(rec, dict):
            # Support both new nested format and old flat format (migration)
            local_d = rec.get("local") or {}
            if not local_d and ("enabled" in rec or "storage_path" in rec):
                local_d = {
                    "enabled": rec.get("enabled", False),
                    "storage_path": rec.get("storage_path"),
                    "quota_gb": rec.get("quota_gb"),
                }
            # A legacy config/RPC payload may still carry a "s3" object from
            # the removed direct-S3 feature; it is intentionally discarded
            # here rather than round-tripped, so its credentials are never
            # persisted back to disk.
            obj.recording = CameraRecordingConfig(
                schedule=rec.get("schedule"),
                mode=rec.get("mode"),
                weekly_rules=rec.get("weekly_rules"),
                event_pre_sec=rec.get("event_pre_sec"),
                event_post_sec=rec.get("event_post_sec"),
                non_event_keep_hours=rec.get("non_event_keep_hours"),
                local=LocalRecordingDest(
                    enabled=local_d.get("enabled", False),
                    storage_path=local_d.get("storage_path"),
                    quota_gb=local_d.get("quota_gb"),
                ),
            )
        return obj
