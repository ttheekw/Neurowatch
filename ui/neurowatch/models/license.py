"""The recorder's license, as ``license.status`` reports it. No Qt here.

Every NeuroWatch build is the same. Without a license the recorder is the
Free tier (16 cameras, free forever); a license raises how many cameras can be
added to its tier. A license never stops a camera: a recorder with more
cameras than its tier keeps them all running (grandfathered).
"""

from __future__ import annotations

from dataclasses import dataclass, field
from typing import Any

FREE_CAMERA_LIMIT = 16
PRICING_URL = "https://neurowatch.app/pricing"
SALES_EMAIL = "hello@neurowatch.app"

#: The paid tiers: cameras and price in US dollars.
TIERS: tuple[tuple[int, int], ...] = ((32, 99), (64, 299), (96, 499), (128, 699), (256, 999))
PAID_TIERS: tuple[int, ...] = tuple(cameras for cameras, _price in TIERS)

#: The tiers in one line, for hints and refusals.
PRICING_SUMMARY = (
    f"Free forever for up to {FREE_CAMERA_LIMIT} cameras. Licenses: "
    + ", ".join(f"{cameras} cameras ${price}" for cameras, price in TIERS)
    + f". More than 256 cameras: contact sales ({SALES_EMAIL})."
)

#: Shown before removing a license.
REMOVE_CONFIRMATION = (
    "Remove the license from this recorder?\n\n"
    "Removing a license never stops or removes a camera: every camera keeps "
    f"running and recording. Only new cameras are limited to the Free tier "
    f"({FREE_CAMERA_LIMIT} cameras) until a license is activated again."
)


def tier_label(tier: int | None) -> str:
    """``Free — 16 cameras`` or ``64 Cameras``."""
    if tier is None or tier not in PAID_TIERS:
        return f"Free — {FREE_CAMERA_LIMIT} cameras"
    return f"{tier} Cameras"


def _int(value: object) -> int | None:
    return value if isinstance(value, int) and not isinstance(value, bool) else None


def _text(value: object) -> str:
    return value if isinstance(value, str) else ""


@dataclass(frozen=True)
class LicenseStatus:
    """``license.status``: the tier, the cameras against its limit, and
    anything to warn about."""

    status: str = "free"  # free, active or invalid
    tier: int | None = None
    max_cameras: int = FREE_CAMERA_LIMIT
    camera_count: int = 0
    grandfathered: bool = False
    machine_id: str = ""
    license_id: str = ""
    activation_id: str = ""
    mode: str = ""  # online or offline
    serial: int | None = None
    issued_at: str = ""
    warning: str = ""
    pricing_url: str = PRICING_URL
    paid_tiers: tuple[int, ...] = field(default=PAID_TIERS)

    @classmethod
    def from_json(cls, raw: object) -> LicenseStatus:
        if not isinstance(raw, dict):
            return cls()
        status = _text(raw.get("status"))
        url = _text(raw.get("pricing_url"))
        tiers = raw.get("paid_tiers")
        max_cameras = _int(raw.get("max_cameras"))
        return cls(
            status=status if status in ("free", "active", "invalid") else "free",
            tier=_int(raw.get("tier")),
            max_cameras=max_cameras if max_cameras and max_cameras > 0 else FREE_CAMERA_LIMIT,
            camera_count=_int(raw.get("camera_count")) or 0,
            grandfathered=raw.get("grandfathered") is True,
            machine_id=_text(raw.get("machine_id")),
            license_id=_text(raw.get("license_id")),
            activation_id=_text(raw.get("activation_id")),
            mode=_text(raw.get("mode")),
            serial=_int(raw.get("serial")),
            issued_at=_text(raw.get("issued_at")),
            warning=_text(raw.get("warning")),
            pricing_url=url if url.startswith("https://") else PRICING_URL,
            paid_tiers=(
                tuple(t for t in tiers if _int(t)) if isinstance(tiers, list) else PAID_TIERS
            ),
        )

    @property
    def licensed(self) -> bool:
        return self.status == "active" and self.tier is not None

    @property
    def tier_text(self) -> str:
        return tier_label(self.tier if self.licensed else None)

    @property
    def cameras_text(self) -> str:
        return f"{self.camera_count} of {self.max_cameras} cameras"

    @property
    def mode_text(self) -> str:
        return {"online": "Online", "offline": "Offline"}.get(self.mode, "—")

    @property
    def status_text(self) -> str:
        return {
            "active": "Active",
            "invalid": "License problem (Free tier applies to new cameras)",
        }.get(self.status, "Free")

    @property
    def banner(self) -> str:
        """The warning shown above the page; empty when all is well."""
        return self.warning


def activation_params(key: str, portal_url: str | None = None) -> dict[str, Any]:
    """``license.activate_online``'s parameters."""
    params: dict[str, Any] = {"key": key.strip()}
    if portal_url and portal_url.strip():
        params["portal_url"] = portal_url.strip()
    return params


def clean_token(text: str) -> str:
    """A pasted or loaded license, without surrounding space or line breaks
    inside it (mail programs wrap long lines)."""
    return "".join(text.split())
