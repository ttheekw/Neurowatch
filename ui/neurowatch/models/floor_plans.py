"""Floor plans: an image of a site with cameras placed on it.

The recorder stores them (``floor_plans.*``); this module holds the plain data
the Floor plans tab works with, and the limits the recorder applies, so the
app can refuse a file before sending it.
"""

from __future__ import annotations

from dataclasses import dataclass, field
from typing import Any

#: The recorder's limits (``crates/nw-backend/src/floor_plans.rs``).
MAX_IMAGE_BYTES = 5 * 1024 * 1024
MAX_NAME_CHARS = 80
MAX_MARKERS = 256
#: How large a plan's cameras are drawn, in percent of the normal size.
MIN_CAMERA_SIZE, MAX_CAMERA_SIZE, NORMAL_CAMERA_SIZE = 40, 300, 100

#: Directions a camera can face, as (label, degrees clockwise from up).
DIRECTIONS: tuple[tuple[str, int], ...] = (
    ("Up", 0),
    ("Up right", 45),
    ("Right", 90),
    ("Down right", 135),
    ("Down", 180),
    ("Down left", 225),
    ("Left", 270),
    ("Up left", 315),
)

#: Camera states drawn as online, starting, or not working.
ONLINE_STATES = frozenset({"streaming", "recording_ready"})
STARTING_STATES = frozenset({"connecting", "reconnecting", "starting"})

#: The recorder does not know ``floor_plans.*`` (JSON-RPC "method not found").
METHOD_NOT_FOUND = -32601
OLDER_RECORDER = "This recorder does not have floor plans yet. Update it to use them."
SIZE_NOT_KEPT = "This recorder cannot keep a camera size yet. Update it to use this."


@dataclass
class PlanMarker:
    """A camera on a plan at a fraction of the image's width and height."""

    camera_id: str
    x: float
    y: float
    angle: int | None = None

    @classmethod
    def from_dict(cls, raw: dict[str, Any]) -> PlanMarker | None:
        camera_id = raw.get("camera_id")
        x, y = raw.get("x"), raw.get("y")
        if not isinstance(camera_id, str) or not camera_id:
            return None
        if not isinstance(x, (int, float)) or not isinstance(y, (int, float)):
            return None
        angle = raw.get("angle")
        return cls(
            camera_id=camera_id,
            x=clamp(float(x)),
            y=clamp(float(y)),
            angle=int(angle) % 360 if isinstance(angle, int) else None,
        )

    def to_params(self) -> dict[str, Any]:
        params: dict[str, Any] = {
            "camera_id": self.camera_id,
            "x": round(clamp(self.x), 4),
            "y": round(clamp(self.y), 4),
        }
        if self.angle is not None:
            params["angle"] = int(self.angle) % 360
        return params


@dataclass
class FloorPlan:
    id: str
    name: str
    width: int
    height: int
    image_bytes: int
    markers: list[PlanMarker] = field(default_factory=list)
    #: How large this plan's cameras are drawn, in percent.
    camera_size: int = NORMAL_CAMERA_SIZE

    @classmethod
    def from_dict(cls, raw: dict[str, Any]) -> FloorPlan | None:
        plan_id, name = raw.get("id"), raw.get("name")
        raw_image = raw.get("image")
        image: dict[str, Any] = raw_image if isinstance(raw_image, dict) else {}
        if not isinstance(plan_id, str) or not plan_id or not isinstance(name, str):
            return None
        markers = [
            marker
            for item in raw.get("markers") or []
            if isinstance(item, dict) and (marker := PlanMarker.from_dict(item)) is not None
        ]
        return cls(
            id=plan_id,
            name=name,
            width=_int(image.get("width")),
            height=_int(image.get("height")),
            image_bytes=_int(image.get("bytes")),
            markers=markers,
            camera_size=clamp_camera_size(raw.get("camera_size")),
        )

    @property
    def image_key(self) -> tuple[str, int, int, int]:
        """Changes when the plan's image does (cache key)."""
        return (self.id, self.width, self.height, self.image_bytes)

    def marker(self, camera_id: str) -> PlanMarker | None:
        return next((m for m in self.markers if m.camera_id == camera_id), None)


def _int(value: object) -> int:
    return int(value) if isinstance(value, (int, float)) else 0


def clamp_camera_size(value: object) -> int:
    """A plan's camera size inside what can be shown (none stored: normal)."""
    size = _int(value) or NORMAL_CAMERA_SIZE
    return min(MAX_CAMERA_SIZE, max(MIN_CAMERA_SIZE, size))


def clamp(value: float) -> float:
    """A fraction kept inside the image (0 to 1)."""
    if value != value:  # NaN
        return 0.5
    return min(1.0, max(0.0, value))


def plans_from_result(result: object) -> list[FloorPlan]:
    """``floor_plans.list``'s plans."""
    raw = result.get("plans") if isinstance(result, dict) else None
    return [
        plan
        for item in raw or []
        if isinstance(item, dict) and (plan := FloorPlan.from_dict(item)) is not None
    ]


def markers_params(markers: list[PlanMarker], known: set[str]) -> list[dict[str, Any]]:
    """``floor_plans.update``'s markers: only cameras this app knows of (a
    camera removed meanwhile would be refused)."""
    return [marker.to_params() for marker in markers if marker.camera_id in known]


def check_image_file(size: int) -> str | None:
    """Why a file of ``size`` bytes cannot be a plan, or None."""
    if size <= 0:
        return "The file is empty."
    if size > MAX_IMAGE_BYTES:
        return f"The image is larger than {MAX_IMAGE_BYTES // (1024 * 1024)} MB."
    return None


def check_name(name: str) -> str | None:
    """Why ``name`` cannot name a plan, or None."""
    name = name.strip()
    if not name:
        return "Give the floor plan a name."
    if len(name) > MAX_NAME_CHARS:
        return f"A floor plan's name is at most {MAX_NAME_CHARS} characters."
    return None


def marker_state(status: str | None) -> str:
    """``online``, ``starting``, ``offline`` or ``unknown`` for a camera state."""
    if status is None or status == "":
        return "unknown"
    if status in ONLINE_STATES:
        return "online"
    if status in STARTING_STATES:
        return "starting"
    return "offline"
