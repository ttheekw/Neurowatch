"""Trust in an ``rtsps://`` camera's certificate (backend ``camera.certificate.*``).

The recorder trusts a camera's certificate on first use and pins its SHA-256
fingerprint; a later certificate that differs is refused until it is accepted
in the camera's settings, or the pin is reset. These are the words and values
the camera dialog shows for it.
"""

from __future__ import annotations

from dataclasses import dataclass

SKIP_CHECK_TEXT = "Skip certificate check (not recommended)"
SKIP_CHECK_DETAIL = (
    "This exposes the stream to man-in-the-middle attacks: anyone on the network path "
    "could impersonate the camera, capture the login NeuroWatch sends to it, and read or "
    "alter the video. The connection is still encrypted, but not to a camera you have verified."
)
NOT_PINNED_TEXT = "No certificate pinned yet; it will be trusted on first connect."
PINNED_TEXT = "Pinned certificate (SHA-256):"
CHANGED_TEXT = (
    "The camera's certificate changed since it was first trusted. This can mean the "
    "camera was reset or replaced, or that someone is intercepting the connection. "
    "Accept the new certificate only if you expect this change."
)
NEW_CERTIFICATE_TEXT = "New certificate (SHA-256):"

_HEX = set("0123456789ABCDEF")


def is_rtsps(url: str) -> bool:
    """Whether a stream URL connects over TLS (the only ones with a certificate)."""
    return url.strip().lower().startswith("rtsps://")


def format_fingerprint(sha256: str) -> str:
    """A SHA-256 fingerprint as colon-separated uppercase hex, 16 bytes a line.

    Anything that is not 32 bytes of hex is shown as it is.
    """
    digits = "".join(c for c in sha256 if c not in ": -").upper()
    if len(digits) != 64 or not set(digits) <= _HEX:
        return sha256.strip()
    pairs = [digits[i : i + 2] for i in range(0, 64, 2)]
    return ":".join(pairs[:16]) + ":\n" + ":".join(pairs[16:])


@dataclass
class CertificateState:
    """A camera's certificate trust as the recorder reported it."""

    pinned: str | None = None
    #: The certificate last refused because it is not the pinned one.
    rejected: str | None = None

    @classmethod
    def from_reply(cls, reply: object) -> CertificateState | None:
        """From ``camera.certificate.status`` (or ``.reset`` / ``.accept``);
        ``None`` for anything else (an error, an older recorder)."""
        if not isinstance(reply, dict):
            return None

        def text(key: str) -> str | None:
            value = reply.get(key)
            return value if isinstance(value, str) and value else None

        return cls(pinned=text("pinned_sha256"), rejected=text("rejected_sha256"))

    def pinned_text(self) -> str:
        if self.pinned:
            return f"{PINNED_TEXT}\n{format_fingerprint(self.pinned)}"
        return NOT_PINNED_TEXT

    def changed_text(self) -> str:
        """Empty unless a changed certificate was refused."""
        if not self.rejected:
            return ""
        return f"{CHANGED_TEXT}\n{NEW_CERTIFICATE_TEXT}\n{format_fingerprint(self.rejected)}"
