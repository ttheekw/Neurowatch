"""The recorder's license, as ``license.status`` reports it. No Qt here.

Every NeuroWatch build is the same. Without a license the recorder is the
Free tier (16 cameras, free forever); a license raises how many cameras can be
added to its tier. A license is paid (it never ends) or a signed trial with an
end date; once a trial ends, new cameras are limited to the Free tier again.
A license never stops a camera: a recorder with more cameras than its tier
keeps them all running (grandfathered). The one exception is a trial: 14 days
after it ends, cameras over the limit stop (``trial_stop``).
"""

from __future__ import annotations

from dataclasses import dataclass, field
from datetime import UTC, datetime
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


#: The banner of Settings → License once a signed trial has ended.
TRIAL_ENDED_BANNER = (
    "Your trial has ended. Existing cameras keep viewing and recording. New cameras "
    f"can be added up to the Free tier ({FREE_CAMERA_LIMIT} cameras) until a license key "
    "for your camera tier is entered. Choose Buy or Upgrade… to get one."
)


#: Shown before removing a trial license.
REMOVE_TRIAL_CONFIRMATION = (
    "Remove the trial license from this recorder?\n\n"
    "No camera stops now, but new cameras are limited to the Free tier "
    f"({FREE_CAMERA_LIMIT} cameras) at once. Removing the license does not cancel the end of "
    "the trial: 14 days after it, cameras over your camera limit stop recording unless you "
    "add a license."
)

#: What an activated trial leads to, said when it starts.
TRIAL_END_NOTE = (
    "After it ends, cameras you added over your camera limit keep recording for 14 more days, "
    "then stop until you add a license."
)


def tier_label(tier: int | None) -> str:
    """``Free — 16 cameras`` or ``64 Cameras``."""
    if tier is None or tier not in PAID_TIERS:
        return f"Free — {FREE_CAMERA_LIMIT} cameras"
    return f"{tier} Cameras"


#: The ≡ menu's license line while no status has been read (or it could not be shown).
LICENSE_MENU_UNKNOWN = "License status unavailable"


def license_menu_text(
    status: str,
    tier: int | None,
    kind: str = "",
    days_remaining: int | None = None,
    is_expired: bool = False,
) -> str:
    """The ≡ menu's one-line license status, from values already read:
    ``Free (16 cameras)``, ``64-Camera · Active``, ``64-Camera Trial · 12 days
    left``, ``Trial Expired · Free 16-camera limit for new adds`` or ``License
    File Invalid · Free 16-camera limit``. Pure: it asks the recorder nothing."""
    if status == "invalid":
        return f"License File Invalid · Free {FREE_CAMERA_LIMIT}-camera limit"
    trial = kind == "trial"
    if status == "expired" or (trial and is_expired):
        return f"Trial Expired · Free {FREE_CAMERA_LIMIT}-camera limit for new adds"
    if status != "active" or tier is None or isinstance(tier, bool) or tier <= 0:
        return f"Free ({FREE_CAMERA_LIMIT} cameras)"
    if not trial:
        return f"{tier}-Camera · Active"
    if days_remaining is None or isinstance(days_remaining, bool) or days_remaining < 0:
        left = "Active"
    elif days_remaining == 0:
        left = "Ends today"
    elif days_remaining == 1:
        left = "1 day left"
    else:
        left = f"{days_remaining} days left"
    return f"{tier}-Camera Trial · {left}"


def _int(value: object) -> int | None:
    return value if isinstance(value, int) and not isinstance(value, bool) else None


def _text(value: object) -> str:
    return value if isinstance(value, str) else ""


_MONTHS = ("Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec")


def _date_text(value: str) -> str:
    """``23 Jan 2027`` for an ISO-8601 time (UTC); the text itself when it is
    not one, ``""`` for none."""
    if not value:
        return ""
    try:
        moment = datetime.fromisoformat(value)
    except ValueError:
        return value
    if moment.tzinfo is not None:
        moment = moment.astimezone(UTC)
    # Not strftime("%b"): Qt sets the process locale, and the text should not
    # change with it.
    return f"{moment.day} {_MONTHS[moment.month - 1]} {moment.year}"


def stop_text(cameras: int, stops_at: str) -> str:
    """``24 cameras stop recording on 6 Feb 2027``."""
    noun = "1 camera stops" if cameras == 1 else f"{cameras} cameras stop"
    date = _date_text(stops_at)
    return f"{noun} recording on {date}" if date else f"{noun} recording soon"


