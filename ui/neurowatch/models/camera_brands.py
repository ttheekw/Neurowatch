"""Brand help for the Add Camera dialog: which password a maker's cameras
use, how to turn their RTSP or ONVIF on, and which models cannot stream
locally at all.

The recorder identifies a camera's maker (``brand_id`` in a stream check's
status, from ``crates/nw-backend/src/discovery/setup/brands.rs``); the words
live here. A maker can also be picked by hand when it was not identified.

Tiers:

1. Streams locally out of the box, or NeuroWatch can turn RTSP on for you
   (Reolink, EZVIZ).
2. RTSP is a switch in the maker's phone app (about ten seconds).
3. Cloud-only: no standard local RTSP or ONVIF, said up front so no time is
   lost troubleshooting.
"""

from __future__ import annotations

from dataclasses import dataclass


@dataclass(frozen=True)
class BrandGuide:
    """What to tell the operator about one maker (or product line)."""

    brand_id: str
    label: str
    #: 1, 2 or 3 (see the module docstring).
    tier: int
    #: The usual user name, when there is one.
    username: str = ""
    #: Which password to type, in plain words.
    password_hint: str = ""
    #: Shown up front: models that cannot work, what is cloud-only.
    notice: str = ""
    #: How to turn RTSP or ONVIF on by hand (or find the stream address).
    enable_steps: tuple[str, ...] = ()
    #: What to check when a step fails.
    troubleshooting: tuple[str, ...] = ()
    #: NeuroWatch can turn RTSP on with the camera's local sign-in.
    auto_enable: bool = False
    #: Lower-case words that name it in a manufacturer or model.
    words: tuple[str, ...] = ()

    @property
    def summary(self) -> str:
        """One line for the dialog: user name and password to use."""
        parts = []
        if self.username:
            parts.append(f"User name: {self.username}")
        if self.password_hint:
            parts.append(f"Password: {self.password_hint}")
        return " · ".join(parts)


_LOGIN_TIPS = (
    "Check the user name and password: NeuroWatch sends a wrong password at most "
    "twice, so the camera does not lock the account.",
)

