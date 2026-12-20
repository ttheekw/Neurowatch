"""The store packages in `packaging/` (Chocolatey, Snap, Flathub, TrueNAS)."""

from __future__ import annotations

import importlib.util
import re
import tomllib
from pathlib import Path
from types import ModuleType

import pytest

ROOT = Path(__file__).resolve().parent.parent
REPOSITORY = "https://github.com/ttheekw/Neurowatch"


def _script() -> ModuleType:
    path = ROOT / "scripts/update_store_packages.py"
    spec = importlib.util.spec_from_file_location("update_store_packages", path)
    assert spec and spec.loader
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


def _files() -> dict[str, str]:
    return {path: (ROOT / path).read_text(encoding="utf-8") for path in _script().FILES}


def _sums(version: str) -> dict[str, str]:
    names = (
        f"neurowatch_{version}-1_amd64.deb",
        f"neurowatch_{version}-1_arm64.deb",
        f"neurowatch-{version}-windows-x86_64-setup.exe",
    )
    return {name: f"{number:064x}" for number, name in enumerate(names, start=1)}


def test_the_update_script_rewrites_every_version_link_and_checksum() -> None:
    script = _script()
    before = _files()
    old = re.search(r"<version>([\d.]+)<", before[script.FILES[0]])
    assert old
    sums = _sums("9.8.7")
    after = script.updated(before, "9.8.7", sums)

    everything = "\n".join(after.values())
    assert old[1] not in everything, "every mention of the version is updated"
    old_sums = set(re.findall(r"\b[0-9a-f]{64}\b", "\n".join(before.values())))
    assert not old_sums & set(re.findall(r"\b[0-9a-f]{64}\b", everything))
    for name in sums:
        assert f"{REPOSITORY}/releases/download/v9.8.7/{name}" in everything

    # Each checksum stands beside its own file, not another's.
    flathub = after["packaging/flathub/io.github.ttheekw.neurowatch.yml"]
    pairs = re.findall(r"/v9\.8\.7/(\S+)\n +sha256: ([0-9a-f]{64})", flathub)
    assert dict(pairs) == {name: sums[name] for name in sums if name.endswith(".deb")}
    snap = after["packaging/snap/snap/snapcraft.yaml"]
    for arch in ("amd64", "arm64"):
        assert f"on {arch}: sha256/{sums[f'neurowatch_9.8.7-1_{arch}.deb']}" in snap


def test_the_update_script_refuses_a_release_without_the_files() -> None:
    script = _script()
    with pytest.raises(SystemExit, match="does not list"):
        script.updated(_files(), "9.8.7", {})


def test_all_stores_offer_the_same_version() -> None:
    files = _files()
    versions = {
        version
        for text in files.values()
        for version in re.findall(r"(?:download/v|app_version: |tag: \"|<version>)([\d.]+\d)", text)
    }
    assert len(versions) == 1
    project = tomllib.loads((ROOT / "pyproject.toml").read_text())["project"]["version"]
    released = tuple(int(part) for part in versions.pop().split("."))
    assert released <= tuple(int(part) for part in re.findall(r"\d+", project)[:3])


def test_chocolatey_never_uninstalls_a_plugin() -> None:
    """The plugins' entries are "NeuroWatch Motion …" and "NeuroWatch Detect …"."""
    tools = ROOT / "packaging/chocolatey/neurowatch/tools"
    for name in ("chocolateyinstall.ps1", "chocolateyuninstall.ps1"):
        assert "'NeuroWatch version *'" in (tools / name).read_text()
    installer = (ROOT / "scripts/installer/windows.iss").read_text()
    assert "UninstallDisplayName" not in installer, (
        "Inno Setup's default name, 'NeuroWatch version X', is what the package looks for"
    )


def test_snap_keeps_recordings_out_of_the_folder_snapd_copies() -> None:
    launcher = (ROOT / "packaging/snap/snap/local/neurowatch-snap").read_text()
    assert 'HOME="$SNAP_REAL_HOME"' in launcher
    for name in ("CONFIG", "DATA", "STATE", "CACHE"):
        assert f'XDG_{name}_HOME="$SNAP_USER_COMMON/' in launcher
    assert (ROOT / "packaging/snap/snap/local/neurowatch-snap").stat().st_mode & 0o111


def test_flatpak_windows_share_the_recorders_pictures() -> None:
    manifest = (ROOT / "packaging/flathub/io.github.ttheekw.neurowatch.yml").read_text()
    assert "--allow=per-app-dev-shm" in manifest
    metainfo = (ROOT / "scripts/installer/linux/neurowatch.metainfo.xml").read_text()
    # What the manifest renames to the app id must still be what the .deb has.
    for text in (">neurowatch.desktop</launchable>", ">neurowatch</icon>"):
        assert text in manifest and text in metainfo


def test_the_stores_screenshot_is_in_the_repository() -> None:
    metainfo = (ROOT / "scripts/installer/linux/neurowatch.metainfo.xml").read_text()
    images = re.findall(r"<image>(\S+)</image>", metainfo)
    assert images
    base = "https://raw.githubusercontent.com/ttheekw/Neurowatch/main/"
    for image in images:
        assert image.startswith(base) and image.endswith(".png")
        assert (ROOT / image.removeprefix(base)).is_file()


def test_the_store_not_the_app_offers_updates() -> None:
    manifest = (ROOT / "packaging/flathub/io.github.ttheekw.neurowatch.yml").read_text()
    launcher = (ROOT / "packaging/snap/snap/local/neurowatch-snap").read_text()
    assert "- --env=NW_UPDATE_CHECK=0" in manifest
    assert launcher.index("export NW_UPDATE_CHECK=0") < launcher.index("exec ")
