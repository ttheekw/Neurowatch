"""The recorder's camera limit, as it reports it (``system.status``).

Every NeuroWatch build is the same. The limit comes from the license at run
time: the Free tier adds up to 16 cameras (free forever), a license 32, 64,
96, 128 or 256 (``models.license``). Only adding cameras is limited: cameras
already configured keep running, except 14 days after a trial ended: those
over the limit then stop. Stopped cameras, and those an older free version
held back, are listed (``cameras_over_limit``) and run again when the limit
leaves room. No Qt here.
"""

from __future__ import annotations

from dataclasses import dataclass, field
from typing import Any

from neurowatch.models.license import (
    FREE_CAMERA_LIMIT,
    PRICING_SUMMARY,
    PRICING_URL,
    license_menu_text,
    stop_text,
)

#: JSON-RPC error code of ``camera.add`` refused by the camera limit.
CAMERA_LIMIT_REACHED = -32010


@dataclass(frozen=True)
class Edition:
    """The recorder's camera limit, its license, and the cameras held back."""

    edition: str = "free"  # free or licensed
    camera_limit: int = FREE_CAMERA_LIMIT
    over_limit: tuple[str, ...] = field(default_factory=tuple)  # camera names
    pricing_url: str = PRICING_URL
    license_status: str = "free"  # free, active, expired (a trial that ended) or invalid
    license_tier: int | None = None
    license_warning: str = ""
    # The installed license's kind (paid or trial; empty without one), a
    # trial's whole days left and whether it has ended. Older recorders do
    # not send them.
    license_kind: str = ""
    license_days_remaining: int | None = None
    license_is_expired: bool = False
    #: ``(id, name)`` of the held cameras: their recordings stay viewable.
    held: tuple[tuple[str, str], ...] = ()
    #: ``24 cameras stop recording on 6 Feb 2027`` after a trial; else empty.
    trial_stop: str = ""

    @classmethod
    def from_status(cls, status: object) -> Edition:
        if not isinstance(status, dict):
            return cls()
        limit = status.get("camera_limit")
        held = status.get("cameras_over_limit")
        names = tuple(
            str(c.get("name") or c.get("id") or "")
            for c in (held if isinstance(held, list) else [])
            if isinstance(c, dict)
        )
        ids = tuple(
            (str(c["id"]), str(c.get("name") or c["id"]))
            for c in (held if isinstance(held, list) else [])
            if isinstance(c, dict) and c.get("id")
        )
        stop = status.get("license_trial_stop")
        stopping = stop.get("cameras") if isinstance(stop, dict) else None
        url = status.get("pricing_url")
        if not (isinstance(url, str) and url.startswith("https://")):
            url = PRICING_URL
        tier = status.get("license_tier")
        warning = status.get("license_warning")
        kind = status.get("license_kind")
        days = status.get("license_days_remaining")
        return cls(
            edition=str(status.get("edition") or "free"),
            camera_limit=limit if isinstance(limit, int) and limit > 0 else FREE_CAMERA_LIMIT,
            over_limit=names,
            pricing_url=url,
            license_status=str(status.get("license_status") or "free"),
            license_tier=tier if isinstance(tier, int) else None,
            license_warning=warning if isinstance(warning, str) else "",
            license_kind=kind if kind in ("paid", "trial") else "",
            license_days_remaining=(
                days if isinstance(days, int) and not isinstance(days, bool) and days >= 0 else None
            ),
            license_is_expired=status.get("license_is_expired") is True,
            held=ids,
            trial_stop=(
                stop_text(stopping, str(stop.get("stops_at") or ""))
                if isinstance(stop, dict) and isinstance(stopping, int) and stopping > 0
                else ""
            ),
        )

    @property
    def menu_text(self) -> str:
        """The ≡ menu's license line (``models.license.license_menu_text``)."""
        return license_menu_text(
            self.license_status,
            self.license_tier,
            self.license_kind,
            self.license_days_remaining,
            self.license_is_expired,
        )

    @property
    def notice(self) -> str:
        """Status-bar text while cameras are held back or will be, or the
        license file has a problem; empty otherwise."""
        if self.trial_stop:
            return f"Trial ended: {self.trial_stop}"
        count = len(self.over_limit)
        if count:
            noun = "camera" if count == 1 else "cameras"
            return f"{count} {noun} not running (camera limit: {self.camera_limit})"
        if self.license_status == "invalid":
            return "License problem: see Settings → License"
        if self.license_status == "expired":
            return "Trial ended: see Settings → License"
        return ""

    @property
    def notice_detail(self) -> str:
        if self.trial_stop:
            return (
                f"Your trial has ended. {self.trial_stop} because they are over your camera "
                "limit. Settings → License names them. Add a license to keep them recording; "
                f"their settings and recordings are kept either way.\n{PRICING_SUMMARY}\n"
                "Click to see the license tiers."
            )
        if self.over_limit:
            return (
                f"This recorder's license adds up to {self.camera_limit} cameras. "
                f"Not running: {', '.join(self.over_limit)}. They are kept as they are and "
                "run again when you remove other cameras or activate a larger license "
                "(Settings → License).\n"
                f"{PRICING_SUMMARY}\nClick to see the license tiers."
            )
        if self.license_status == "invalid":
            return (
                f"{self.license_warning}\nEvery camera keeps running and recording. "
                "Open Settings → License to fix it."
            ).strip()
        if self.license_status == "expired":
            return (
                "The trial license has ended. Every camera keeps viewing and recording; "
                f"new cameras can be added up to the Free tier ({FREE_CAMERA_LIMIT} cameras) "
                "until a license key for your camera tier is entered in Settings → License."
            )
        return ""


def limit_message(data: Any) -> str:
    """What to tell someone whose new camera was refused by the limit."""
    limit = data.get("camera_limit") if isinstance(data, dict) else None
    limit_text = f"{limit} cameras" if isinstance(limit, int) else "its camera limit"
    return (
        f"This recorder's license adds up to {limit_text}. Cameras already added keep "
        "running. To add more, remove a camera or activate a larger license in "
        f"Settings → License.\n{PRICING_SUMMARY}"
    )