_GUIDES: tuple[BrandGuide, ...] = (
    # ── Tier 1: streaming-ready, or turned on for you ────────────────────
    BrandGuide(
        brand_id="reolink",
        label="Reolink",
        tier=1,
        username="admin",
        password_hint=(
            "the camera's own password, set in the Reolink app (not your Reolink cloud account)"
        ),
        notice=(
            "Battery cameras (Argus, Altas), E1 models and 4G LTE cameras have no standalone "
            "RTSP or ONVIF: add them through a Reolink Home Hub or NVR instead."
        ),
        enable_steps=(
            "NeuroWatch can turn RTSP and ONVIF on for PoE and plugged-in Wi-Fi models: "
            "use Enable RTSP/ONVIF below.",
            "Or by hand: Reolink app → camera → Settings → Network → Advanced → Server "
            "Settings (Port Settings) → turn on RTSP and ONVIF.",
        ),
        troubleshooting=(
            "If the HTTPS port is closed, tick 'Allow sending the password unencrypted' to "
            "let NeuroWatch sign in over plain HTTP on this network.",
            *_LOGIN_TIPS,
        ),
        auto_enable=True,
        words=("reolink",),
    ),
    BrandGuide(
        brand_id="ezviz",
        label="EZVIZ",
        tier=1,
        username="admin",
        password_hint=(
            "the 6-letter verification code on the camera's label (not your EZVIZ account password)"
        ),
        notice=(
            "EZVIZ doorbells and door viewers (such as the DP2C, EP3X Pro and CP4) have no "
            "RTSP or ONVIF."
        ),
        enable_steps=(
            "NeuroWatch can turn RTSP on over the camera's port 8000: use Enable RTSP below.",
            "Or by hand: EZVIZ app → camera → Settings → LAN Live View → Local Service "
            "Settings → turn on RTSP.",
        ),
        troubleshooting=(
            "The verification code is printed in capitals on the label under the camera or in "
            "its box; the user name is admin.",
            *_LOGIN_TIPS,
        ),
        auto_enable=True,
        words=("ezviz",),
    ),
    BrandGuide(
        brand_id="hikvision",
        label="Hikvision",
        tier=1,
        username="admin",
        password_hint="the password set when the camera was activated",
        enable_steps=(
            "RTSP is on out of the box.",
            "If ONVIF is off: camera web page → Configuration → Network → Advanced Settings → "
            "Integration Protocol → enable ONVIF and add an ONVIF user (it may have its own "
            "password).",
        ),
        troubleshooting=(
            "A camera that was never activated needs its admin password set first, on its web "
            "page or with Hikvision SADP.",
            *_LOGIN_TIPS,
        ),
        words=("hikvision",),
    ),
    BrandGuide(
        brand_id="annke",
        label="Annke",
        tier=1,
        username="admin",
        password_hint="the password set when the camera was activated",
        enable_steps=(
            "RTSP is on out of the box (Hikvision-based firmware).",
            "If ONVIF is off: web page → Configuration → Network → Advanced Settings → "
            "Integration Protocol → enable ONVIF and add an ONVIF user.",
        ),
        troubleshooting=_LOGIN_TIPS,
        words=("annke",),
    ),
    BrandGuide(
        brand_id="dahua",
        label="Dahua",
        tier=1,
        username="admin",
        password_hint="the password set when the camera was initialized",
        enable_steps=(
            "RTSP and ONVIF are usually on. If ONVIF is off, turn it on in the camera's web "
            "page under Network (Access Platform / ONVIF).",
        ),
        troubleshooting=_LOGIN_TIPS,
        words=("dahua",),
    ),
    BrandGuide(
        brand_id="amcrest",
        label="Amcrest",
        tier=1,
        username="admin",
        password_hint="the password set in the Amcrest app or web page at setup",
        enable_steps=("RTSP and ONVIF are on out of the box.",),
        troubleshooting=_LOGIN_TIPS,
        words=("amcrest",),
    ),
    BrandGuide(
        brand_id="lorex",
        label="Lorex",
        tier=1,
        username="admin",
        password_hint="the device password set at setup",
        notice="Some Lorex Wi-Fi and battery cameras work only through the Lorex app.",
        enable_steps=("Wired IP cameras stream over RTSP and ONVIF out of the box.",),
        troubleshooting=_LOGIN_TIPS,
        words=("lorex",),
    ),
    BrandGuide(
        brand_id="uniview",
        label="Uniview",
        tier=1,
        username="admin",
        password_hint="the password set at the first sign-in",
        enable_steps=("RTSP and ONVIF are on out of the box.",),
        troubleshooting=_LOGIN_TIPS,
        words=("uniview",),
    ),
    BrandGuide(
        brand_id="axis",
        label="Axis",
        tier=1,
        username="root, or the administrator created at first access",
        password_hint="that account's password",
        enable_steps=(
            "RTSP is on out of the box. ONVIF needs an ONVIF user: System → ONVIF → add a user.",
        ),
        troubleshooting=_LOGIN_TIPS,
        words=("axis",),
    ),
    BrandGuide(
        brand_id="hanwha",
        label="Hanwha Vision",
        tier=1,
        username="admin",
        password_hint="the password set at the first sign-in",
        enable_steps=("RTSP and ONVIF are on out of the box.",),
        troubleshooting=_LOGIN_TIPS,
        words=("hanwha", "wisenet", "samsung techwin"),
    ),
    BrandGuide(
        brand_id="foscam",
        label="Foscam",
        tier=1,
        username="admin, or the user created in the Foscam app",
        password_hint="that user's password",
        enable_steps=(
            "Many Foscam cameras serve RTSP on their web port 88: type 88 in Port and Load "
            "Streams again.",
        ),
        troubleshooting=_LOGIN_TIPS,
        words=("foscam",),
    ),
    BrandGuide(
        brand_id="bosch",
        label="Bosch",
        tier=1,
        username="service, user or live",
        password_hint="that account's password",
        enable_steps=("RTSP and ONVIF are on out of the box.",),
        troubleshooting=_LOGIN_TIPS,
        words=("bosch",),
    ),
    BrandGuide(
        brand_id="vivotek",
        label="Vivotek",
        tier=1,
        username="root",
        password_hint="the password set at the first sign-in",
        enable_steps=("RTSP and ONVIF are on out of the box.",),
        troubleshooting=_LOGIN_TIPS,
        words=("vivotek",),
    ),
    BrandGuide(
        brand_id="tplink_vigi",
        label="TP-Link VIGI",
        tier=1,
        username="admin",
        password_hint="the password set in the VIGI app or web page",
        enable_steps=("RTSP and ONVIF are on out of the box.",),
        troubleshooting=_LOGIN_TIPS,
        words=("vigi",),
    ),
    BrandGuide(
        brand_id="xmeye",
        label="XMeye",
        tier=1,
        username="admin",
        password_hint="often empty unless one was set in the XMeye app",
        enable_steps=("RTSP (port 554) and ONVIF (port 8899) are on out of the box.",),
        troubleshooting=_LOGIN_TIPS,
        words=("xmeye", "xiongmai"),
    ),
    # ── Tier 2: a switch in the phone app ────────────────────────────────
    BrandGuide(
        brand_id="tapo",
        label="TP-Link Tapo",
        tier=2,
        username="the Camera Account user name",
        password_hint="the Camera Account password (not your TP-Link ID)",
        notice="Some battery models (such as the C425) do not support RTSP.",
        enable_steps=(
            "Tapo app → camera → Settings → Advanced Settings → Camera Account → create a "
            "user name and password, then use them here.",
            "Tapo cameras answer ONVIF on port 2020 and RTSP on port 554.",
        ),
        troubleshooting=_LOGIN_TIPS,
        words=("tapo", "tp-link", "tplink"),
    ),
    BrandGuide(
        brand_id="imou",
        label="Imou",
        tier=2,
        username="admin",
        password_hint=(
            "the safety code on the QR label, or the device password set at pairing (not your "
            "Imou account password)"
        ),
        enable_steps=("Imou Life → camera → Settings → Camera Settings → turn on ONVIF / RTSP.",),
        troubleshooting=_LOGIN_TIPS,
        words=("imou",),
    ),
    BrandGuide(
        brand_id="ubiquiti",
        label="Ubiquiti UniFi Protect",
        tier=2,
        password_hint="none: the share link carries its own token",
        enable_steps=(
            "UniFi Protect web page → the camera → Settings → Advanced → RTSPS → turn on a "
            "quality and copy its link.",
            "Choose Stream URLs and paste the link, e.g. rtsps://<console>:7441/<token>; leave "
            "the user name and password empty.",
        ),
        troubleshooting=(
            "The link points to the UniFi console, not the camera: use the console's address.",
        ),
        words=("ubiquiti", "unifi", "ubnt"),
    ),
    BrandGuide(
        brand_id="eufy",
        label="Eufy",
        tier=2,
        username="the user name set for NAS (RTSP)",
        password_hint="the password set for NAS (RTSP)",
        notice=(
            "Only some models offer RTSP (for example the S350); many battery and event-only "
            "cameras do not."
        ),
        enable_steps=(
            "Eufy app → camera → Settings → Storage → NAS (RTSP) → turn it on and set a user "
            "name and password.",
        ),
        troubleshooting=_LOGIN_TIPS,
        words=("eufy",),
    ),
    BrandGuide(
        brand_id="aqara",
        label="Aqara",
        tier=2,
        username="the user name set for RTSP in the Aqara app",
        password_hint="the password set for RTSP in the Aqara app",
        notice=(
            "RTSP depends on the model and firmware: offered on models such as the G5 Pro; on "
            "others, such as the G2H Pro and G3, check that the app offers it."
        ),
        enable_steps=(
            "Aqara Home app → camera → Settings → RTSP LAN preview → turn it on and set a user "
            "name and password.",
        ),
        troubleshooting=_LOGIN_TIPS,
        words=("aqara",),
    ),
    # ── Tier 3: cloud-only, said up front ────────────────────────────────
    BrandGuide(
        brand_id="kasa",
        label="TP-Link Kasa",
        tier=3,
        notice=(
            "Kasa cameras are cloud-only: they offer no standard local RTSP or ONVIF, so "
            "NeuroWatch cannot record them."
        ),
        words=("kasa",),
    ),
    BrandGuide(
        brand_id="wyze",
        label="Wyze",
        tier=3,
        notice=(
            "Current Wyze firmware offers no standard local RTSP or ONVIF, so NeuroWatch cannot "
            "record these cameras."
        ),
        words=("wyze",),
    ),
    BrandGuide(
        brand_id="xiaomi",
        label="Xiaomi / Mi",
        tier=3,
        notice=(
            "Most Xiaomi and Mi Home cameras are cloud-locked: no standard local RTSP or ONVIF."
        ),
        words=("xiaomi", "mijia"),
    ),
    BrandGuide(
        brand_id="tuya",
        label="Tuya / Smart Life",
        tier=3,
        notice=(
            "Cloud-only Tuya (Smart Life) cameras offer no local RTSP or ONVIF. Some "
            "white-label models do: check the maker's manual for an RTSP or ONVIF setting."
        ),
        words=("tuya", "smart life"),
    ),
    BrandGuide(
        brand_id="ezviz_doorbell",
        label="EZVIZ doorbell / door viewer",
        tier=3,
        notice=(
            "EZVIZ doorbells and door viewers (such as the DP2C, EP3X Pro and CP4) have no "
            "RTSP or ONVIF, so NeuroWatch cannot record them."
        ),
    ),
    BrandGuide(
        brand_id="reolink_battery",
        label="Reolink battery or 4G camera",
        tier=3,
        notice=(
            "Reolink battery cameras (Argus, Altas), E1 models and 4G LTE cameras have no "
            "standalone RTSP or ONVIF. Add them through a Reolink Home Hub or NVR, which streams "
            "them over RTSP."
        ),
    ),
)

