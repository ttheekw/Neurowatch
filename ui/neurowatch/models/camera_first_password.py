"""What to do with a new camera that has no password yet.

Hikvision calls it "not activated", Dahua "not initialised": until someone
sets the admin password, nobody can sign in and the camera cannot be added.
This module knows, for a camera found by a search, whether that is so, whether
the recorder can set the password (``camera.first_password.*``), what to tell
the operator otherwise, and which passwords such cameras take. No Qt here.
"""

from __future__ import annotations

import ipaddress
import secrets
from dataclasses import dataclass

from neurowatch.models import camera_brands
from neurowatch.models.discovery import Candidate

USERNAME = "admin"

#: Shortest and longest password (as the recorder checks it).
_LENGTH = (8, 16)
#: Without characters that are easily misread (0/O, 1/l/I).
_LETTERS = "abcdefghijkmnpqrstuvwxyz"
_CAPITALS = "ABCDEFGHJKLMNPQRSTUVWXYZ"
_DIGITS = "23456789"


def needs_first_password(candidate: Candidate | None) -> bool:
    """The camera itself says that nobody has set its password."""
    return candidate is not None and (
        candidate.activated is False or candidate.initialized is False
    )


def family_of(candidate: Candidate) -> str | None:
    """The exchange the recorder can set its password with, or None."""
    return "hikvision" if candidate.activated is False else None


def can_ask(candidate: Candidate) -> bool:
    """Whether the recorder can ask this camera, also one whose address is on
    another network."""
    return bool(candidate.mac) and family_of(candidate) is not None


def _brand(candidate: Candidate) -> str:
    # The model first: an EZVIZ camera answers as made by Hikvision.
    for name in (candidate.model, candidate.manufacturer):
        guide = camera_brands.guide_for_name(name)
        if guide is not None:
            return guide.brand_id
    return ""


#: Makers whose cameras come with a sign-in code on their label.
_LABEL_CODE = {
    "ezviz": ("EZVIZ", "the 6 capital letters of the verification code"),
    "imou": ("Imou", "the safety code"),
}


@dataclass(frozen=True)
class Advice:
    """What the operator can do when NeuroWatch cannot set the password."""

    steps: tuple[str, ...]
    #: Offer to go on with ``admin`` and the code on the camera's label.
    label_code: bool = False
    #: Offer to open the camera's own web page.
    web_page: bool = False


def advice_for(candidate: Candidate) -> Advice:
    """The steps for this camera, by its maker."""
    again = "Search again here, tick the camera and sign in with the password you chose."
    tool = (
        "Hikvision's free SADP tool" if candidate.activated is False else "Dahua's free ConfigTool"
    )
    if candidate.wrong_subnet:
        return Advice(
            (
                "The camera's address is on another network, so this recorder cannot reach it "
                f"yet. On a Windows computer on the same network, open {tool}, select the camera, "
                "and set its password.",
                "Search again here. Fix IP can then move the camera onto this network with that "
                "password.",
            )
        )
    label = _LABEL_CODE.get(_brand(candidate))
    if label is not None:
        maker, code = label
        return Advice(
            (
                f"Look at the label on the camera or its box. {maker} cameras usually take the "
                f"user name {USERNAME} with {code} as the password.",
                "Choose Use Label Code and type it there. Nothing is changed on the camera.",
                f"If the camera refuses the code, add it once in the {maker} phone app, then try "
                "the code again.",
            ),
            label_code=True,
        )
    return Advice(
        (
            "Open the camera's web page. A new camera asks there for a password for the user "
            f"{USERNAME}. Choose one and write it down.",
            f"No page, or no such question? Set the password with {tool} on a Windows computer "
            "on the same network.",
            again,
        ),
        web_page=True,
    )


def web_page_url(address: str) -> str | None:
    """The camera's page; None for anything but a plain IPv4 address."""
    try:
        return f"http://{ipaddress.IPv4Address(address)}/"
    except ValueError:
        return None


def password_problem(password: str) -> str | None:
    """Why the camera would refuse this password, or None. The recorder
    checks the same again."""
    low, high = _LENGTH
    if not low <= len(password) <= high:
        return f"Use {low} to {high} characters."
    if not all("!" <= c <= "~" for c in password):
        return "Use letters, numbers and signs without accents or spaces."
    kinds = (
        any(c.islower() for c in password),
        any(c.isupper() for c in password),
        any(c.isdigit() for c in password),
        any(not c.isalnum() for c in password),
    )
    if sum(kinds) < 2:
        return "Mix at least two of these: small letters, capital letters, numbers, signs."
    if USERNAME in password.lower():
        return "Leave the word “admin” out of the password."
    return None


def suggest_password() -> str:
    """A random password every supported camera takes, easy to read out:
    three groups of four, such as ``Tkwm-7Rfa-q9Xe``."""
    alphabet = _LETTERS + _CAPITALS + _DIGITS
    while True:
        groups = ("".join(secrets.choice(alphabet) for _ in range(4)) for _ in range(3))
        password = "-".join(groups)
        if (
            any(c in _LETTERS for c in password)
            and any(c in _CAPITALS for c in password)
            and any(c in _DIGITS for c in password)
            and password_problem(password) is None
        ):
            return password


@dataclass(frozen=True)
class FirstPasswordPlan:
    """``camera.first_password.plan``: can NeuroWatch set it?"""

    can_set: bool
    message: str = ""

    @classmethod
    def from_dict(cls, raw: dict) -> FirstPasswordPlan:
        return cls(can_set=raw.get("can_set") is True, message=str(raw.get("message") or ""))


_STATES = ("running", "succeeded", "failed", "unsure", "cancelled")


@dataclass(frozen=True)
class FirstPasswordStatus:
    """``camera.first_password.status``."""

    job_id: str
    state: str
    message: str = ""
    #: The password has left the recorder: it cannot be stopped any more.
    sent: bool = False

    @classmethod
    def from_dict(cls, raw: dict) -> FirstPasswordStatus:
        state = str(raw.get("state", ""))
        sent = raw.get("sent") is True
        if state not in _STATES:
            state = "unsure" if sent else "failed"
        return cls(
            job_id=str(raw.get("job_id", "")),
            state=state,
            message=str(raw.get("message") or ""),
            sent=sent,
        )

    @property
    def running(self) -> bool:
        return self.state == "running"

    @property
    def tone(self) -> str:
        return {"succeeded": "success", "failed": "error", "unsure": "warning"}.get(
            self.state, "info"
        )