@dataclass(frozen=True)
class LicenseStatus:
    """``license.status``: the tier, the cameras against its limit, and
    anything to warn about."""

    status: str = "free"  # free, active, expired (a trial that ended) or invalid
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
    kind: str = ""  # paid or trial; empty without a license
    expires_at: str = ""  # a trial's end, ISO-8601 UTC
    days_remaining: int | None = None  # a trial's whole days left; 0 once ended
    is_expired: bool = False
    warning: str = ""
    pricing_url: str = PRICING_URL
    paid_tiers: tuple[int, ...] = field(default=PAID_TIERS)
    #: The cameras an ended trial will stop (names), and when (ISO-8601 UTC).
    stopping: tuple[str, ...] = ()
    stops_at: str = ""

    @classmethod
    def from_json(cls, raw: object) -> LicenseStatus:
        if not isinstance(raw, dict):
            return cls()
        status = _text(raw.get("status"))
        url = _text(raw.get("pricing_url"))
        tiers = raw.get("paid_tiers")
        max_cameras = _int(raw.get("max_cameras"))
        kind = _text(raw.get("kind"))
        days = _int(raw.get("days_remaining"))
        stop = raw.get("trial_stop")
        stop = stop if isinstance(stop, dict) else {}
        cameras = stop.get("cameras")
        return cls(
            stopping=tuple(
                _text(c.get("name")) or _text(c.get("id"))
                for c in (cameras if isinstance(cameras, list) else [])
                if isinstance(c, dict)
            ),
            stops_at=_text(stop.get("stops_at")),
            status=status if status in ("free", "active", "expired", "invalid") else "free",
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
            kind=kind if kind in ("paid", "trial") else "",
            expires_at=_text(raw.get("expires_at")),
            days_remaining=days if days is not None and days >= 0 else None,
            is_expired=raw.get("is_expired") is True,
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
    def is_trial(self) -> bool:
        return self.kind == "trial"

    @property
    def trial_active(self) -> bool:
        """A signed trial that has not ended: its tier applies."""
        return self.is_trial and self.licensed and not self.is_expired

    @property
    def trial_ended(self) -> bool:
        """A signed trial that has ended: the Free tier applies to new cameras."""
        return self.status == "expired" or (self.is_trial and self.is_expired)

    @property
    def expiry_date_text(self) -> str:
        """``23 Jan 2027``; empty for a license without an end."""
        return _date_text(self.expires_at)

    @property
    def days_left_text(self) -> str:
        days = self.days_remaining
        if days is None:
            return ""
        return "1 day left" if days == 1 else f"{days} days left"

    @property
    def badge_text(self) -> str:
        """``Trial`` or ``Trial ended`` beside the tier; empty otherwise."""
        if self.trial_ended:
            return "Trial ended"
        if self.trial_active:
            return "Trial"
        return ""

    @property
    def expiry_text(self) -> str:
        """``23 Jan 2027 (12 days left)``, ``Ended 23 Jan 2027`` or ``—``."""
        date = self.expiry_date_text
        if self.trial_ended:
            return f"Ended {date}" if date else "Ended"
        if self.trial_active and (date or self.days_left_text):
            if date and self.days_left_text:
                return f"{date} ({self.days_left_text})"
            return date or self.days_left_text
        return "—"

    @property
    def menu_text(self) -> str:
        """The ≡ menu's license line (``license_menu_text``)."""
        return license_menu_text(
            self.status, self.tier, self.kind, self.days_remaining, self.is_expired
        )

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
        if self.trial_ended:
            return "Trial ended (Free tier applies to new cameras)"
        if self.trial_active:
            left = f", {self.days_left_text}" if self.days_left_text else ""
            return f"Trial active{left}"
        return {
            "active": "Active",
            "invalid": "License problem (Free tier applies to new cameras)",
        }.get(self.status, "Free")

    @property
    def activated_text(self) -> str:
        """What to say once a license is activated."""
        if self.trial_active:
            ends = f", ends {self.expiry_date_text}" if self.expiry_date_text else ""
            return f"Trial license activated: {self.tier_text}{ends}. {TRIAL_END_NOTE}"
        return f"License activated: {self.tier_text}."

    @property
    def banner(self) -> str:
        """The notice shown above the page; empty when all is well."""
        if self.stopping:
            text = (
                f"Your trial has ended. {stop_text(len(self.stopping), self.stops_at)} unless "
                f"you add a license: {', '.join(self.stopping)}. Settings and recordings are "
                "kept. Choose Buy or Upgrade… to keep them all recording."
            )
            return f"{text} {self.warning}".strip()
        if self.trial_ended:
            return f"{TRIAL_ENDED_BANNER} {self.warning}".strip()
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