#: Every guide by its id, in the order shown.
BRANDS: dict[str, BrandGuide] = {g.brand_id: g for g in _GUIDES}


def guide(brand_id: str | None) -> BrandGuide | None:
    return BRANDS.get(brand_id or "")


def guide_for_name(name: str | None) -> BrandGuide | None:
    """The guide a manufacturer or model names (``EZVIZ``, ``CS-C6N…``)."""
    lowered = (name or "").strip().lower()
    if not lowered:
        return None
    if lowered.startswith("cs-"):
        return BRANDS.get("ezviz")
    # Product lines first (``TP-Link VIGI``, ``TP-Link Kasa``), then the
    # maker's name alone.
    for words_of in (_specific_words, _generic_words):
        found = next((g for g in _GUIDES if any(w in lowered for w in words_of(g))), None)
        if found is not None:
            return found
    return None


#: Words that name a maker with several product lines.
_GENERIC = ("tp-link", "tplink")


def _specific_words(guide: BrandGuide) -> tuple[str, ...]:
    return tuple(w for w in guide.words if w not in _GENERIC)


def _generic_words(guide: BrandGuide) -> tuple[str, ...]:
    return tuple(w for w in guide.words if w in _GENERIC)


def choices() -> list[tuple[str, str]]:
    """(id, label) for the brand picker, grouped by tier."""
    # Never "cloud-only" here: it read as NeuroWatch Cloud.
    tier_names = {1: "", 2: " (turn on in its app first)", 3: " (might not be supported)"}
    return [(g.brand_id, f"{g.label}{tier_names[g.tier]}") for g in _GUIDES]


def troubleshooting_for(brand: BrandGuide | None, outcome: str | None) -> list[str]:
    """What to try next after a check or setup ended with ``outcome``."""
    if brand is None:
        return []
    if brand.tier == 3:
        return [brand.notice]
    login = outcome in ("credentials_rejected", "sign_in_unconfirmed", "credentials_needed")
    tips: list[str] = []
    if login and brand.password_hint:
        tips.append(f"{brand.label}: {brand.summary}.")
    if outcome in ("no_rtsp_port", "no_stream_found", "unreachable", "timed_out") or not login:
        tips.extend(brand.enable_steps)
    tips.extend(t for t in brand.troubleshooting if t not in tips)
    if brand.notice:
        tips.append(brand.notice)
    return tips
