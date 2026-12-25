"""A release with the placeholder license key is refused (scripts/check_license_key.py)."""

from __future__ import annotations

import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
sys.path.insert(0, str(ROOT / "scripts"))

import check_license_key as check  # noqa: E402

PLACEHOLDER_START = "0x2c, 0x57, 0x75, 0x49"


def _source(first: str) -> str:
    rest = (
        "0xd2, 0x4a, 0x2a, 0x3f, 0x15, 0x5a, 0x0e, 0xf7, 0xa0, 0x3c, 0xba, 0x34,\n"
        "0x07, 0x94, 0xbf, 0x62, 0xb4, 0xd1, 0x18, 0xda, "
        "0x4d, 0x05, 0xd7, 0xc2, 0xd6, 0x3a, 0x8e, 0x98,"
    )
    return f"pub const K1_PUBLIC_KEY: [u8; 32] = [\n{first}, {rest}\n];"


def test_the_placeholder_and_an_unreadable_key_are_refused_and_another_key_passes() -> None:
    assert "placeholder" in (check.problem(_source(PLACEHOLDER_START)) or "")
    assert check.problem("nothing here") is not None
    assert check.problem(_source("0x01, 0x02, 0x03, 0x04")) is None


def test_the_release_checks_the_key_and_the_source_can_be_read() -> None:
    workflow = (ROOT / ".github/workflows/release.yml").read_text(encoding="utf-8")
    assert "scripts/check_license_key.py" in workflow
    assert len(check.embedded_key(check.SOURCE.read_text(encoding="utf-8"))) == 32


def test_the_image_is_not_one_machine_for_everyone() -> None:
    dockerfile = (ROOT / "docker/Dockerfile").read_text(encoding="utf-8")
    assert ": > /etc/machine-id" in dockerfile
