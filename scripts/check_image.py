#!/usr/bin/env python3
"""Check that a container image holds only what it needs, before it is published.

    python3 scripts/check_image.py IMAGE [--allow PATH ...]

Every layer above the base image is read, not only the final files: a file
deleted by a later step is still in the image for anyone who downloads it.

- Each file must belong to an installed package, be one the package tools
  generate, be unchanged from the base image (Docker may store such a file
  again when a build step opened it), or be named with --allow. Anything else
  fails.
- No file, setting or build step may hold something shaped like a private key
  or an access token, or a camera address with a password in it.
"""

from __future__ import annotations

import argparse
import hashlib
import json
import re
import subprocess
import sys
import tarfile
import tempfile
from pathlib import PurePosixPath

# Written by apt, dpkg and the packages' own install scripts.
GENERATED = re.compile(
    r"""^(
      etc/(passwd|group|shadow|gshadow|subuid|subgid)-?
    | etc/(ld\.so\.cache|ca-certificates\.conf|locale\.conf|machine-id|shells|environment)
    | etc/ssl/certs/[^/]+
    | etc/pam\.d/common-[a-z-]+ | run/adduser
    | etc/fonts/conf\.d/[^/]+
    | var/lib/(dpkg|apt|pam|systemd|ucf|xfonts)/.*
    | var/cache/(debconf|fontconfig)/.*
    | usr/share/(info/dir|mime/.*|glib-2\.0/schemas/gschemas\.compiled|applications/mimeinfo\.cache)
    | usr/share/icons/[^/]+/(icon-theme\.cache|\.icon-theme\.cache)
    | usr/lib/.*/(gio/modules/giomodule\.cache|gdk-pixbuf-2\.0/[^/]+/loaders\.cache)
    )$""",
    re.VERBOSE,
)
SECRETS = {
    "private key": rb"-----BEGIN (?:[A-Z]+ )?PRIVATE KEY-----\s+[A-Za-z0-9+/=]{40}",
    "GitHub token": rb"\b(?:gh[pousr]_[A-Za-z0-9]{36}|github_pat_[A-Za-z0-9_]{60})",
    "Docker Hub token": rb"\bdckr_(?:pat|oat)_[A-Za-z0-9_-]{20}",
    "AWS key": rb"\bAKIA[0-9A-Z]{16}\b",
    "payment key": rb"\b(?:sk|rk)_live_[A-Za-z0-9]{16}|\bpdl_(?:live|sdbx)_[a-z]+_\w{16}",
    "address with a password": rb"rtsps?://[\w.-]{1,40}:[\w.!$%-]{1,40}@\d{1,3}(?:\.\d{1,3}){3}",
}


def plain(name: str) -> str:
    """A path as the packages list it, whichever side of the /usr merge it is on."""
    name = str(PurePosixPath(name.removeprefix("./").lstrip("/")))
    return re.sub(r"^(bin|sbin|lib|lib64)/", r"usr/\1/", name)


def secrets(data: bytes) -> list[str]:
    return [kind for kind, pattern in SECRETS.items() if re.search(pattern, data)]


def check(archive: tarfile.TarFile, allowed: set[str]) -> tuple[int, list[str]]:
    def member(name: str) -> bytes:
        file = archive.extractfile(name)
        assert file is not None
        return file.read()

    manifest = json.loads(member("manifest.json"))[0]
    found = secrets(member(manifest["Config"]))
    problems = [f"image settings or build steps: {kind}" for kind in found]
    files: list[tuple[int, str]] = []
    base: dict[str, bytes] = {}
    owned: set[str] = set()
    # The first layer is the base image, pinned by digest in the Dockerfile.
    for number, layer in enumerate(manifest["Layers"]):
        with tarfile.open(fileobj=archive.extractfile(layer)) as contents:
            for entry in contents:
                name = plain(entry.name)
                listing = re.fullmatch(r"var/lib/dpkg/info/.+\.(list|conffiles)", name)
                if not entry.isfile():
                    continue
                handle = contents.extractfile(entry)
                data = handle.read() if handle else b""
                if listing:
                    lines = data.decode().splitlines()
                    owned.update(plain(line) for line in lines if line.startswith("/"))
                digest = hashlib.sha256(data).digest()
                if number == 0:
                    base[name] = digest
                    continue
                files.append((number, name if base.get(name) != digest else ""))
                problems += [f"/{name} (layer {number}): {kind}" for kind in secrets(data)]
    for number, name in files:
        if not name:  # the base image's own file, unchanged
            continue
        # A file removed by a later step leaves an empty ".wh." mark.
        if PurePosixPath(name).name.startswith(".wh."):
            continue
        if name not in owned and name not in allowed and not GENERATED.match(name):
            problems.append(f"/{name} (layer {number}): not from an installed package")
    return len(files), problems


def main() -> int:
    parser = argparse.ArgumentParser(description=(__doc__ or "").splitlines()[0])
    parser.add_argument("image")
    parser.add_argument("--allow", action="append", default=[], metavar="PATH")
    args = parser.parse_args()
    with tempfile.TemporaryFile() as file:
        subprocess.run(["docker", "save", args.image], stdout=file, check=True)
        file.seek(0)
        with tarfile.open(fileobj=file) as archive:
            count, problems = check(archive, {plain(path) for path in args.allow})
    for problem in problems:
        print(f"NOT ALLOWED  {problem}", file=sys.stderr)
    print(f"{args.image}: {count} files checked, {len(problems)} problem(s)")
    return 1 if problems or not count else 0


if __name__ == "__main__":
    sys.exit(main())
