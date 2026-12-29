"""Write neurowatch-ui.exe's Windows version information as a PyInstaller version file.

scripts/package_windows.ps1 passes the file to ``pyinstaller --version-file``.
Windows shows the values in the file's Properties > Details and in Task
Manager. They match nw-backend.exe's (crates/nw-backend/windows.rc). The
product and file version is the release version without its ``v`` (for
example ``0.3.0-rc.1``), as the SignPath artifact configurations require
(docs/code-signing.md); without ``--version`` it is the workspace version in
Cargo.toml.
"""

from __future__ import annotations

import argparse
import re
import tomllib
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]

PRODUCT_NAME = "NeuroWatch"
COMPANY_NAME = "NeuroWatch Project"
LEGAL_COPYRIGHT = "Copyright 2026 NeuroWatch Project"
FILE_DESCRIPTION = "NeuroWatch"
INTERNAL_NAME = "neurowatch-ui"
ORIGINAL_FILENAME = "neurowatch-ui.exe"

# MAJOR.MINOR.PATCH with an optional -PRERELEASE, as package_windows.ps1 accepts.
_VERSION = re.compile(r"([0-9]+)\.([0-9]+)\.([0-9]+)(?:-[0-9A-Za-z]+(?:\.[0-9A-Za-z]+)*)?")


def workspace_version(root: Path = ROOT) -> str:
    """The version in the workspace Cargo.toml (``[workspace.package]``)."""
    with (root / "Cargo.toml").open("rb") as file:
        version = tomllib.load(file)["workspace"]["package"]["version"]
    if not isinstance(version, str):
        raise ValueError("Cargo.toml has no workspace version")
    return version


def text_version(release: str | None, default: str) -> str:
    """``release`` without a leading ``v`` when set and not empty, else ``default``."""
    release = (release or "").strip()
    version = release.removeprefix("v") if release else default
    numeric_version(version)
    return version


def numeric_version(version: str) -> tuple[int, int, int, int]:
    """``(MAJOR, MINOR, PATCH, 0)``; each field of a Windows version is 16 bits."""
    match = _VERSION.fullmatch(version)
    if match is None:
        raise ValueError(
            f"invalid version {version!r} for the Windows version information: "
            "expected MAJOR.MINOR.PATCH or MAJOR.MINOR.PATCH-PRERELEASE"
        )
    major, minor, patch = (int(part) for part in match.groups())
    for part in (major, minor, patch):
        if part > 0xFFFF:
            raise ValueError(
                f"version {version!r}: {part} does not fit a Windows version field (at most 65535)"
            )
    return major, minor, patch, 0


def string_values(version: str) -> dict[str, str]:
    """The StringFileInfo values, in the order PyInstaller writes them."""
    return {
        "CompanyName": COMPANY_NAME,
        "FileDescription": FILE_DESCRIPTION,
        "FileVersion": version,
        "InternalName": INTERNAL_NAME,
        "LegalCopyright": LEGAL_COPYRIGHT,
        "OriginalFilename": ORIGINAL_FILENAME,
        "ProductName": PRODUCT_NAME,
        "ProductVersion": version,
    }


def version_file(version: str) -> str:
    """The PyInstaller version file: a ``VSVersionInfo(...)`` expression."""
    numbers = numeric_version(version)
    strings = "\n".join(
        f"            StringStruct({name!r}, {value!r}),"
        for name, value in string_values(version).items()
    )
    # 0x40004: VOS_NT_WINDOWS32; 0x1: VFT_APP; 0x409/1200: US English, Unicode,
    # as in windows.rc.
    return f"""# neurowatch-ui.exe's Windows version information, written by
# scripts/windows_version_info.py for pyinstaller --version-file.
VSVersionInfo(
  ffi=FixedFileInfo(
    filevers={numbers!r},
    prodvers={numbers!r},
    mask=0x3F,
    flags=0x0,
    OS=0x40004,
    fileType=0x1,
    subtype=0x0,
    date=(0, 0),
  ),
  kids=[
    StringFileInfo(
      [
        StringTable(
          '040904B0',
          [
{strings}
          ],
        ),
      ]
    ),
    VarFileInfo([VarStruct('Translation', [0x0409, 1200])]),
  ],
)
"""


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=(__doc__ or "").splitlines()[0])
    parser.add_argument(
        "--version",
        help="the release version, for example v0.3.0-rc.1 (default: Cargo.toml's)",
    )
    parser.add_argument("--output", type=Path, required=True, help="the file to write")
    args = parser.parse_args(argv)
    version = text_version(args.version, workspace_version())
    args.output.write_text(version_file(version), encoding="utf-8")
    print(f"Windows version information for {ORIGINAL_FILENAME}: {PRODUCT_NAME} {version}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
