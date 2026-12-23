"""Check new cameras and imported settings before the desktop saves them.

The recorder applies the same credential parameter rules to camera addresses.
"""

from __future__ import annotations

import re
from urllib.parse import unquote_to_bytes

HIDDEN_VALUE_NOT_SAVED = (
    "The camera address still contains REDACTED where a hidden password or token was, "
    "and none is saved for this address: type the value in its place."
)


def _has_hidden_parameter(url: str) -> bool:
    scheme, separator, rest = url.partition("://")
    if (
        not separator
        or scheme.lower() == "file"
        or not re.fullmatch(r"[a-zA-Z][a-zA-Z0-9+.-]*", scheme)
    ):
        return False
    host, *tail = re.split(r"[/?#]", rest, maxsplit=1)
    if not host.rsplit("@", 1)[-1] or not tail:
        return False
    path_query, _, fragment = rest[len(host) :].partition("#")
    _, _, query = path_query.partition("?")
    for part in (query, fragment):
        for pair in re.split(r"[&;]", part):
            name, _, value = pair.partition("=")
            if value != "REDACTED":
                continue
            name_bytes = unquote_to_bytes(name).lower().replace(b"-", b"").replace(b"_", b"")
            if name_bytes in (b"pass", b"auth", b"key", b"sig") or name_bytes.endswith(
                (
                    b"password",
                    b"passwd",
                    b"passphrase",
                    b"passcode",
                    b"pwd",
                    b"token",
                    b"secret",
                    b"apikey",
                    b"authkey",
                    b"secretkey",
                    b"privatekey",
                    b"authorization",
                    b"signature",
                )
            ):
                return True
    return False


def has_hidden_address(value: object) -> bool:
    """Whether any address field in camera settings carries a hidden value."""
    if isinstance(value, dict):
        return any(
            _has_hidden_parameter(item)
            if isinstance(item, str) and (key == "url" or key.endswith("_url"))
            else has_hidden_address(item)
            for key, item in value.items()
        )
    if isinstance(value, list):
        return any(has_hidden_address(item) for item in value)
    return False
