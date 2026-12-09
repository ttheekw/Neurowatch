"""The visible watermark on exported clips and snapshots.

The recorder burns it in (backend ``export::watermark``); this module only
reads and writes its settings: the recorder's default in
``config["exports"]["watermark"]`` and each camera's ``watermark`` choice.
"""

from __future__ import annotations

from dataclasses import dataclass
from typing import Any

#: Corners, as the recorder names them, with their labels.
POSITIONS: tuple[tuple[str, str], ...] = (
    ("top-left", "Top left"),
    ("top-right", "Top right"),
    ("bottom-left", "Bottom left"),
    ("bottom-right", "Bottom right"),
)
DEFAULT_POSITION = "top-right"
MIN_OPACITY = 10
MAX_OPACITY = 100
DEFAULT_OPACITY = 80

#: A camera's choices: the recorder's setting, always, or never.
INHERIT = "inherit"
CAMERA_MODES: tuple[str, ...] = (INHERIT, "on", "off")

#: What the export window says about a watermarked clip.
EXPORT_NOTE = (
    "Watermarked: the camera name, recording time, site, your user name and the "
    "export time are burned into the picture."
)


@dataclass(frozen=True)
class WatermarkSettings:
    """The recorder's watermark setting, the default for every camera."""

    enabled: bool = False
    position: str = DEFAULT_POSITION
    opacity: int = DEFAULT_OPACITY

    @classmethod
    def from_config(cls, config: dict[str, Any] | None) -> WatermarkSettings:
        """From a ``config.get`` result; the default for an older recorder."""
        exports = (config or {}).get("exports")
        raw = exports.get("watermark") if isinstance(exports, dict) else None
        if not isinstance(raw, dict):
            return cls()
        positions = {key for key, _ in POSITIONS}
        position = raw.get("position")
        opacity = raw.get("opacity")
        return cls(
            enabled=raw.get("enabled") is True,
            position=position if position in positions else DEFAULT_POSITION,
            opacity=(
                max(MIN_OPACITY, min(MAX_OPACITY, opacity))
                if isinstance(opacity, int) and not isinstance(opacity, bool)
                else DEFAULT_OPACITY
            ),
        )

    def to_json(self) -> dict[str, Any]:
        return {"enabled": self.enabled, "position": self.position, "opacity": self.opacity}


def has_setting(config: dict[str, Any] | None) -> bool:
    """Whether the recorder knows the watermark (an older one does not)."""
    exports = (config or {}).get("exports")
    return isinstance(exports, dict) and isinstance(exports.get("watermark"), dict)


def camera_mode(value: object) -> str:
    """A camera's ``watermark`` as sent by the recorder; unknown: inherit."""
    return value if isinstance(value, str) and value in CAMERA_MODES else INHERIT


def watermarked(mode: str, recorder_enabled: bool) -> bool:
    """Whether a camera with choice ``mode`` is exported with the watermark."""
    if mode == "on":
        return True
    if mode == "off":
        return False
    return recorder_enabled


def camera_mode_label(mode: str, recorder_enabled: bool) -> str:
    """The camera dialog's text for ``mode``."""
    if mode == "on":
        return "Always"
    if mode == "off":
        return "Never"
    state = "on" if recorder_enabled else "off"
    return f"Recorder setting (now {state})"
