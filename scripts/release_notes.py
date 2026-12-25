#!/usr/bin/env python3
"""Print a release's notes: its CHANGELOG.md section and where to download it.

    scripts/release_notes.py v0.2.1 [--changelog CHANGELOG.md]

A release candidate tag (v0.2.1-rc.1) uses its version's section (0.2.1) and
says it is a candidate: it is not on the downloads page, only attached to its
GitHub prerelease. Exits with an error when the changelog has no section for
the version, so no release goes out without one. Prices are never written
here: the downloads page states them.
"""

from __future__ import annotations

import argparse
import re
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
DOWNLOADS = "https://neurowatch.app/downloads?version={tag}"


def version_of(tag: str) -> str:
    """`v0.2.1-rc.1` → `0.2.1`."""
    found = re.fullmatch(r"v?(\d+\.\d+\.\d+)(?:-[0-9A-Za-z.]+)?", tag.strip())
    if found is None:
        raise ValueError(f"not a release tag: {tag!r}")
    return found.group(1)


def section(changelog: str, version: str) -> str | None:
    """The text under `## <version>` (up to the next `## `), or None."""
    lines = changelog.splitlines()
    heading = re.compile(rf"^## {re.escape(version)}(?:\s|$)")
    for index, line in enumerate(lines):
        if heading.match(line):
            body = []
            for following in lines[index + 1 :]:
                if following.startswith("## "):
                    break
                body.append(following)
            text = "\n".join(body).strip()
            return text or None
    return None


def notes(tag: str, changelog: str) -> str:
    version = version_of(tag)
    changes = section(changelog, version)
    if changes is None:
        raise LookupError(
            f"CHANGELOG.md has no section for {version} (add '## {version} (date)' before tagging)"
        )
    if tag.strip().lstrip("v") != version:
        return (
            f"**Release candidate of NeuroWatch {version}**, for testing before the release. "
            "It is not on the downloads page and not offered as an update; its files are "
            "attached below. The release itself follows on the same code once it has been "
            "checked on real devices.\n\n"
            f"{changes}\n"
        )
    return (
        f"{changes}\n\n"
        f"**Download:** [neurowatch.app/downloads]({DOWNLOADS.format(tag=tag)}). "
        "NeuroWatch is free forever for up to 16 cameras; licenses for more cameras are at "
        "[neurowatch.app/pricing](https://neurowatch.app/pricing).\n"
    )


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    parser.add_argument("tag")
    parser.add_argument("--changelog", type=Path, default=ROOT / "CHANGELOG.md")
    args = parser.parse_args()
    try:
        sys.stdout.write(notes(args.tag, args.changelog.read_text(encoding="utf-8")))
    except (ValueError, LookupError) as problem:
        print(f"error: {problem}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
