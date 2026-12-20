#!/usr/bin/env python3
"""Point the store packages in `packaging/` at a published release.

    python3 scripts/update_store_packages.py 0.2.5 SHA256SUMS

`SHA256SUMS` is the release's own file (check its signature first:
docs/releasing.md, "Checking a release"). Writes the version, download links
and checksums of the Chocolatey, Snap, Flathub and TrueNAS packages. Standard
library only.
"""

from __future__ import annotations

import argparse
import re
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
VERSION = r"\d+\.\d+\.\d+"


def checksums(text: str) -> dict[str, str]:
    """File name to SHA-256, from `sha256sum` output."""
    found = re.findall(r"^([0-9a-f]{64}) [ *](\S+)$", text, re.MULTILINE)
    return {name: digest for digest, name in found}


def replace(text: str, pattern: str, value: str, *, count: int = 1) -> str:
    """Replace group 2 of every match; a file that changed shape is an error."""
    new, found = re.subn(pattern, lambda m: m[1] + value, text, flags=re.MULTILINE)
    if found != count:
        raise SystemExit(f"expected {count} of /{pattern}/, found {found}")
    return new


def updated(files: dict[str, str], version: str, sums: dict[str, str]) -> dict[str, str]:
    def digest(name: str) -> str:
        if name not in sums:
            raise SystemExit(f"SHA256SUMS does not list {name}")
        return sums[name]

    deb = {arch: f"neurowatch_{version}-1_{arch}.deb" for arch in ("amd64", "arm64")}
    setup = f"neurowatch-{version}-windows-x86_64-setup.exe"
    new = dict(files)

    path = "packaging/chocolatey/neurowatch/neurowatch.nuspec"
    text = replace(new[path], rf"(<version>){VERSION}", version)
    text = replace(text, rf"(Neurowatch@v){VERSION}", version)
    new[path] = replace(text, rf"(/releases/tag/v){VERSION}", version)

    path = "packaging/chocolatey/neurowatch/tools/chocolateyinstall.ps1"
    text = replace(new[path], rf"(/releases/download/)v{VERSION}/[^']+", f"v{version}/{setup}")
    new[path] = replace(text, r"(checksum64     = ')[0-9a-f]{64}", digest(setup))

    path = "packaging/snap/snap/snapcraft.yaml"
    text = replace(new[path], rf"^(version: '){VERSION}", version)
    for arch, name in deb.items():
        link = rf"(on {arch}: https://\S+/releases/download/)v{VERSION}/\S+"
        text = replace(text, link, f"v{version}/{name}")
        text = replace(text, rf"(on {arch}: sha256/)[0-9a-f]{{64}}", digest(name))
    new[path] = text

    path = "packaging/flathub/io.github.ttheekw.neurowatch.yml"
    text = new[path]
    for arch, name in deb.items():
        link = rf"(url: https://\S+/releases/download/)v{VERSION}/\S+_{arch}\.deb"
        text = replace(text, link, f"v{version}/{name}")
        text = replace(text, rf"({re.escape(name)}\n +sha256: )[0-9a-f]{{64}}", digest(name))
    new[path] = text

    path = "packaging/truenas/neurowatch/app.yaml"
    new[path] = replace(new[path], rf"^(app_version: ){VERSION}", version)
    path = "packaging/truenas/neurowatch/ix_values.yaml"
    new[path] = replace(new[path], rf'(tag: "){VERSION}', version)
    return new


FILES = (
    "packaging/chocolatey/neurowatch/neurowatch.nuspec",
    "packaging/chocolatey/neurowatch/tools/chocolateyinstall.ps1",
    "packaging/snap/snap/snapcraft.yaml",
    "packaging/flathub/io.github.ttheekw.neurowatch.yml",
    "packaging/truenas/neurowatch/app.yaml",
    "packaging/truenas/neurowatch/ix_values.yaml",
)


def main() -> int:
    parser = argparse.ArgumentParser(description="Point the store packages at a release")
    parser.add_argument("version", help="a stable release, such as 0.2.5")
    parser.add_argument("sums", type=Path, help="that release's SHA256SUMS")
    args = parser.parse_args()
    version = args.version.removeprefix("v")
    if not re.fullmatch(VERSION, version):
        parser.error("stores carry stable releases only (X.Y.Z)")
    files = {path: (ROOT / path).read_text(encoding="utf-8") for path in FILES}
    new = updated(files, version, checksums(args.sums.read_text(encoding="utf-8")))
    for path, text in new.items():
        if text != files[path]:
            (ROOT / path).write_text(text, encoding="utf-8")
            print(path)
    return 0


if __name__ == "__main__":
    sys.exit(main())
