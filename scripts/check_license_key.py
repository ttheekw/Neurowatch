#!/usr/bin/env python3
"""Refuse a release that still carries the placeholder license key.

No license verifies against the placeholder, so a published build with it could
not use any license a customer bought. Compares `K1_PUBLIC_KEY` in
`crates/nw-backend/src/license/token.rs` with the placeholder's SHA-256.
"""

from __future__ import annotations

import hashlib
import re
import sys
from pathlib import Path

SOURCE = Path(__file__).resolve().parent.parent / "crates/nw-backend/src/license/token.rs"
PLACEHOLDER_SHA256 = "85ab1429103e28bb41a78c9a7ca7915192b5736fc24392587a9f0c8af4497cd1"


def embedded_key(source: str) -> bytes:
    """The bytes of `K1_PUBLIC_KEY`; ValueError when they cannot be read."""
    found = re.search(r"pub const K1_PUBLIC_KEY: \[u8; 32\] = \[(.*?)\];", source, re.DOTALL)
    digits = re.findall(r"0x([0-9a-fA-F]{2})", found[1]) if found else []
    key = bytes(int(value, 16) for value in digits)
    if len(key) != 32:
        raise ValueError("K1_PUBLIC_KEY was not found as 32 bytes")
    return key


def problem(source: str) -> str | None:
    """What is wrong with the key in `source`, or None."""
    try:
        key = embedded_key(source)
    except ValueError as error:
        return str(error)
    if hashlib.sha256(key).hexdigest() == PLACEHOLDER_SHA256:
        return "K1_PUBLIC_KEY is still the placeholder: no license would work in this release"
    return None


def main() -> int:
    found = problem(SOURCE.read_text(encoding="utf-8"))
    if found:
        print(f"{SOURCE.name}: {found}", file=sys.stderr)
        return 1
    print("The license public key is set")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
