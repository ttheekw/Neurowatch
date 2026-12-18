"""docs/encryption.md stays reachable and its links keep working: every
relative link and anchor it uses exists, the README, SECURITY.md and the
changelog point to it, it names every place recordings are kept, and it
says NeuroWatch does not encrypt recordings."""

from __future__ import annotations

import re
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
DOC = ROOT / "docs/encryption.md"
LINK = re.compile(r"\]\(([^)\s]+)\)")


def _anchors(path: Path) -> set[str]:
    """GitHub's anchors for `path`: its headings (outside code blocks) and
    explicit `<a id="...">` tags."""
    anchors: set[str] = set()
    in_code = False
    for line in path.read_text(encoding="utf-8").splitlines():
        if line.startswith("```"):
            in_code = not in_code
            continue
        if in_code:
            continue
        heading = re.match(r"#{1,6} (.+)", line)
        if heading:
            text = re.sub(r"[^\w\- ]", "", heading[1].strip().lower())
            anchors.add(text.replace(" ", "-"))
        anchors.update(re.findall(r'<a id="([^"]+)"', line))
    return anchors


def test_every_relative_link_and_anchor_exists() -> None:
    text = DOC.read_text(encoding="utf-8")
    links = LINK.findall(text)
    assert len(links) >= 10
    for target in links:
        if target.startswith(("http://", "https://", "mailto:")):
            continue
        path, _, anchor = target.partition("#")
        linked = (DOC.parent / path).resolve() if path else DOC
        assert linked.is_file(), f"{target}: no such file"
        if anchor:
            assert anchor in _anchors(linked), f"{target}: no such heading"


def test_the_readme_security_policy_and_changelog_point_to_it() -> None:
    for name in ("README.md", "SECURITY.md", "CHANGELOG.md"):
        text = (ROOT / name).read_text(encoding="utf-8")
        assert "(docs/encryption.md)" in text, f"{name} does not link docs/encryption.md"


def test_every_place_recordings_are_kept_is_named() -> None:
    text = DOC.read_text(encoding="utf-8")
    for place in ("recording folder", "failover folder", "archive", "exported clips", "events"):
        assert place in text.lower(), f"docs/encryption.md does not mention the {place}"
    assert "recording.failover_path" in text
    assert chr(0x2014) not in text, "no em dashes in docs/encryption.md"


def test_the_page_says_recordings_are_not_encrypted() -> None:
    text = " ".join(DOC.read_text(encoding="utf-8").split())
    assert "NeuroWatch does not encrypt recordings" in text
