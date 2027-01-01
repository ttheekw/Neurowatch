"""Static contract tests for release packaging; nothing is built or published."""

from __future__ import annotations

import importlib.util
import inspect
import json
import os
import re
import shutil
import struct
import subprocess
import sys
import tomllib
import xml.etree.ElementTree as ET
from pathlib import Path
from urllib.parse import urlsplit

import pytest

ROOT = Path(__file__).resolve().parents[1]
WORKFLOWS = ROOT / ".github/workflows"
RELEASE_WORKFLOW = WORKFLOWS / "release.yml"
LINUX_SCRIPT = ROOT / "scripts/package_release_linux.sh"
WINDOWS_SCRIPT = ROOT / "scripts/package_windows.ps1"


def _block(text: str, key: str, indent: int) -> str:
    """Return the lines nested under ``key:`` at ``indent`` spaces (YAML is not a dependency)."""
    lines = text.splitlines()
    prefix = " " * indent + key + ":"
    for index, line in enumerate(lines):
        if line == prefix or line.startswith(prefix + " "):
            body = [line]
            for child in lines[index + 1 :]:
                stripped = child.strip()
                if stripped and not stripped.startswith("#"):
                    if len(child) - len(child.lstrip(" ")) <= indent:
                        break
                body.append(child)
            return "\n".join(body)
    raise AssertionError(f"{key!r} not found at indent {indent}")


def _jobs(text: str) -> dict[str, str]:
    jobs = _block(text, "jobs", 0)
    names = re.findall(r"^  ([A-Za-z0-9_-]+):$", jobs, re.MULTILINE)
    return {name: _block(jobs, name, 2) for name in names}


@pytest.fixture(scope="module")
def workflow() -> str:
    return RELEASE_WORKFLOW.read_text()


def _directly_invoked_shell_scripts(text: str) -> set[str]:
    scripts: set[str] = set()
    for match in re.finditer(r"(?m)^(\s*)run:\s*\|\s*$", text):
        indent = len(match.group(1))
        for line in text[match.end() :].splitlines():
            stripped = line.strip()
            if stripped and len(line) - len(line.lstrip(" ")) <= indent:
                break
            command = stripped.removeprefix("./")
            if command.startswith("scripts/") and command.split()[0].endswith(".sh"):
                scripts.add(command.split()[0])
    return scripts


def _git_index_modes(paths: set[str]) -> dict[str, str]:
    result = subprocess.run(
        ["git", "ls-files", "-s", *sorted(paths)],
        cwd=ROOT,
        capture_output=True,
        text=True,
        check=True,
    )
    modes: dict[str, str] = {}
    for line in result.stdout.splitlines():
        mode, _oid, _stage, path = line.split(maxsplit=3)
        modes[path] = mode
    return modes


def _dry_run(*args: str) -> list[str]:
    result = subprocess.run(
        ["bash", str(LINUX_SCRIPT), "--dry-run", "--out-dir", "/out", *args],
        capture_output=True,
        text=True,
        check=False,
    )
    assert result.returncode == 0, result.stderr
    return result.stdout.split()


# --- workflow trigger ----------------------------------------------------------


def test_release_workflow_does_not_build_on_branch_pushes(workflow: str) -> None:
    trigger = _block(workflow, "on", 0)
    assert "branches:" not in trigger and "pull_request:" not in trigger
    assert "- 'v*'" in trigger
    assert "types: [published]" in trigger
    assert "workflow_dispatch:" in trigger


def test_release_workflow_default_token_is_read_only(workflow: str) -> None:
    assert _block(workflow, "permissions", 0).split() == ["permissions:", "contents:", "read"]
    writers = [name for name, job in _jobs(workflow).items() if "contents: write" in job]
    assert writers == ["publish"]


def test_publish_job_is_guarded_to_tag_refs(workflow: str) -> None:
    publish = _jobs(workflow)["publish"]
    assert re.search(r"^    if: .*startsWith\(github\.ref, 'refs/tags/v'\)", publish, re.MULTILINE)
    assert "needs: [version, package-linux, package-windows, install-linux, docker]" in publish
    assert "github.event_name == 'push' || github.event_name == 'release'" in publish


def test_no_workflow_publishes_releases_on_branch_pushes() -> None:
    for path in sorted(WORKFLOWS.glob("*.y*ml")):
        text = path.read_text()
        trigger = _block(text, "on", 0)
        tag_only = [line.strip() for line in trigger.splitlines()] == [
            "on:",
            "push:",
            "tags:",
            "- 'v*'",
        ]
        for name, job in _jobs(text).items():
            if "gh release" not in job and "action-gh-release" not in job:
                continue
            guarded = re.search(r"^    if: .*refs/tags/", job, re.MULTILINE) is not None
            assert tag_only or guarded, f"{path.name}:{name} can publish from a branch push"


def test_workflow_direct_shell_scripts_are_executable_in_git_index(workflow: str) -> None:
    scripts = _directly_invoked_shell_scripts(workflow)
    assert scripts == {
        "scripts/package_release_linux.sh",
        "scripts/docker.sh",
        "scripts/docker_smoke.sh",
    }
    assert _git_index_modes(scripts) == dict.fromkeys(scripts, "100755")


# --- Windows installer smoke on pull requests ----------------------------------

INSTALLER_PR_WORKFLOW = WORKFLOWS / "windows-installer-pr.yml"


def _steps(job: str) -> dict[str, str]:
    """A job's steps by name (or action), comment lines left out."""
    body = job.split("\n    steps:\n", 1)[1]
    steps: dict[str, str] = {}
    for chunk in re.split(r"(?m)^      - ", body)[1:]:
        text = "\n".join(
            line.rstrip()
            for line in ("        " + chunk).splitlines()
            if line.strip() and not line.strip().startswith("#")
        )
        label = re.search(r"^        (?:name|uses): (.+)$", text, re.MULTILINE)
        assert label is not None, chunk
        steps[label.group(1)] = text
    return steps


def _path_filter(text: str) -> list[str]:
    paths = _block(_block(_block(text, "on", 0), "pull_request", 2), "paths", 4)
    return re.findall(r"^      - '([^']+)'$", paths, re.MULTILINE)


def _filtered(path: str, patterns: list[str]) -> bool:
    return any(
        path.startswith(pattern[:-2]) if pattern.endswith("/**") else path == pattern
        for pattern in patterns
    )


def test_installer_pr_workflow_runs_only_on_pull_requests_that_touch_packaging() -> None:
    text = INSTALLER_PR_WORKFLOW.read_text()
    trigger = _block(text, "on", 0)
    events = re.findall(r"^  ([a-z_]+):", trigger, re.MULTILINE)
    # pull_request, never pull_request_target: a fork's pull request never
    # gets this repository's secrets or a token that can write.
    assert events == ["pull_request"]
    paths = _path_filter(text)
    for path in (
        "scripts/installer/**",
        "scripts/smoke_windows_installer.ps1",
        "scripts/package_windows.ps1",
        ".github/workflows/release.yml",
        ".github/workflows/windows-installer-pr.yml",
    ):
        assert path in paths
    # Unrelated changes do not run it.
    for path in ("crates/nw-backend/src/lib.rs", "ui/neurowatch/main.py", "README.md", "docs/x"):
        assert not _filtered(path, paths), path
    # Tags and manual runs stay with release.yml, which keeps no pull request trigger.
    assert "pull_request" not in _block(RELEASE_WORKFLOW.read_text(), "on", 0)


def test_installer_pr_workflow_filter_covers_what_the_windows_package_reads() -> None:
    paths = _path_filter(INSTALLER_PR_WORKFLOW.read_text())
    package = WINDOWS_SCRIPT.read_text()
    smoke = (ROOT / "scripts/smoke_windows_installer.ps1").read_text()
    read = set(re.findall(r"Join-Path \$Root '((?:scripts|ui)/[^']+)'", package))
    read |= {f"scripts/{name}" for name in re.findall(r"Join-Path \$PSScriptRoot '([^']+)'", smoke)}
    assert {"scripts/installer/windows.iss", "scripts/smoke_release.py"} <= read
    missing = sorted(path for path in read if not _filtered(path, paths))
    assert missing == [], f"add to the pull request paths filter: {missing}"
    # The installer runs `neurowatch-ui.exe service ...` (stop, uninstall,
    # install --at-boot): the service code and the launcher that dispatches it.
    for path in ("ui/neurowatch/service/cli.py", "ui/neurowatch/app_launch.py", "uv.lock"):
        assert _filtered(path, paths), path


def test_installer_pr_workflow_signs_publishes_and_reads_no_secret_or_variable() -> None:
    text = INSTALLER_PR_WORKFLOW.read_text()
    code = "\n".join(line for line in text.splitlines() if not line.strip().startswith("#"))
    assert _block(text, "permissions", 0).split() == ["permissions:", "contents:", "read"]
    for forbidden in (
        "secrets.",
        "vars.",
        "signpath",
        "SIGNPATH",
        "Get-AuthenticodeSignature",
        "upload-artifact",
        "aws ",
        "s3://",
        "gh release",
        "action-gh-release",
        "docker push",
        "GITHUB_TOKEN",
        "github.token",
        "pull_request_target",
    ):
        assert forbidden not in code, forbidden
    assert not re.search(r":\s*write", code), "no write permission"
    assert "persist-credentials: false" in code
    [job] = _jobs(text).values()
    # The one official build, no matrix.
    assert "matrix" not in job
    build = _steps(job)["Build Windows installer and zip"]
    assert "-Edition" not in build
    # A test version, never a release tag.
    assert '-Version "0.0.0-pr.$env:PR_NUMBER"' in build


def test_installer_pr_workflow_builds_and_tests_as_the_release_does() -> None:
    release = _steps(_jobs(RELEASE_WORKFLOW.read_text())["package-windows"])
    [job] = _jobs(INSTALLER_PR_WORKFLOW.read_text()).values()
    pr = _steps(job)
    runs_on = re.compile(r"^    runs-on: (\S+)$", re.MULTILINE)
    release_job = _jobs(RELEASE_WORKFLOW.read_text())["package-windows"]
    assert runs_on.findall(job) == runs_on.findall(release_job) == ["windows-2022"]
    # The same toolchain set-up (MSVC, GStreamer and its checksum, Python, Rust).
    for label in (
        "Set up MSVC (x64)",
        "Install GStreamer (MSVC)",
        "actions/setup-python@6d4fd22b20465ccc0f7354476588e8df7c9ca0e0 # v7",
        "dtolnay/rust-toolchain@39008827e6b4319a349e9a42dfc90579dd25f1ca # stable",
    ):
        assert pr[label] == release[label], label
    checkout = "actions/checkout@3d3c42e5aac5ba805825da76410c181273ba90b1 # v7"
    assert checkout in pr and checkout in release
    # The same package script and the same smoke test, run last.
    assert "./scripts/package_windows.ps1" in pr["Build Windows installer and zip"]
    smoke = "Test silent install, packaged service and uninstall"
    assert pr[smoke] == release[smoke]
    assert list(pr)[-1] == smoke


# --- target matrix -------------------------------------------------------------


def test_linux_matrix_uses_native_x86_64_and_arm64_runners(workflow: str) -> None:
    job = _jobs(workflow)["package-linux"]
    targets = dict(re.findall(r"- arch: (\S+)\n\s+runner: (\S+)", job))
    formats = dict(re.findall(r"- arch: (\S+)\n\s+runner: \S+\n\s+formats: (\S+)", job))
    assert set(targets) == {"x86_64", "arm64"}
    assert re.fullmatch(r"ubuntu-[0-9.]+", targets["x86_64"])
    assert re.fullmatch(r"ubuntu-[0-9.]+-arm", targets["arm64"])
    # PySide6 manylinux aarch64 wheels require glibc 2.39 (Ubuntu 24.04).
    assert targets["arm64"] == "ubuntu-24.04-arm"
    assert "runs-on: ${{ matrix.runner }}" in job
    assert "scripts/package_release_linux.sh" in job
    assert '--arch "${{ matrix.arch }}"' in job
    assert '--format "${{ matrix.formats }}"' in job
    assert formats == {"x86_64": "portable,deb,rpm,arch", "arm64": "portable,deb,rpm"}
    assert "qemu" not in workflow.lower()


def test_windows_job_builds_x86_64_zip(workflow: str) -> None:
    job = _jobs(workflow)["package-windows"]
    assert re.search(r"runs-on: windows-\d+", job)
    assert "scripts/package_windows.ps1" in job
    assert "msvc-x86_64" in job


def test_release_builds_include_the_cloud_with_its_address(workflow: str) -> None:
    # The cloud is part of this repository: no private checkout. Its address
    # is fixed in the backend; a build takes no cloud setting.
    assert "NEUROWATCH_CLOUD_TOKEN" not in workflow
    assert "NEUROWATCH_CLOUD_URL" not in workflow and "NW_CLOUD_ENDPOINT" not in workflow
    link = (ROOT / "crates/nw-backend/src/cloud/link/mod.rs").read_text()
    assert 'pub const NEUROWATCH_CLOUD: &str = "https://neurowatch.app";' in link
    linux = _jobs(workflow)["package-linux"]
    assert "install_clang21.sh" in linux and "CXX=clang++-21" in linux


def test_publish_gathers_artifacts_checksums_and_uploads(workflow: str) -> None:
    job = _jobs(workflow)["publish"]
    assert "actions/download-artifact@" in job
    assert "pattern: release-*" in job and "merge-multiple: true" in job
    assert "sha256sum" in job
    assert "gh release create" in job and "--verify-tag" in job
    assert job.index("SHA256SUMS") < job.index("gh release create")
    for name in ("package-linux", "package-windows"):
        assert "name: release-" in _jobs(workflow)[name]


def test_publish_signs_the_checksums_keylessly_with_cosign(workflow: str) -> None:
    jobs = _jobs(workflow)
    job = jobs["publish"]
    assert "id-token: write" in job
    # The OIDC token goes to the publishing job only.
    assert [name for name, body in jobs.items() if "id-token: write" in body] == ["publish"]
    assert re.search(r"uses: sigstore/cosign-installer@[0-9a-f]{40} # v\d", job)
    assert "cosign sign-blob --yes --bundle SHA256SUMS.sigstore.json SHA256SUMS" in job
    assert job.index("Generate SHA256SUMS") < job.index("cosign sign-blob")
    assert job.index("cosign sign-blob") < job.index("gh release create")
    # The bundle is uploaded next to SHA256SUMS (dist/release/*).
    assert "dist/release/*" in job
    docs = (ROOT / "docs/releasing.md").read_text()
    assert "cosign verify-blob" in docs and "token.actions.githubusercontent.com" in docs
    assert "cosign verify-blob" in (ROOT / "README.md").read_text()


# --- package filenames and metadata --------------------------------------------


def test_linux_artifact_names_for_x86_64() -> None:
    assert _dry_run(
        "--version", "v1.4.0", "--arch", "x86_64", "--format", "deb,rpm,arch,portable"
    ) == [
        "/out/neurowatch_1.4.0-1_amd64.deb",
        "/out/neurowatch-1.4.0-1.x86_64.rpm",
        "/out/neurowatch-1.4.0-1-x86_64.pkg.tar.zst",
        "/out/neurowatch-1.4.0-linux-x86_64.tar.gz",
    ]


def test_linux_artifact_names_for_arm64_prerelease() -> None:
    assert _dry_run(
        "--version", "v2.0.0-rc.1", "--arch", "aarch64", "--format", "deb", "--format", "rpm"
    ) == [
        "/out/neurowatch_2.0.0~rc.1-1_arm64.deb",
        "/out/neurowatch-2.0.0~rc.1-1.aarch64.rpm",
    ]


@pytest.mark.parametrize(
    "args",
    [
        ("--arch", "x86_64", "--format", "deb"),
        ("--version", "1.0.0", "--format", "deb"),
        ("--version", "1.0.0", "--arch", "x86_64"),
        ("--version", "1.0", "--arch", "x86_64", "--format", "deb"),
        ("--version", "1.0.0", "--arch", "riscv64", "--format", "deb"),
        ("--version", "1.0.0", "--arch", "x86_64", "--format", "snap"),
        # Arch Linux is x86_64 only.
        ("--version", "1.0.0", "--arch", "arm64", "--format", "arch"),
    ],
)
def test_linux_script_rejects_invalid_arguments(args: tuple[str, ...]) -> None:
    result = subprocess.run(
        ["bash", str(LINUX_SCRIPT), "--dry-run", *args],
        capture_output=True,
        text=True,
        check=False,
    )
    assert result.returncode != 0


def test_linux_script_is_valid_bash() -> None:
    subprocess.run(["bash", "-n", str(LINUX_SCRIPT)], check=True)


def test_linux_script_declares_distro_runtime_dependencies() -> None:
    text = LINUX_SCRIPT.read_text()
    for dep in ("libsoup-3.0-0", "libva2", "libxcb-cursor0"):
        assert dep in text
    for dep in ("libsoup3", "libva", "xcb-util-cursor"):
        assert dep in text
    assert 'bash "$ROOT/scripts/build_release_gstreamer.sh"' in text
    assert '"$BUNDLE_DIR/gstreamer/lib/"' in text
    assert "Depends: $(join_by ', ' \"${DEB_DEPENDS[@]}\")" in text
    assert "Requires:       $(join_by ' ' \"${RPM_REQUIRES[@]}\")" in text
    assert 'echo "depend = $dep"' in text


def test_linux_release_builder_installs_the_qt_xcb_dependencies(workflow: str) -> None:
    linux = _jobs(workflow)["package-linux"]
    install = linux.split("- name: Install build dependencies", 1)[1].split("- name:", 1)[0]
    for package in (
        "libxkbcommon-x11-0",
        "libxcb-cursor0",
        "libxcb-image0",
        "libxcb-icccm4",
        "libxcb-keysyms1",
        "libxcb-shape0",
        "libxcb-util1",
        "libxcb-render-util0",
        "libxcb-xkb1",
    ):
        assert package in install, f"Qt X11 dependency missing from the release builder: {package}"


@pytest.mark.parametrize(
    ("array", "dependencies"),
    [
        (
            "DEB_DEPENDS",
            {
                "libxkbcommon-x11-0",
                "libxcb-cursor0",
                "libxcb-image0",
                "libxcb-icccm4",
                "libxcb-keysyms1",
                "libxcb-shape0",
                "libxcb-util1",
                "libxcb-render-util0",
                "libxcb-xkb1",
            },
        ),
        (
            "RPM_REQUIRES",
            {
                "libxkbcommon-x11",
                "xcb-util-cursor",
                "xcb-util-image",
                "xcb-util-wm",
                "xcb-util-keysyms",
                "xcb-util-renderutil",
                "xcb-util",
                "libxcb",
            },
        ),
        (
            "ARCH_DEPENDS",
            {
                "libxkbcommon-x11",
                "xcb-util-cursor",
                "xcb-util-image",
                "xcb-util-wm",
                "xcb-util-keysyms",
                "xcb-util-renderutil",
                "xcb-util",
                "libxcb",
            },
        ),
    ],
)
def test_native_packages_declare_qt_xcb_runtime_libraries(
    array: str, dependencies: set[str]
) -> None:
    match = re.search(rf"^{array}=\((.*?)^\)", LINUX_SCRIPT.read_text(), re.MULTILINE | re.DOTALL)
    assert match is not None
    assert dependencies <= set(match[1].split())


def test_linux_script_builds_from_root_pyproject_with_pyinstaller() -> None:
    text = LINUX_SCRIPT.read_text()
    assert "--locked --no-dev --no-emit-project" in text
    assert "pip install --require-hashes" in text
    assert 'pip install --no-deps "$ROOT"' in text
    assert "--collect-data neurowatch" in text
    assert "--copy-metadata neurowatch" in text
    assert "cargo build" in text and '-p "${NW_BACKEND_PACKAGE:-nw-backend}"' in text
    assert 'BACKEND_MANIFEST="${NW_BACKEND_MANIFEST:-$ROOT/Cargo.toml}"' in text
    # The cloud's UI is bundled; its entry point is in the neurowatch metadata.
    # The cloud's UI modules, some imported only when used.
    assert "--collect-submodules neurowatch.cloud" in text
    assert "NW_UI_EXTENSION" not in text and "NW_EXTRA_LICENSE_FILE" not in text
    assert "packages are built natively" in text


def test_linux_packages_install_launcher_desktop_file_and_backend() -> None:
    text = LINUX_SCRIPT.read_text()
    assert 'INSTALL_PREFIX="/opt/neurowatch"' in text
    assert 'ln -s "$INSTALL_PREFIX/neurowatch" "$STAGE/usr/bin/neurowatch"' in text
    assert "/usr/share/applications/neurowatch.desktop" in text
    assert "[Desktop Entry]" in text and "Exec=neurowatch" in text
    install = 'install -m 0755 "$BACKEND_TARGET/release/nw-backend" "$BUNDLE_DIR/bin/nw-backend"'
    assert install in text


def test_deb_prefers_the_real_alsa_library() -> None:
    # Ubuntu 24.04+ / Debian 13 satisfy a bare "libasound2" with a stub
    # (liboss4-salsa-asound2) that GStreamer's ALSA plugin cannot load.
    text = LINUX_SCRIPT.read_text()
    assert "'libasound2t64 | libasound2'" in text
    assert "'libasound2 | libasound2t64'" not in text


def test_linux_packages_carry_the_logo_and_software_centre_description() -> None:
    """Every Linux package (deb, rpm, Arch) installs the NeuroWatch logo and the
    AppStream file software centres show when the package is double-clicked."""
    text = LINUX_SCRIPT.read_text()
    assert "Icon=neurowatch\n" in text and "Name=NeuroWatch\n" in text
    linux = ROOT / "scripts/installer/linux"
    sizes = (48, 64, 128, 256)
    for size in sizes:
        assert (linux / f"icons/neurowatch-{size}.png").read_bytes()[:4] == b"\x89PNG"
    assert "for size in 48 64 128 256; do" in text
    assert '"$STAGE$ICON_DIR/scalable/apps/neurowatch.svg"' in text
    assert 'APP_ID="io.github.ttheekw.neurowatch"' in text
    metainfo = (linux / "neurowatch.metainfo.xml").read_text()
    assert "<id>io.github.ttheekw.neurowatch</id>" in metainfo
    assert '<launchable type="desktop-id">neurowatch.desktop</launchable>' in metainfo
    assert '<icon type="stock">neurowatch</icon>' in metainfo
    # The build fills in its own licence and release.
    assert "<project_license>$PKG_LICENSE</project_license>" in text
    assert '<release version=\\"$VERSION\\" date=\\"$RELEASE_DATE\\"/>' in text
    # The rpm lists its files; deb and Arch package the whole stage.
    rpm = text[text.index("%files") : text.index("SPEC\n", text.index("%files"))]
    for size in sizes:
        assert f"$ICON_DIR/{size}x{size}/apps/neurowatch.png" in rpm
    assert "$ICON_DIR/scalable/apps/neurowatch.svg" in rpm and "$METAINFO" in rpm


def _metainfo_bullets(xml: str) -> list[str]:
    root = ET.fromstring(xml)
    return [" ".join((li.text or "").split()) for li in root.iter("li")]


def test_software_centre_description_is_the_same_for_every_package(tmp_path: Path) -> None:
    """One official build: the software centre listing makes no camera limit
    claim (the limit comes from the license at run time), and the build only
    fills in the licence and the release, never an edition."""
    source = (ROOT / "scripts/installer/linux/neurowatch.metainfo.xml").read_text()
    description = source[source.index("<description>") : source.index("</description>")]
    assert "camera limit" not in description.lower()
    assert "unlimited" not in description.lower()
    assert "Free and open source" in _metainfo_bullets(source)

    text = LINUX_SCRIPT.read_text()
    assert "METAINFO_EDITION" not in text
    assert "--edition" not in text
    staged = tmp_path / "staged.metainfo.xml"
    staged.write_text(source)
    if shutil.which("appstreamcli"):
        for path in (ROOT / "scripts/installer/linux/neurowatch.metainfo.xml", staged):
            result = subprocess.run(
                ["appstreamcli", "validate", "--no-net", str(path)],
                capture_output=True,
                text=True,
                check=False,
            )
            assert result.returncode == 0, result.stdout + result.stderr


def test_linux_launcher_opens_the_ui_and_leaves_the_service_running() -> None:
    # The backend is a background service the UI starts (neurowatch.service):
    # it keeps recording after the UI closes, so the launcher never stops it.
    text = LINUX_SCRIPT.read_text()
    launcher = text[text.index("<<'LAUNCH'") : text.index("\nLAUNCH\n")]
    assert 'exec "$BASE/app/neurowatch-ui/neurowatch-ui" "$@"' in launcher
    assert "kill" not in launcher and 'nw-backend" &' not in launcher


# --- Windows -------------------------------------------------------------------


def test_windows_script_installs_root_project_not_ui_subdir() -> None:
    text = WINDOWS_SCRIPT.read_text()
    assert "'--no-deps', $Root)" in text
    assert "'--require-hashes'" in text
    assert "$Root/ui" not in text
    assert "--collect-data', 'neurowatch'" in text


def test_windows_script_bundles_gstreamer_runtime() -> None:
    text = WINDOWS_SCRIPT.read_text()
    assert "GSTREAMER_1_0_ROOT_MSVC_X86_64" in text
    assert "lib/gstreamer-1.0/*.dll" in text
    assert "gst-plugin-scanner.exe" in text


def test_the_service_runs_the_bundled_gstreamer(tmp_path, monkeypatch) -> None:
    # The tray may start the service at login without the launcher, so the
    # service manager (not the launcher) points the backend at the bundle's
    # GStreamer runtime.
    from neurowatch.service.manager import bundled_gstreamer_env

    (tmp_path / "gstreamer" / "bin").mkdir(parents=True)
    env = bundled_gstreamer_env(tmp_path)
    assert env["GST_PLUGIN_SYSTEM_PATH_1_0"].endswith("gstreamer-1.0")
    assert env["GST_PLUGIN_SCANNER_1_0"].startswith(str(tmp_path / "gstreamer" / "libexec"))


def test_linux_bundle_ignores_pyinstaller_libraries_and_uses_writable_cache(tmp_path, monkeypatch):
    from neurowatch.service import manager

    monkeypatch.setattr(manager, "IS_WINDOWS", False)
    # PyInstaller's bundle folder, on LD_LIBRARY_PATH as its bootloader leaves it.
    monkeypatch.setattr(sys, "_MEIPASS", "/tmp/pyinstaller/_internal", raising=False)
    monkeypatch.setenv("LD_LIBRARY_PATH", "/tmp/pyinstaller/_internal")
    monkeypatch.delenv("LD_LIBRARY_PATH_ORIG", raising=False)
    monkeypatch.setenv("GST_PLUGIN_PATH_1_0", "/usr/lib/old-gstreamer-plugins")
    cache = tmp_path / "user-cache"
    monkeypatch.setenv("XDG_CACHE_HOME", str(cache))
    bundle = tmp_path / "read-only-install"
    (bundle / "gstreamer").mkdir(parents=True)
    env = manager.bundled_gstreamer_env(bundle)
    assert env["LD_LIBRARY_PATH"] == str(bundle / "gstreamer/lib")
    assert env["GST_PLUGIN_PATH_1_0"] == str(bundle / "gstreamer/lib/gstreamer-1.0")
    assert Path(env["GST_REGISTRY_1_0"]).is_relative_to(cache)


def test_windows_bundle_uses_app_local_runtime_and_user_cache(tmp_path, monkeypatch):
    from neurowatch.service import manager

    monkeypatch.setattr(manager, "IS_WINDOWS", True)
    monkeypatch.setenv("LOCALAPPDATA", str(tmp_path / "user-data"))
    (tmp_path / "gstreamer").mkdir()
    env = manager.bundled_gstreamer_env(tmp_path)
    assert "LD_LIBRARY_PATH" not in env
    assert env["PATH"].startswith(str(tmp_path / "gstreamer/bin"))
    assert env["GST_PLUGIN_SCANNER_1_0"].endswith(".exe")
    assert env["GIO_MODULE_DIR"] == str(tmp_path / "gstreamer/lib/gio/modules")
    assert Path(env["GST_REGISTRY_1_0"]).is_relative_to(tmp_path / "user-data")


def test_release_requires_install_checks(workflow):
    jobs = _jobs(workflow)
    assert "scripts/smoke_release.py" in jobs["package-linux"]
    assert "scripts/smoke_windows_installer.ps1" in jobs["package-windows"]
    assert "scripts/smoke_linux_package.sh" in jobs["install-linux"]
    assert "dist/release/*-setup.exe" in jobs["package-windows"]


def test_every_linux_package_format_has_native_install_coverage(workflow: str) -> None:
    install = _jobs(workflow)["install-linux"]
    entries = {
        (image, package_format, arch, runner)
        for image, package_format, arch, runner in re.findall(
            r"\{image: '([^']+)', digest: 'sha256:[0-9a-f]{64}', "
            r"format: (\w+), arch: (\w+), runner: ([^}]+)\}",
            install,
        )
    }
    for arch, runner in (("x86_64", "ubuntu-24.04"), ("arm64", "ubuntu-24.04-arm")):
        assert ("fedora:43", "rpm", arch, runner) in entries
        assert any(
            package_format == "deb" and entry_arch == arch and entry_runner == runner
            for _image, package_format, entry_arch, entry_runner in entries
        )
    # Arch Linux is x86_64 only; the official image has no arm64 variant.
    assert ("archlinux:base", "arch", "x86_64", "ubuntu-24.04") in entries
    assert not any(fmt == "arch" and arch == "arm64" for _i, fmt, arch, _r in entries)


def test_windows_installer_code_section_has_no_ini_style_comments() -> None:
    # Inside [Code] (Pascal), a line starting with ";" is a syntax error
    # ("'BEGIN' expected"); comments there are // or { }.
    script = (ROOT / "scripts/installer/windows.iss").read_text()
    code = script[script.index("[Code]") :]
    assert not [line for line in code.splitlines() if line.lstrip().startswith(";")]


def test_every_build_lists_its_own_files_and_only_portable_copies_clean_themselves() -> None:
    # An update must leave nothing of the old version: copying over it kept a
    # neurowatch-<old>.dist-info and the window showed the old version.
    linux = LINUX_SCRIPT.read_text()
    listing = linux.index('> "$BUNDLE_DIR/.neurowatch-files"')
    assert listing < linux.index('cp -a "$BUNDLE_DIR/." "$STAGE$INSTALL_PREFIX/"')
    assert "find app bin gstreamer" in linux
    portable = linux[linux.index("build_portable() {") : linux.index("build_deb() {")]
    assert portable.index('touch "$BUNDLE_DIR/.portable"') < portable.index("tar -C")
    assert portable.index("tar -C") < portable.index('rm -f "$BUNDLE_DIR/.portable"')
    windows = WINDOWS_SCRIPT.read_text()
    assert "foreach ($dir in @('app', 'bin', 'gstreamer'))" in windows
    assert windows.index("'.neurowatch-files'") < windows.index("Compress-Archive")
    marker = windows.index("$PortableMarker = Join-Path $BundleRoot '.portable'")
    unmarked = windows.index("Remove-Item -Force $PortableMarker")
    zipped = windows.index("Compress-Archive")
    assert marker < zipped < unmarked < windows.index("Invoke-Native $ISCC")
    main = (ROOT / "ui/neurowatch/main.py").read_text()
    cleaned = main.index("leftovers = clean_portable_copy()")
    assert cleaned < main.index('if launch.mode == "service":')


def test_linux_packages_announce_updates_and_remove_leftovers() -> None:
    linux = LINUX_SCRIPT.read_text()
    deb = linux[linux.index("build_deb() {") : linux.index("build_rpm() {")]
    assert 'neurowatch_update_notice "$2"' in deb and 'DEBIAN/preinst"' in deb
    postinst = deb[deb.index('"$GPU_ACCESS" "$LEFTOVERS"') : deb.index('DEBIAN/postinst"')]
    assert "neurowatch_remove_leftovers" in postinst
    rpm = linux[linux.index("build_rpm() {") : linux.index("build_arch() {")]
    pre = rpm[rpm.index("\n%pre\n") : rpm.index("\n%post\n")]
    assert 'neurowatch_update_notice "" "$RPM_VERSION"' in pre
    posttrans = rpm[rpm.index("\n%posttrans\n") : rpm.index("\n%postun\n")]
    assert "neurowatch_remove_leftovers" in posttrans
    arch = linux[linux.index("build_arch() {") :]
    assert "pre_upgrade() {\\n    neurowatch_update_notice" in arch
    assert arch.count("neurowatch_remove_leftovers") == 2  # post_install, post_upgrade
    # Inside rpm scriptlets a percent sign is a macro.
    assert "%" not in (ROOT / "scripts/installer/linux/leftovers.sh").read_text()
    smoke = (ROOT / "scripts/smoke_linux_package.sh").read_text()
    assert "--reinstall" in smoke and "The update left old files behind" in smoke


def test_the_packaged_app_starts_another_copy_of_itself_afresh() -> None:
    """The window starts the tray after putting the system's library path back;
    PyInstaller must then set the bundle's up again in the new process."""
    entry = (ROOT / "scripts/entrypoints/neurowatch_ui.py").read_text()
    reset = entry.index('os.environ["PYINSTALLER_RESET_ENVIRONMENT"] = "1"')
    assert entry.index("\nrestore_host_environment()") < reset < entry.index("import main")
    # The variable exists since PyInstaller 6.9.
    linux = (ROOT / "scripts/package_release_linux.sh").read_text()
    major, minor = re.search(r"pyinstaller==(\d+)\.(\d+)", linux).groups()
    assert (int(major), int(minor)) >= (6, 9)


def test_linux_window_uses_the_systems_cxx_and_x11_libraries() -> None:
    # The build machine's older copies, loaded first, leave a newer system's
    # Mesa without OpenGL and Qt aborts with "Could not initialize GLX".
    linux = (ROOT / "scripts/package_release_linux.sh").read_text()
    bundled = linux.index('"$BUNDLE_DIR/app/neurowatch-ui"\n')
    removal = linux[bundled : linux.index("LAUNCH", bundled)]
    removal = removal[removal.index("rm -f ") :]
    for library in ("libstdc++.so.6", "libgcc_s.so.1", "libX11.so.6", "libX11-xcb.so.1"):
        assert library in removal
    # The release opens the window on every distribution it installs on.
    smoke = (ROOT / "scripts/smoke_linux_package.sh").read_text()
    assert "smoke_linux_window.sh /opt/neurowatch" in smoke
    assert "GPU preview renderer" in (ROOT / "scripts/smoke_linux_window.sh").read_text()
    surface = (ROOT / "ui/neurowatch/widgets/gpu_video_surface.py").read_text()
    assert "GPU preview renderer" in surface, "the line the check waits for"


@pytest.mark.skipif(shutil.which("sh") is None, reason="needs a POSIX shell")
def test_linux_leftover_cleanup_removes_only_unlisted_program_files(tmp_path: Path) -> None:
    internal = tmp_path / "app/neurowatch-ui/_internal"
    for name in ("neurowatch-0.1.2.dist-info", "neurowatch-0.1.4.dist-info"):
        (internal / name).mkdir(parents=True)
        (internal / name / "METADATA").write_text("")
    (tmp_path / "bin").mkdir()
    (tmp_path / "bin/nw-backend").write_text("")
    (tmp_path / "bin/name with space").write_text("")
    (tmp_path / "bin/backend-link").symlink_to("nw-backend")
    (tmp_path / "gstreamer/lib/old").mkdir(parents=True)
    (tmp_path / "gstreamer/lib/old/libgstold.so").write_text("")
    (tmp_path / "gstreamer/lib/kept-empty").mkdir()
    (tmp_path / "notes.txt").write_text("")
    listed = [
        "app/", "app/neurowatch-ui/", "app/neurowatch-ui/_internal/",
        "app/neurowatch-ui/_internal/neurowatch-0.1.4.dist-info/",
        "app/neurowatch-ui/_internal/neurowatch-0.1.4.dist-info/METADATA",
        "bin/", "bin/backend-link", "bin/name with space", "bin/nw-backend",
        "gstreamer/", "gstreamer/lib/", "gstreamer/lib/kept-empty/",
    ]  # fmt: skip
    (tmp_path / ".neurowatch-files").write_text("\n".join(listed) + "\n")
    script = ROOT / "scripts/installer/linux/leftovers.sh"
    result = subprocess.run(
        ["sh", "-c", f'set -e; . "{script}"; neurowatch_remove_leftovers "$1"', "sh", tmp_path],
        capture_output=True,
        text=True,
        check=True,
    )
    assert "removed 2 file(s) left over from an earlier version" in result.stdout
    assert not (internal / "neurowatch-0.1.2.dist-info").exists()
    assert not (tmp_path / "gstreamer/lib/old").exists()
    for kept in [*listed, "notes.txt"]:
        assert (tmp_path / kept).exists() or (tmp_path / kept).is_symlink(), kept


def test_linux_packages_restart_a_running_service_on_the_new_version() -> None:
    linux = LINUX_SCRIPT.read_text()
    assert 'RESTART="$(cat "$LINUX_FILES/restart-service.sh")"' in linux
    deb = linux[linux.index("build_deb() {") : linux.index("build_rpm() {")]
    postinst = deb[
        deb.index('"$GPU_ACCESS" "$LEFTOVERS" "$RESTART"') : deb.index('DEBIAN/postinst"')
    ]
    # After the old version's leftovers are gone: the new files are all in place.
    assert postinst.index("neurowatch_remove_leftovers") < postinst.index(
        "neurowatch_restart_services"
    )
    rpm = linux[linux.index("build_rpm() {") : linux.index("build_arch() {")]
    posttrans = rpm[rpm.index("\n%posttrans\n") : rpm.index("\n%postun\n")]
    assert "$RESTART" in posttrans
    assert posttrans.index("neurowatch_remove_leftovers\n") < posttrans.index(
        "neurowatch_restart_services"
    )
    arch = linux[linux.index("build_arch() {") :]
    upgrade = arch[arch.index("post_upgrade() {") : arch.index("post_remove() {")]
    assert "neurowatch_restart_services" in upgrade
    helper = (ROOT / "scripts/installer/linux/restart-service.sh").read_text()
    assert "%" not in helper, "a percent sign is a macro in rpm scriptlets"
    assert "service restart --no-autostart" in helper, "changes nothing about what starts at login"


@pytest.mark.skipif(
    shutil.which("sh") is None
    or not Path("/proc/self/exe").exists()
    or shutil.which("sleep") is None,
    reason="needs a POSIX shell and /proc",
)
def test_linux_restart_finds_each_running_backend_once_and_restarts_it_as_it_ran(
    tmp_path: Path,
) -> None:
    root = tmp_path / "opt"
    (root / "bin").mkdir(parents=True)
    # A shell waiting for input stands in for the backend. Not `sleep`: where the
    # coreutils are one program (uutils), a copy under another name refuses to run.
    shell = "/bin/sh"
    shutil.copy(shell, root / "bin/nw-backend")
    called = tmp_path / "called"
    launcher = root / "neurowatch"
    launcher.write_text(
        f'#!/bin/sh\n{{ echo "args: $*"; env; }} >> "{called}"\necho ---- >> "{called}"\n'
    )
    launcher.chmod(0o755)
    backend = [str(root / "bin/nw-backend"), "-c", "read _"]
    env = {"PATH": "/usr/bin:/bin", "HOME": str(tmp_path)}
    running = [
        # A supervisor and the backend it supervises: one service.
        subprocess.Popen(
            backend,
            stdin=subprocess.PIPE,
            env={**env, "NW_IPC_ENDPOINT": "unix:/a.sock", "NW_CONFIG": "/c.json", "SECRET": "x"},
        ),
        subprocess.Popen(
            backend,
            stdin=subprocess.PIPE,
            env={**env, "NW_IPC_ENDPOINT": "unix:/a.sock", "NW_SUPERVISED": "1"},
        ),
        # Another service of the same user (its own endpoint).
        subprocess.Popen(
            backend, stdin=subprocess.PIPE, env={**env, "NW_IPC_ENDPOINT": "unix:/b.sock"}
        ),
    ]
    try:
        # The update replaced the binary: the running ones are "(deleted)".
        replacement = root / "bin/nw-backend.new"
        shutil.copy(shell, replacement)
        replacement.replace(root / "bin/nw-backend")
        script = ROOT / "scripts/installer/linux/restart-service.sh"
        result = subprocess.run(
            ["sh", "-c", f'set -e; . "{script}"; neurowatch_restart_services "$1"', "sh", root],
            capture_output=True,
            text=True,
            check=True,
        )
    finally:
        for process in running:
            process.kill()
            process.communicate()
    assert result.stdout.count("runs the new version") == 2, result.stdout
    runs = [run for run in called.read_text().split("----\n") if run.strip()]
    assert len(runs) == 2
    endpoints = sorted(
        line for run in runs for line in run.splitlines() if line.startswith("NW_IPC_ENDPOINT=")
    )
    assert endpoints == ["NW_IPC_ENDPOINT=unix:/a.sock", "NW_IPC_ENDPOINT=unix:/b.sock"]
    for run in runs:
        assert run.startswith("args: service restart --no-autostart")
        assert "SECRET=" not in run and "NW_SUPERVISED" not in run, (
            "only the service's own settings"
        )
    assert "NW_CONFIG=/c.json" in next(run for run in runs if "unix:/a.sock" in run)


def test_linux_restart_is_quiet_when_nothing_runs(tmp_path: Path) -> None:
    script = ROOT / "scripts/installer/linux/restart-service.sh"
    result = subprocess.run(
        ["sh", "-c", f'set -e; . "{script}"; neurowatch_restart_services "$1"', "sh", tmp_path],
        capture_output=True,
        text=True,
        check=True,
    )
    assert result.stdout == ""


def test_windows_installer_starts_a_service_that_was_running_again_after_an_update() -> None:
    script = (ROOT / "scripts/installer/windows.iss").read_text()
    prepare = script[
        script.index("function PrepareToInstall") : script.index("function AppProcesses")
    ]
    # Asked before the update stops it.
    assert prepare.index("ServiceWasRunning := ServiceRunning();") < prepare.index(
        "RunServiceCommand('stop')"
    )
    assert "Exec(Exe, 'service status'" in script
    post_install = script[script.index("procedure CurStepChanged") :]
    assert post_install.index("RemoveLeftovers();") < post_install.index("RestartService();")
    restart = script[
        script.index("procedure RestartService();") : script.index("function PrepareToInstall")
    ]
    assert "if not ServiceWasRunning then" in restart
    assert "RunServiceCommand('start --no-autostart')" in restart, "changes nothing about sign-in"
    assert "'--tray'" in restart
    assert "NeuroWatch is recording again on the new version." in script


def test_windows_installer_announces_updates_and_removes_leftovers() -> None:
    script = (ROOT / "scripts/installer/windows.iss").read_text()
    # The previous installation's version, before this one replaces the record.
    assert "{CDAA8C42-A8C6-4F7F-8A44-53B962D38052}_is1" in script
    assert "AppId={{CDAA8C42-A8C6-4F7F-8A44-53B962D38052}" in script
    assert "RegQueryStringValue(HKA, UninstallKey, 'DisplayVersion', PreviousVersion)" in script
    assert "CreateOutputMsgPage(wpWelcome, 'Update NeuroWatch'" in script
    assert "Your settings, cameras and recordings are kept." in script
    post_install = script[script.index("procedure CurStepChanged") :]
    assert "CurStep = ssPostInstall" in post_install and "RemoveLeftovers();" in post_install
    assert "'NeuroWatch was updated from '" in script
    # Never whole folders by name: NeuroWatch may share {app} with other programs.
    assert "[InstallDelete]" not in script
    assert "if AppFolderIsOwn(Root) then" in script
    assert "RemoveUnlisted(Root, 'app\\neurowatch-ui', Listed);" in script
    smoke = (ROOT / "scripts/smoke_windows_installer.ps1").read_text()
    assert "The update left old files behind" in smoke
    assert "Removed [1-9][0-9]* file\\(s\\) left over" in smoke


def _pascal_call_arguments(code: str, call: str) -> tuple[str, list[str]]:
    """The first ``call(...)`` in Inno Setup Pascal ``code``: its first argument
    as written and the rest as the strings Setup shows ('' is a quote, #13#10 a
    line break, + joins). Fails on anything else, so the text cannot drift
    into a form these tests do not read."""
    start = code.index(call + "(") + len(call) + 1
    args: list[str] = []
    current: list[str] = []
    raw = ""
    index = start
    while True:
        char = code[index]
        if char == "'":
            end = index + 1
            while True:
                end = code.index("'", end)
                if code[end + 1 : end + 2] == "'":
                    end += 2
                    continue
                break
            current.append(code[index + 1 : end].replace("''", "'"))
            index = end + 1
        elif char == "#":
            number = re.match(r"#(\d+)", code[index:])
            assert number is not None
            current.append(chr(int(number[1])))
            index += len(number[0])
        elif char in "+ \t\r\n":
            index += 1
        elif char in ",)":
            if not args and not raw:
                raw = "".join(current)
            args.append("".join(current))
            current = []
            index += 1
            if char == ")":
                return raw, args[1:]
        elif not args:
            # The first argument is a page ID, not a string.
            ident = re.match(r"\w+", code[index:])
            assert ident is not None, code[index : index + 40]
            raw = ident[0]
            index += len(raw)
        else:
            raise AssertionError(f"Unexpected Pascal in {call}: {code[index : index + 40]!r}")


def _internet_use_page() -> tuple[str, list[str], str]:
    script = (ROOT / "scripts/installer/windows.iss").read_text()
    code = script[script.index("[Code]") :]
    procedure = code[code.index("procedure AddInternetUsePage();") :]
    procedure = procedure[: procedure.index("\nend;") + 5]
    after, (caption, description, sub_caption, text) = _pascal_call_arguments(
        procedure, "CreateOutputMsgMemoPage"
    )
    return after, [caption, description, sub_caption], text


def test_windows_installer_tells_what_neurowatch_does_on_the_internet() -> None:
    # The text must say what the update check really does: the same address,
    # user agent and interval as the code (models/updates.py, update_notice.py).
    from neurowatch.models import updates
    from neurowatch.widgets import update_notice

    _after, (caption, _description, _sub), text = _internet_use_page()
    assert caption == "Internet use"
    assert updates.CATALOG_URL in text
    assert urlsplit(updates.CATALOG_URL).hostname == "neurowatch.app"
    agent = re.search(r'"User-Agent": "([^"]+)"', inspect.getsource(updates.read_latest))
    assert agent is not None and f"the name {agent[1]}" in text
    assert update_notice.CHECK_INTERVAL_MS == 60 * 60 * 1000
    assert "when the window opens and about once an hour after that" in text
    # What it does not send, and that it is the only automatic connection.
    assert "does not contain your NeuroWatch version, cameras, recordings" in text
    assert "only connection NeuroWatch makes to the internet by itself" in text
    assert "Video, recordings and camera events leave this computer only if you set" in text
    # Plain text the wizard shows as is: no RTF, no characters an AnsiString
    # page would garble, no dashes standing in for punctuation.
    assert text.isascii() and not text.startswith("{\\rtf")
    assert not re.search(r"\bbeta\b", text, re.IGNORECASE)


def test_windows_installer_does_not_promise_an_update_check_switch_the_app_lacks() -> None:
    # The page may only say the check can be turned off once the app can.
    _after, _labels, text = _internet_use_page()
    claims_switch = re.search(r"\b(turn|switch)(ed)? (it |the check )?off\b", text, re.I)
    has_switch = (ROOT / "ui/neurowatch/service/update_prefs.py").exists()
    assert has_switch or not claims_switch, "the update check has no off switch on this branch"


def test_windows_installer_internet_use_page_comes_before_install_on_every_run() -> None:
    script = (ROOT / "scripts/installer/windows.iss").read_text()
    after, _labels, _text = _internet_use_page()
    # Right after the license (which every run shows), before the folder,
    # tasks and Ready pages, so before anything is copied.
    assert after == "wpLicense"
    assert re.search(r"^LicenseFile=", script, re.MULTILINE)
    before_install = {
        "wpWelcome", "wpLicense", "wpPassword", "wpInfoBefore", "wpUserInfo",
        "wpSelectDir", "wpSelectComponents", "wpSelectProgramGroup", "wpSelectTasks",
    }  # fmt: skip
    assert after in before_install
    # On new installs and updates alike, beside the update page, not instead of it.
    wizard = script[script.index("procedure InitializeWizard();") :]
    wizard = wizard[: wizard.index("\nend;")]
    lines = [line.strip() for line in wizard.splitlines()]
    assert lines[1:3] == ["begin", "AddInternetUsePage();"]
    assert "CreateOutputMsgPage(wpWelcome, 'Update NeuroWatch'" in wizard


def test_windows_installer_internet_use_page_never_holds_up_a_silent_install() -> None:
    # /SILENT and /VERYSILENT skip wizard pages; a page that only shows text
    # and code that never asks or waits keeps it that way.
    script = (ROOT / "scripts/installer/windows.iss").read_text()
    code = script[script.index("[Code]") :]
    procedure = code[code.index("procedure AddInternetUsePage();") :]
    procedure = procedure[: procedure.index("\nend;")]
    assert "MsgBox" not in procedure and "SuppressibleMsgBox" not in procedure
    for asks in ("CreateInputQueryPage", "CreateInputOptionPage", "CreateInputDirPage"):
        assert asks not in script
    for gate in ("function ShouldSkipPage", "function NextButtonClick"):
        assert gate not in code
    assert not re.search(r"^Disable(Ready|Finished)Page=no", script, re.MULTILINE)
    smoke = (ROOT / "scripts/smoke_windows_installer.ps1").read_text()
    assert smoke.count("'/VERYSILENT', '/SUPPRESSMSGBOXES'") >= 2


def test_windows_installer_recognizes_every_packaged_top_level_entry() -> None:
    package = WINDOWS_SCRIPT.read_text()
    installer = (ROOT / "scripts/installer/windows.iss").read_text()
    packaged = {
        name.casefold()
        for name in re.findall(r"Join-Path \$(?:BundleDir|BundleRoot) '([^']+)'", package)
        if "/" not in name and "\\" not in name
    }
    # The portable marker is removed before the installer is compiled.
    assert "Remove-Item -Force $PortableMarker" in package
    packaged.discard(".portable")
    assert "third_party_notices.md" in packaged
    classification = installer.split("function IsOwnTopLevel", 1)[1].split(
        "function AppFolderIsOwn", 1
    )[0]
    recognized = set(re.findall(r"Lower = '([^']+)'", classification))
    manifest = re.search(r"ManifestName = '([^']+)'", installer)
    assert manifest is not None
    recognized.add(manifest[1])
    assert not (packaged - recognized), (
        f"The installer mistakes bundle entries for unrelated files: {packaged - recognized}"
    )


def test_windows_exe_and_installer_carry_the_app_logo() -> None:
    icon = ROOT / "ui/neurowatch/resources/icons/neurowatch.ico"
    assert icon.read_bytes()[:4] == b"\x00\x00\x01\x00", "an ICO file"
    script = WINDOWS_SCRIPT.read_text()
    assert "$AppIcon = Join-Path $Root 'ui/neurowatch/resources/icons/neurowatch.ico'" in script
    assert "'--icon', $AppIcon," in script  # the .exe: shortcuts, Add/Remove Programs
    assert '"/DAppIcon=$AppIcon",' in script
    installer = (ROOT / "scripts/installer/windows.iss").read_text()
    assert "SetupIconFile={#AppIcon}" in installer
    assert "UninstallDisplayIcon={app}\\app\\neurowatch-ui\\neurowatch-ui.exe" in installer
    # The taskbar groups the running app under its shortcut (main.WINDOWS_APP_ID).
    shortcuts = [
        line for line in installer.splitlines() if 'neurowatch-ui.exe"; WorkingDir' in line
    ]
    assert shortcuts and all('AppUserModelID: "NeuroWatch.NeuroWatch"' in s for s in shortcuts)
    main = (ROOT / "ui/neurowatch/main.py").read_text()
    assert 'WINDOWS_APP_ID = "NeuroWatch.NeuroWatch"' in main


def _windows_version_info():
    spec = importlib.util.spec_from_file_location(
        "windows_version_info", ROOT / "scripts/windows_version_info.py"
    )
    assert spec and spec.loader
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


# PyInstaller 6.16's version file classes and their constructor parameters:
# `pyinstaller --version-file` evaluates the file with these names.
_PYINSTALLER_VERSION_CLASSES = {
    "VSVersionInfo": ("ffi", "kids"),
    "FixedFileInfo": (
        "filevers",
        "prodvers",
        "mask",
        "flags",
        "OS",
        "fileType",
        "subtype",
        "date",
    ),
    "StringFileInfo": ("kids",),
    "StringTable": ("name", "kids"),
    "StringStruct": ("name", "val"),
    "VarFileInfo": ("kids",),
    "VarStruct": ("name", "kids"),
}


def _evaluate_version_file(text: str) -> dict:
    """The version file as PyInstaller reads it (eval), each class call as a dict."""

    def record(kind: str, parameters: tuple[str, ...]):
        def make(*args, **kwargs):
            assert len(args) <= len(parameters), (kind, args)
            values = dict(zip(parameters, args, strict=False))
            assert not set(kwargs) - set(parameters), (kind, kwargs)
            assert not set(values) & set(kwargs), (kind, values, kwargs)
            return {"class": kind, **values, **kwargs}

        return make

    names = {
        kind: record(kind, parameters) for kind, parameters in _PYINSTALLER_VERSION_CLASSES.items()
    }
    info = eval(text, {"__builtins__": {}}, names)
    assert info["class"] == "VSVersionInfo"
    return info


def test_windows_ui_version_file_is_what_pyinstaller_reads() -> None:
    module = _windows_version_info()
    info = _evaluate_version_file(module.version_file("0.3.0-rc.1"))
    ffi = info["ffi"]
    assert ffi["class"] == "FixedFileInfo"
    assert ffi["filevers"] == ffi["prodvers"] == (0, 3, 0, 0)
    assert (ffi["OS"], ffi["fileType"]) == (0x40004, 0x1)
    string_info, var_info = info["kids"]
    [table] = string_info["kids"]
    assert table["name"] == "040904B0"
    strings = {s["name"]: s["val"] for s in table["kids"]}
    assert strings == {
        "CompanyName": "NeuroWatch Project",
        "FileDescription": "NeuroWatch",
        "FileVersion": "0.3.0-rc.1",
        "InternalName": "neurowatch-ui",
        "LegalCopyright": "Copyright 2026 NeuroWatch Project",
        "OriginalFilename": "neurowatch-ui.exe",
        "ProductName": "NeuroWatch",
        "ProductVersion": "0.3.0-rc.1",
    }
    [translation] = var_info["kids"]
    assert (translation["name"], translation["kids"]) == ("Translation", [0x0409, 1200])


def test_windows_version_info_takes_the_release_version_or_the_workspace_one(
    tmp_path: Path,
) -> None:
    module = _windows_version_info()
    workspace = tomllib.loads((ROOT / "Cargo.toml").read_text())["workspace"]["package"]
    assert module.workspace_version() == workspace["version"]
    assert module.text_version(None, "0.3.0") == "0.3.0"
    assert module.text_version(" ", "0.3.0") == "0.3.0"
    assert module.text_version("v0.3.0-rc.1", "0.3.0") == "0.3.0-rc.1"
    assert module.text_version("0.0.0-pr.42", "0.3.0") == "0.0.0-pr.42"
    assert module.numeric_version("65535.65535.65535") == (65535, 65535, 65535, 0)
    malformed = ("", "v", "1.2", "1.2.3.4", "1.2.3-", "1.2.3-rc..1", "1.2.3+b", "1.2.3 ")
    for bad in (*malformed, "\u0661.2.3"):
        with pytest.raises(ValueError):
            module.numeric_version(bad)
    with pytest.raises(ValueError, match="65535"):
        module.text_version("1.65536.0", "0.3.0")

    output = tmp_path / "version.txt"
    assert module.main(["--output", str(output)]) == 0
    strings = str(_evaluate_version_file(output.read_text(encoding="utf-8")))
    assert f"'val': '{workspace['version']}'" in strings
    assert module.main(["--version", "v1.2.3-rc.4", "--output", str(output)]) == 0
    info = _evaluate_version_file(output.read_text(encoding="utf-8"))
    assert info["ffi"]["prodvers"] == (1, 2, 3, 0)
    assert "'val': '1.2.3-rc.4'" in str(info)


def test_both_windows_programs_carry_the_same_version_information() -> None:
    module = _windows_version_info()
    rc = (ROOT / "crates/nw-backend/windows.rc").read_text()
    backend = dict(re.findall(r'^\s*VALUE "(\w+)", "([^"]*)"$', rc, re.MULTILINE))
    ui = module.string_values("0.3.0")
    assert set(backend) | {"FileVersion", "ProductVersion"} == set(ui)
    for name in ("CompanyName", "LegalCopyright", "ProductName"):
        assert backend[name] == ui[name], name
    assert backend["OriginalFilename"] == "nw-backend.exe"
    assert backend["FileDescription"] == "NeuroWatch background service"
    # The copyright line of NOTICE, the product name the installer (AppName)
    # and the SignPath artifact configurations use.
    assert ui["LegalCopyright"] == (ROOT / "NOTICE").read_text().splitlines()[1]
    assert "\nAppName=NeuroWatch\n" in (ROOT / "scripts/installer/windows.iss").read_text()
    for configuration in (ROOT / ".signpath/artifact-configurations").glob("*.xml"):
        assert 'product-name="NeuroWatch" product-version="${version}"' in (
            configuration.read_text()
        )
    # The same translation block and numeric layout as the PyInstaller file.
    assert 'BLOCK "040904b0"' in rc and 'VALUE "Translation", 0x409, 1200' in rc
    assert "FILEOS 0x40004L" in rc and "FILETYPE 0x1L" in rc


def test_windows_package_gives_both_programs_the_release_version() -> None:
    script = WINDOWS_SCRIPT.read_text()
    # The backend: build.rs reads NW_RELEASE_VERSION (the -Version without its v).
    assert script.index("$Version = $Version -replace '^v', ''") < script.index(
        "$env:NW_RELEASE_VERSION = $Version"
    )
    assert script.index("$env:NW_RELEASE_VERSION = $Version") < script.index(
        "Invoke-Native 'cargo' $CargoArgs"
    )
    # The UI: a PyInstaller version file for the same version.
    generate = (
        "Invoke-Native $Python @((Join-Path $Root 'scripts/windows_version_info.py'), "
        "'--version', $Version, '--output', $UiVersionFile)"
    )
    assert generate in script
    pyinstaller = script.index("Invoke-Native (Join-Path $Venv 'Scripts/pyinstaller.exe')")
    assert script.index(generate) < pyinstaller
    assert script.index("'--version-file', $UiVersionFile,") > pyinstaller
    # Checked on the bundle's copies before the zip and installer are made.
    check = script[script.index("$VersionedPrograms = ") : script.index("[3/6]")]
    assert "@('app/neurowatch-ui/neurowatch-ui.exe')" in check
    backend = "{ $VersionedPrograms += 'bin/nw-backend.exe' }"
    assert f"if ($BackendPackage -eq 'nw-backend') {backend}" in check
    assert "$Info.ProductName -cne 'NeuroWatch'" in check
    assert "$Info.ProductVersion -cne $Version" in check
    assert "throw" in check


def test_windows_icon_has_classic_dibs_and_a_256_pixel_png() -> None:
    data = (ROOT / "ui/neurowatch/resources/icons/neurowatch.ico").read_bytes()
    reserved, kind, count = struct.unpack_from("<HHH", data)
    assert (reserved, kind, count) == (0, 1, 9)
    sizes = []
    next_offset = 6 + count * 16
    for index in range(count):
        width, height, colors, reserved, planes, bits, length, offset = struct.unpack_from(
            "<BBBBHHII", data, 6 + index * 16
        )
        size = width or 256
        sizes.append(size)
        assert (height or 256, colors, reserved, planes, bits) == (size, 0, 0, 1, 32)
        assert offset == next_offset and offset + length <= len(data)
        payload = data[offset : offset + length]
        if size == 256:
            assert payload.startswith(b"\x89PNG\r\n\x1a\n")
            assert struct.unpack_from(">II", payload, 16) == (256, 256)
        else:
            # Small sizes, including <=64, must be BMP/DIB, never PNG-compressed.
            header = struct.unpack_from("<IiiHHIIiiII", payload)
            assert header[:6] == (40, size, size * 2, 1, 32, 0)
            assert header[6] == size * size * 4
            mask_stride = ((size + 31) // 32) * 4
            assert length == 40 + size * size * 4 + mask_stride * size
            # The legacy AND mask marks fully transparent pixels, bottom-up too.
            for y in range(size):
                for x in range(size):
                    alpha = payload[40 + (y * size + x) * 4 + 3]
                    mask = payload[40 + size * size * 4 + y * mask_stride + x // 8]
                    assert bool(mask & (0x80 >> (x % 8))) == (alpha == 0)
        next_offset += length
    assert sizes == [16, 20, 24, 32, 40, 48, 64, 128, 256]
    assert next_offset == len(data)


def test_windows_installer_stops_service_and_preserves_user_data():
    script = (ROOT / "scripts/installer/windows.iss").read_text()
    assert "PrivilegesRequired=lowest" in script
    assert "RunServiceCommand('stop')" in script
    assert "RunServiceCommand('uninstall')" in script
    assert "[UninstallDelete]" not in script
    assert "{localappdata}\\Programs\\NeuroWatch" in script


def test_windows_launcher_opens_the_ui_and_leaves_the_service_running() -> None:
    text = WINDOWS_SCRIPT.read_text()
    launcher = text[text.index("$Launcher = @'") : text.index("'@\nSet-Content")]
    assert "app\\neurowatch-ui\\neurowatch-ui.exe" in launcher
    assert "nw-backend.exe') -WindowStyle" not in launcher and "Kill()" not in launcher
    assert "neurowatch-$Version-windows-x86_64.zip" in text


@pytest.mark.skipif(shutil.which("pwsh") is None, reason="pwsh not installed")
def test_windows_script_parses() -> None:
    command = (
        "$errors = $null; "
        f"[void][System.Management.Automation.Language.Parser]::ParseFile('{WINDOWS_SCRIPT}', "
        "[ref]$null, [ref]$errors); if ($errors) { $errors; exit 1 }"
    )
    subprocess.run(["pwsh", "-NoProfile", "-Command", command], check=True)


def test_the_bundled_nettle_3_reaches_the_package() -> None:
    # librtmp's nettle 3 is built into lib/nettle3, off the default library
    # path; the package must carry that folder, or RTMP fails on Arch.
    build = (ROOT / "scripts/build_release_gstreamer.sh").read_text()
    package = (ROOT / "scripts/package_release_linux.sh").read_text()
    assert 'cp -L "$dep" "$PREFIX/lib/nettle3/$(basename "$dep")"' in build
    assert 'cp -a "$WORK_DIR/gstreamer-sdk/lib/nettle3" "$BUNDLE_DIR/gstreamer/lib/"' in package


def test_smoke_check_requires_a_working_cloud_in_official_builds() -> None:
    # A fresh install once switched the cloud off, and Windows (TCP) never
    # served it: every bundle must answer cloud.status with the user's token,
    # with the cloud on and linking to NeuroWatch Cloud.
    smoke = (ROOT / "scripts/smoke_release.py").read_text()
    assert "LICENSE-EXTENSIONS" not in smoke
    assert "check_cloud(port, data_dirs)" in smoke
    assert 'NEUROWATCH_CLOUD = "https://neurowatch.app"' in smoke
    assert 'rpc(port, "cloud.status", auth=ipc_token(port, data_dirs))' in smoke
    assert 'assert status.get("cloud_configured") is True, status' in smoke


def test_readme_download_links_open_the_downloads_page_at_a_published_package(
    workflow: str,
) -> None:
    # Every download link opens https://neurowatch.app/downloads at a package
    # the manifest describes; none bypasses it.
    import importlib.util

    spec = importlib.util.spec_from_file_location(
        "release_manifest", ROOT / "scripts/release_manifest.py"
    )
    assert spec and spec.loader
    manifest = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(manifest)
    packages = {(platform, arch, kind) for _, platform, arch, kind, _ in manifest._PACKAGES}

    readme = (ROOT / "README.md").read_text()
    assert "releases/latest/download/" not in readme
    linked = set(
        re.findall(
            r"https://neurowatch\.app/downloads\?version=latest"
            r"&platform=(\w+)&arch=(\w+)&kind=(\w+)",
            readme,
        )
    )
    assert linked and linked <= packages, linked - packages
    assert ("windows", "x86_64", "installer") in linked
    assert ("linux", "x86_64", "deb") in linked
    # Version-free copies stay on GitHub for older links; the release stays Latest.
    job = workflow[workflow.index("  publish:") :]
    # Notes come from CHANGELOG.md (scripts/release_notes.py); no price is
    # written into them (2026-11-30: "USD 50 once" was wrong on the site's offer).
    assert 'scripts/release_notes.py "$RELEASE_TAG"' in job and "--notes-file" in job
    assert "USD" not in job and '--notes "' not in job
    version_job = workflow[workflow.index("  version:") : workflow.index("  package-linux:")]
    # A missing changelog fails before the builds.
    assert 'scripts/release_notes.py "$RELEASE_TAG"' in version_job
    # Stable releases stay Latest; release candidates never are (see
    # test_a_release_candidate_is_a_prerelease_and_never_latest).
    assert "kind=(--latest)" in job and "kind=(--prerelease)" in job
    assert job.index("Add version-free download names") < job.index("Generate SHA256SUMS")


def test_linux_packages_give_users_the_graphics_card_from_boot() -> None:
    # A recorder started at boot (before sign-in) decodes on the CPU unless
    # its user is in `render`; every native package adds them, and removal
    # takes back only what it added.
    script = (ROOT / "scripts/package_release_linux.sh").read_text()
    access = (ROOT / "scripts/installer/linux/gpu-access.sh").read_text()
    assert 'GPU_ACCESS="$(cat "$LINUX_FILES/gpu-access.sh")"' in script
    assert "configure)\\n        neurowatch_grant_gpu_access" in script
    assert "remove|purge) neurowatch_revoke_gpu_access" in script
    assert '"$root/DEBIAN/postinst"' in script and '"$root/DEBIAN/postrm"' in script
    assert "%post\n$GPU_ACCESS\nneurowatch_grant_gpu_access" in script
    assert "%postun\n$GPU_ACCESS" in script and '[ "\\$1" -eq 0 ]' in script
    assert "post_install() {" in script and "post_remove() {" in script
    assert ".PKGINFO .INSTALL .MTREE opt usr" in script
    assert 'NEUROWATCH_GPU_GROUPS="render video"' in access
    assert 'usermod -aG "$group" "$user"' in access and 'gpasswd -d "$user" "$group"' in access
    assert "/var/lib/neurowatch/device-group-users" in access
    result = subprocess.run(["sh", "-n", str(ROOT / "scripts/installer/linux/gpu-access.sh")])
    assert result.returncode == 0


def test_every_package_is_one_official_build(workflow: str) -> None:
    # One build of every package, published on GitHub Releases; the camera
    # limit comes from the license at run time (docs/licensing.md).
    jobs = _jobs(workflow)
    assert "unlimited" not in workflow.lower()
    assert "matrix.edition" not in workflow and "edition:" not in workflow
    assert "--edition" not in jobs["package-linux"]
    assert "-Edition" not in jobs["package-windows"]
    assert "NW_EXPECT_EDITION" not in jobs["package-linux"] + jobs["package-windows"]
    assert "pattern: release-*\n" in jobs["publish"]
    assert "name: release-linux-${{ matrix.arch }}\n" in jobs["package-linux"]
    assert "name: release-windows-x86_64\n" in jobs["package-windows"]
    for name in ("install-linux", "docker"):
        assert "name: release-linux-${{ matrix.arch }}\n" in jobs[name], name
    for name in ("package-linux", "package-windows"):
        job = jobs[name]
        upload = job[job.index("- uses: actions/upload-artifact@") :]
        assert "if:" not in upload.split("with:", 1)[0], "every build is uploaded"
        assert "DOWNLOADS_S3" not in job, "nothing is staged privately"
    # Docker images are built from the official .deb.
    assert "--deb dist/release/neurowatch_*_${{ matrix.platform }}.deb" in jobs["docker"]
    downloads = jobs["publish-downloads"]
    assert "pattern: release-*\n" in downloads
    assert "secrets.DOWNLOADS_S3_BUCKET" in downloads
    assert "--packages dist/packages" in downloads
    order = [
        downloads.index('"$bucket/$RELEASE_TAG/manifest.json"'),
        downloads.index('dist/index.json "$bucket/index.json"'),
    ]
    assert order == sorted(order), "the index is uploaded last"
    linux = (ROOT / "scripts/package_release_linux.sh").read_text()
    windows = (ROOT / "scripts/package_windows.ps1").read_text()
    for script in (linux, windows):
        assert "nw-backend/unlimited" not in script
        assert "--features" not in script
    assert "--edition" not in linux and "$Edition" not in windows
    smoke = (ROOT / "scripts/smoke_release.py").read_text()
    assert 'assert status.get("camera_limit") == 16, status' in smoke
    assert "NW_EXPECT_EDITION" not in smoke


def test_the_release_manifest_lists_the_packages(tmp_path: Path) -> None:
    import importlib.util
    import json

    spec = importlib.util.spec_from_file_location(
        "release_manifest", ROOT / "scripts/release_manifest.py"
    )
    assert spec and spec.loader
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)

    folder = tmp_path / "packages"
    folder.mkdir()
    for name in (
        "neurowatch-v1.2.3-windows-x86_64-setup.exe",
        "neurowatch_1.2.3_amd64.deb",
        "neurowatch-1.2.3-1.aarch64.rpm",
        "neurowatch-1.2.3-linux-arm64.tar.gz",
        "neurowatch_amd64.deb",  # a version-free README copy: not listed
        "SHA256SUMS",
    ):
        (folder / name).write_bytes(name.encode())
    out = tmp_path / "manifest.json"
    arguments = ["--version", "v1.2.3", "--repo", "ttheekw/Neurowatch", "--out", str(out)]
    assert module.main([*arguments, "--packages", str(folder)]) == 0
    data = json.loads(out.read_text())
    assert data["version"] == "v1.2.3" and data["prerelease"] is False
    assert data["manifest_version"] == 2
    assert "unlimited" not in data
    names = {entry["name"] for entry in data["packages"]}
    assert "neurowatch_amd64.deb" not in names and "SHA256SUMS" not in names
    assert len(data["packages"]) == 4
    assert data["free"] == data["packages"], "the key older downloads pages read"
    deb = next(e for e in data["packages"] if e["kind"] == "deb")
    assert deb["url"] == (
        "https://github.com/ttheekw/Neurowatch/releases/download/v1.2.3/neurowatch_1.2.3_amd64.deb"
    )
    assert (deb["platform"], deb["arch"]) == ("linux", "x86_64")
    rpm = next(e for e in data["packages"] if e["kind"] == "rpm")
    assert rpm["url"].endswith("/v1.2.3/neurowatch-1.2.3-1.aarch64.rpm")
    assert len(rpm["sha256"]) == 64

    # The former option name still works.
    again = tmp_path / "again.json"
    old = ["--version", "v1.2.3", "--repo", "ttheekw/Neurowatch", "--out", str(again)]
    assert module.main([*old, "--free", str(folder)]) == 0
    assert json.loads(again.read_text())["packages"] == data["packages"]

    # The index keeps every version, newest first; republishing replaces.
    older = {"version": "v1.2.2", "published_at": "2020-01-01T00:00:00Z"}
    index = module.merged_index({"versions": [older, {**data, "packages": []}]}, data)
    assert [v["version"] for v in index["versions"]] == ["v1.2.3", "v1.2.2"]
    assert index["versions"][0]["packages"] == data["packages"]
    assert module.merged_index("garbage", data)["versions"] == [data]


COLLECTOR = ROOT / "scripts/collect_backend_notices.py"


@pytest.mark.parametrize("bom", [False, True])
@pytest.mark.parametrize("package", ["webrtc-sys@0.3.46", "0.3.46"])
def test_collects_notices_from_the_selected_build(tmp_path: Path, bom: bool, package: str) -> None:
    out = tmp_path / "build with spaces"
    out.mkdir()
    expected = "LiveKit, WebRTC and dependency notices\nCopyright holders\n"
    (out / "THIRD_PARTY_NOTICES.md").write_text(expected, encoding="utf-8")
    messages = tmp_path / "build.jsonl"
    messages.write_text(
        "\n".join(
            json.dumps(message)
            for message in [
                {"reason": "compiler-artifact", "package_id": "other"},
                {
                    "reason": "build-script-executed",
                    "package_id": "path+file:///repo/third_party/another-sys#0.3.46",
                    "out_dir": str(tmp_path / "unrelated"),
                },
                {
                    "reason": "build-script-executed",
                    "package_id": f"path+file:///repo/third_party/webrtc-sys#{package}",
                    "out_dir": str(out),
                },
            ]
        ),
        encoding="utf-8-sig" if bom else "utf-8",
    )
    destination = tmp_path / "bundle notices.md"
    subprocess.run([sys.executable, str(COLLECTOR), str(messages), str(destination)], check=True)
    assert destination.read_text(encoding="utf-8") == expected


@pytest.mark.parametrize("missing_file", [False, True])
def test_missing_notices_fail_packaging(tmp_path: Path, missing_file: bool) -> None:
    message = (
        {
            "reason": "build-script-executed",
            "package_id": "webrtc-sys 0.3.46 (path+file:///repo)",
            "out_dir": str(tmp_path),
        }
        if missing_file
        else {"reason": "compiler-artifact", "package_id": "other"}
    )
    messages = tmp_path / "build.jsonl"
    messages.write_text(json.dumps(message), encoding="utf-8")
    destination = tmp_path / "notices.md"
    result = subprocess.run(
        [sys.executable, str(COLLECTOR), str(messages), str(destination)],
        capture_output=True,
        text=True,
    )
    assert result.returncode != 0
    assert "did not provide webrtc-sys dependency notices" in result.stderr
    assert not destination.exists()


@pytest.mark.skipif(shutil.which("sh") is None, reason="needs a POSIX shell")
def test_linux_packages_add_only_the_installing_user_to_the_device_groups() -> None:
    script = ROOT / "scripts/installer/linux/gpu-access.sh"
    text = script.read_text()
    assert "getent passwd |" not in text and "UID_MIN" not in text  # not every account

    def users(**env: str) -> list[str]:
        result = subprocess.run(
            ["sh", "-c", f'. "{script}"; neurowatch_regular_users'],
            capture_output=True,
            text=True,
            check=True,
            env={"PATH": os.environ["PATH"], **env},
        )
        return result.stdout.split()

    assert users() == []  # nobody invoked it with sudo: no account is added
    assert users(SUDO_USER="alice") == ["alice"]
    assert users(SUDO_USER="root") == []


def _release_notes():
    path = ROOT / "scripts" / "release_notes.py"
    spec = importlib.util.spec_from_file_location("release_notes", path)
    assert spec and spec.loader
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


def _app_version() -> str:
    return tomllib.loads((ROOT / "Cargo.toml").read_text())["workspace"]["package"]["version"]


def test_every_release_has_its_changelog_section_and_notes_name_no_price() -> None:
    """The version being built has a CHANGELOG.md section (the release fails
    without one), and the notes link to the downloads page, which states the
    prices, instead of writing one (2026-11-30)."""
    release_notes = _release_notes()
    version = _app_version()
    changelog = (ROOT / "CHANGELOG.md").read_text(encoding="utf-8")
    notes = release_notes.notes(f"v{version}", changelog)
    assert release_notes.section(changelog, version) in notes
    assert f"https://neurowatch.app/downloads?version=v{version}" in notes
    assert "USD" not in notes and "$" not in notes
    # A release candidate uses its version's section, says what it is and
    # sends nobody to the downloads page (which does not offer it).
    assert release_notes.version_of(f"v{version}-rc.1") == version
    candidate = release_notes.notes(f"v{version}-rc.1", changelog)
    assert candidate.startswith(f"**Release candidate of NeuroWatch {version}**")
    assert release_notes.section(changelog, version) in candidate
    assert "neurowatch.app/downloads" not in candidate
    with pytest.raises(LookupError):
        release_notes.notes("v99.0.0", changelog)
    with pytest.raises(ValueError):
        release_notes.version_of("latest")


def test_the_changelog_names_the_home_assistant_breaking_change() -> None:
    """0.1.12 removed the Person/Vehicle/Animal/Object sensors: its notes say so."""
    section = _release_notes().section(
        (ROOT / "CHANGELOG.md").read_text(encoding="utf-8"), "0.1.12"
    )
    assert section and "Breaking change: Home Assistant" in section and "label" in section


# --- release candidates and the CI gate (2026-12-01) ---------------------------


def _step_script(job: str, step_name: str) -> str:
    """The `run: |` script of one step, dedented."""
    import textwrap

    step = job.split(f"- name: {step_name}", 1)[1]
    step = re.split(r"\n      - (?:name|uses|id):", step, maxsplit=1)[0]
    return textwrap.dedent(step.split("        run: |\n", 1)[1])


def _fake_tool(folder: Path, name: str, body: str = "") -> Path:
    log = folder / f"{name}.calls"
    tool = folder / name
    tool.write_text(f'#!/bin/sh\nprintf "%s\\n" "$*" >> "{log}"\n{body}')
    tool.chmod(0o755)
    return log


@pytest.mark.parametrize(
    ("tag", "prerelease"),
    [
        ("v0.2.1", "false"),
        ("v0.2.1-rc.1", "true"),
        ("v1.10.0-rc.12", "true"),
        ("v0.2.1-beta.1", None),
        ("v0.2.1-rc.0", None),
        ("v0.2.1-rc", None),
        ("0.2.1", None),
        ("v0.2.1-rc.1.2", None),
    ],
)
def test_the_version_job_tells_a_release_candidate_from_a_stable_release(
    workflow: str, tmp_path: Path, tag: str, prerelease: str | None
) -> None:
    import textwrap

    job = _jobs(workflow)["version"]
    script = job.split("      - id: version", 1)[1].split("        run: |\n", 1)[1]
    script = textwrap.dedent(script.split("\n      - uses:", 1)[0])
    output = tmp_path / "output"
    result = subprocess.run(
        ["bash", "-c", script],
        capture_output=True,
        text=True,
        env={"PATH": os.defpath, "GITHUB_REF_NAME": tag, "GITHUB_OUTPUT": str(output)},
    )
    if prerelease is None:
        assert result.returncode != 0 and "rc.N" in result.stdout
        return
    assert result.returncode == 0, result.stdout + result.stderr
    # Not the tag's own build (no event here): never a release build.
    assert output.read_text().splitlines() == [
        f"tag={tag}",
        f"prerelease={prerelease}",
        "release-build=false",
    ]
    assert "prerelease: ${{ steps.version.outputs.prerelease }}" in job
    assert "release-build: ${{ steps.version.outputs.release-build }}" in job


@pytest.mark.parametrize("prerelease", [True, False])
def test_a_release_candidate_is_a_prerelease_and_never_latest(
    workflow: str, tmp_path: Path, prerelease: bool
) -> None:
    script = _step_script(_jobs(workflow)["publish"], "Create release and upload assets")
    calls = _fake_tool(tmp_path, "gh", 'case "$1 $2" in "release view") exit 1;; esac\n')
    (tmp_path / "dist" / "release").mkdir(parents=True)
    (tmp_path / "dist" / "release" / "neurowatch_0.2.1_amd64.deb").write_text("x")
    (tmp_path / "scripts").mkdir()
    shutil.copy(ROOT / "scripts" / "release_notes.py", tmp_path / "scripts")
    shutil.copy(ROOT / "CHANGELOG.md", tmp_path)
    version = _app_version()
    tag = f"v{version}-rc.1" if prerelease else f"v{version}"
    result = subprocess.run(
        ["bash", "-c", script],
        cwd=tmp_path,
        capture_output=True,
        text=True,
        env={
            "PATH": f"{tmp_path}{os.pathsep}{os.defpath}",
            "RELEASE_TAG": tag,
            "PRERELEASE": "true" if prerelease else "false",
            "GITHUB_REPOSITORY": "owner/repo",
            "RUNNER_TEMP": str(tmp_path),
        },
    )
    assert result.returncode == 0, result.stderr
    create = [
        line.split() for line in calls.read_text().splitlines() if line.startswith("release create")
    ]
    assert len(create) == 1
    if prerelease:
        assert "--prerelease" in create[0] and not any(a.startswith("--latest") for a in create[0])
    else:
        assert "--latest" in create[0] and "--prerelease" not in create[0]


def test_a_release_candidate_published_by_hand_stays_a_prerelease(
    workflow: str, tmp_path: Path
) -> None:
    script = _step_script(_jobs(workflow)["publish"], "Create release and upload assets")
    calls = _fake_tool(tmp_path, "gh")  # `release view` succeeds: it exists
    (tmp_path / "dist" / "release").mkdir(parents=True)
    (tmp_path / "dist" / "release" / "SHA256SUMS").write_text("x")
    result = subprocess.run(
        ["bash", "-c", script],
        cwd=tmp_path,
        capture_output=True,
        text=True,
        env={
            "PATH": f"{tmp_path}{os.pathsep}{os.defpath}",
            "RELEASE_TAG": "v0.2.1-rc.2",
            "PRERELEASE": "true",
            "GITHUB_REPOSITORY": "owner/repo",
            "RUNNER_TEMP": str(tmp_path),
        },
    )
    assert result.returncode == 0, result.stderr
    lines = calls.read_text().splitlines()
    assert any(
        line.startswith("release edit v0.2.1-rc.2") and "--prerelease" in line for line in lines
    )
    assert not any("--latest" in line for line in lines)


@pytest.mark.parametrize("prerelease", [True, False])
def test_only_a_stable_release_moves_the_docker_latest_tags(
    workflow: str, tmp_path: Path, prerelease: bool
) -> None:
    job = _jobs(workflow)["publish-docker"]
    version = "0.3.0-rc.1" if prerelease else "0.3.0"
    env = {
        "PATH": f"{tmp_path}{os.pathsep}{os.defpath}",
        "RELEASE_TAG": f"v{version}",
        "PRERELEASE": str(prerelease).lower(),
        "GITHUB_REPOSITORY_OWNER": "Owner",
        "GITHUB_ACTOR": "someone",
        "GH_TOKEN": "token",
    }
    calls = _fake_tool(tmp_path, "docker")
    for step in (
        "Tag the multi-architecture images",
        "Verify anonymous access to the published images",
    ):
        result = subprocess.run(
            ["bash", "-c", _step_script(job, step)],
            cwd=tmp_path,
            capture_output=True,
            text=True,
            env=env,
        )
        assert result.returncode == 0, result.stderr
    text = calls.read_text()
    tags = set(re.findall(r"ghcr\.io/owner/neurowatch:(\S+)", text))
    moving = {"latest", "headless", "gui"}
    own = {version, f"{version}-headless", f"{version}-gui"}
    assert own <= tags
    assert (tags & moving == set()) if prerelease else (moving <= tags)
    inspected = re.findall(r"manifest inspect ghcr\.io/owner/neurowatch:(\S+)", text)
    assert set(inspected) == (own | (set() if prerelease else moving))


def _mirror(workflow: str, folder: Path, docker: str = "", **env: str) -> tuple[int, str, str]:
    """Run the Docker Hub job's script with a stand-in ``docker``."""
    script = _step_script(_jobs(workflow)["mirror-docker-hub"], "Copy the images and check them")
    calls = _fake_tool(folder, "docker", docker)
    _fake_tool(folder, "sleep")
    result = subprocess.run(
        ["bash", "-c", script],
        cwd=folder,
        capture_output=True,
        text=True,
        env={
            "PATH": f"{folder}{os.pathsep}{os.defpath}",
            "RELEASE_TAG": "v0.3.0",
            "PRERELEASE": "false",
            "GITHUB_REPOSITORY_OWNER": "Owner",
            "DOCKERHUB_USERNAME": "someone",
            "DOCKERHUB_TOKEN": "hub-token",
            "DOCKERHUB_IMAGE": "someone/neurowatch",
            **env,
        },
    )
    text = calls.read_text() if calls.exists() else ""
    return result.returncode, text, result.stdout + result.stderr


@pytest.mark.parametrize("prerelease", [True, False])
def test_docker_hub_gets_the_tags_of_the_published_images(
    workflow: str, tmp_path: Path, prerelease: bool
) -> None:
    version = "0.3.0-rc.1" if prerelease else "0.3.0"
    code, calls, output = _mirror(
        workflow, tmp_path, RELEASE_TAG=f"v{version}", PRERELEASE=str(prerelease).lower()
    )
    assert code == 0, output
    copied = re.findall(
        r"imagetools create --tag docker\.io/someone/neurowatch:(\S+) "
        r"ghcr\.io/owner/neurowatch:(\S+)",
        calls,
    )
    assert all(to == of for to, of in copied)
    expected = {version, f"{version}-headless", f"{version}-gui"}
    if not prerelease:
        expected |= {"latest", "headless", "gui"}
    assert {to for to, _ in copied} == expected
    assert "hub-token" not in calls + output


def test_the_docker_hub_copy_is_off_by_default_and_holds_nothing_up(workflow: str) -> None:
    jobs = _jobs(workflow)
    job = jobs["mirror-docker-hub"]
    assert "vars.DOCKERHUB_USERNAME != ''" in job
    assert "startsWith(github.ref, 'refs/tags/v')" in job
    assert "needs: [version, publish-docker]" in job
    for name, other in jobs.items():
        needs = re.search(r"^    needs: (.+)$", other, re.MULTILINE)
        assert not needs or "mirror-docker-hub" not in needs.group(1), name


def test_the_docker_hub_copy_fails_on_a_missing_token_or_another_image(
    workflow: str, tmp_path: Path
) -> None:
    code, calls, output = _mirror(workflow, tmp_path, DOCKERHUB_TOKEN="")
    assert code == 1 and "DOCKERHUB_TOKEN" in output and calls == ""

    (tmp_path / "private").mkdir()
    code, _, output = _mirror(
        workflow, tmp_path / "private", 'case "$*" in *"manifest inspect"*) exit 1;; esac\n'
    )
    assert code == 1 and "Make the Docker Hub repository public" in output

    (tmp_path / "other").mkdir()
    code, _, output = _mirror(
        workflow,
        tmp_path / "other",
        'case "$*" in *"inspect docker.io"*) echo sha256:b;; '
        '*"inspect ghcr.io"*) echo sha256:a;; esac\n',
    )
    assert code == 1 and "is not the image published as" in output


@pytest.mark.parametrize("prerelease", [True, False])
def test_a_release_candidate_never_reaches_the_downloads_index(
    workflow: str, tmp_path: Path, prerelease: bool
) -> None:
    """The downloads page offers the index's newest version as latest (the
    README's download links): a candidate's manifest is uploaded, the index
    is left alone."""
    job = _jobs(workflow)["publish-downloads"]
    script = _step_script(job, "Upload the manifest and the index")
    calls = _fake_tool(
        tmp_path,
        "aws",
        'case "$*" in *index.json\\ dist/index-old.json*)\n'
        "  echo '{\"versions\": []}' > dist/index-old.json;;\nesac\n",
    )
    (tmp_path / "scripts").mkdir()
    shutil.copy(ROOT / "scripts" / "release_manifest.py", tmp_path / "scripts")
    (tmp_path / "dist" / "packages").mkdir(parents=True)
    (tmp_path / "dist" / "packages" / "neurowatch_0.3.0_amd64.deb").write_text("deb")
    tag = "v0.3.0-rc.1" if prerelease else "v0.3.0"
    result = subprocess.run(
        ["bash", "-c", script],
        cwd=tmp_path,
        capture_output=True,
        text=True,
        env={
            "PATH": f"{tmp_path}{os.pathsep}{os.defpath}",
            "RELEASE_TAG": tag,
            "PRERELEASE": str(prerelease).lower(),
            "GITHUB_REPOSITORY": "owner/repo",
            "S3_BUCKET": "downloads",
            "AWS_ACCESS_KEY_ID": "key",
            "S3_ENDPOINT": "",
        },
    )
    assert result.returncode == 0, result.stderr
    uploads = calls.read_text()
    assert f"s3://downloads/releases/{tag}/manifest.json" in uploads
    assert "unlimited" not in uploads
    assert ("s3://downloads/releases/index.json" in uploads) is not prerelease
    if prerelease:
        assert not (tmp_path / "dist" / "index.json").exists()
    else:
        index = json.loads((tmp_path / "dist" / "index.json").read_text())
        assert [v["version"] for v in index["versions"]] == [tag]


def test_the_release_manifest_refuses_to_index_a_prerelease(tmp_path: Path) -> None:
    spec = importlib.util.spec_from_file_location(
        "release_manifest", ROOT / "scripts/release_manifest.py"
    )
    assert spec and spec.loader
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    packages = tmp_path / "packages"
    packages.mkdir()
    (packages / "neurowatch_0.3.0_amd64.deb").write_text("x")
    common = [
        "--repo",
        "o/r",
        "--packages",
        str(packages),
        "--out",
        str(tmp_path / "m.json"),
    ]
    with pytest.raises(SystemExit):
        module.main(["--version", "v0.3.0-rc.1", *common, "--index-out", str(tmp_path / "i.json")])
    assert not (tmp_path / "i.json").exists()
    assert module.main(["--version", "v0.3.0-rc.1", *common]) == 0
    assert json.loads((tmp_path / "m.json").read_text())["prerelease"] is True


def test_nothing_is_built_for_a_tag_whose_commit_did_not_pass_ci(workflow: str) -> None:
    jobs = _jobs(workflow)
    gate = jobs["ci-passed"]
    assert "actions: read" in gate and "contents: write" not in gate
    assert "if: github.event_name != 'workflow_dispatch'" in gate
    assert (
        'python3 scripts/release_ci_gate.py --repo "$GITHUB_REPOSITORY" --sha "$GITHUB_SHA" '
        "--workflow ci.yml"
    ) in gate
    assert (WORKFLOWS / "ci.yml").is_file()
    # Every build needs the gate, so nothing is packaged, tested or published
    # (everything else needs the builds) for a commit whose CI failed.
    for name in ("package-linux", "package-windows"):
        assert "needs: [version, ci-passed]" in jobs[name], name
    for name in ("install-linux", "docker", "publish", "publish-docker", "publish-downloads"):
        assert re.search(r"needs: \[?[^\n]*(package-linux|publish)", jobs[name]), name


def _gate_module():
    spec = importlib.util.spec_from_file_location(
        "release_ci_gate", ROOT / "scripts/release_ci_gate.py"
    )
    assert spec and spec.loader
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


SHA = "a" * 40


def _run(
    number: int, status: str, conclusion: str = "", created: str = "2026-12-01T00:00:00Z"
) -> dict:
    return {
        "databaseId": number,
        "status": status,
        "conclusion": conclusion,
        "createdAt": created,
        "headSha": SHA,
        "url": f"https://example.test/runs/{number}",
        "event": "push",
    }


def test_the_ci_gate_judges_the_newest_run_of_the_commit() -> None:
    gate = _gate_module()
    assert gate.judge([], SHA)[0] == gate.WAIT
    assert gate.judge([_run(1, "completed", "success")], SHA)[0] == gate.PASS
    for conclusion in ("failure", "cancelled", "timed_out", "startup_failure", ""):
        verdict, why = gate.judge([_run(1, "completed", conclusion)], SHA)
        assert verdict == gate.FAIL and "runs/1" in why
    assert gate.judge([_run(1, "in_progress")], SHA)[0] == gate.WAIT
    assert gate.judge([_run(1, "queued")], SHA)[0] == gate.WAIT
    # CI started again by hand: the newer run decides, either way.
    old_fail = _run(1, "completed", "failure", "2026-12-01T00:00:00Z")
    new_pass = _run(2, "completed", "success", "2026-12-01T01:00:00Z")
    assert gate.judge([old_fail, new_pass], SHA)[0] == gate.PASS
    old_pass = _run(1, "completed", "success", "2026-12-01T00:00:00Z")
    new_fail = _run(2, "completed", "failure", "2026-12-01T01:00:00Z")
    assert gate.judge([new_fail, old_pass], SHA)[0] == gate.FAIL
    assert (
        gate.judge([old_fail, _run(2, "in_progress", "", "2026-12-01T01:00:00Z")], SHA)[0]
        == gate.WAIT
    )
    # Another commit's run never counts.
    other = {**_run(3, "completed", "success"), "headSha": "b" * 40}
    assert gate.judge([other], SHA)[0] == gate.WAIT


def test_the_ci_gate_waits_for_ci_then_passes_or_gives_up() -> None:
    gate = _gate_module()
    now = [0.0]

    def sleep(seconds: float) -> None:
        now[0] += seconds

    replies = iter(
        [[], [_run(1, "queued")], [_run(1, "in_progress")], [_run(1, "completed", "success")]]
    )
    said: list[str] = []
    assert gate.gate(
        SHA,
        lambda: next(replies),
        wait_s=3600,
        no_run_s=600,
        poll_s=60,
        sleep=sleep,
        clock=lambda: now[0],
        say=said.append,
    )
    assert now[0] == 180 and "passed" in said[-1]

    now[0] = 0.0
    assert not gate.gate(
        SHA,
        lambda: [_run(1, "in_progress")],
        wait_s=600,
        no_run_s=60,
        poll_s=60,
        sleep=sleep,
        clock=lambda: now[0],
        say=said.append,
    )
    assert now[0] == 600 and "did not finish" in said[-1]

    now[0] = 0.0
    assert not gate.gate(
        SHA,
        lambda: [],
        wait_s=6000,
        no_run_s=300,
        poll_s=60,
        sleep=sleep,
        clock=lambda: now[0],
        say=said.append,
    )
    assert now[0] == 300 and "No CI run exists" in said[-1]


def test_the_ci_gate_asks_github_for_this_commits_ci_runs(tmp_path: Path) -> None:
    calls = _fake_tool(
        tmp_path,
        "gh",
        f"echo '[{json.dumps(_run(7, 'completed', 'failure'))}]'\n",
    )
    result = subprocess.run(
        [
            sys.executable,
            str(ROOT / "scripts/release_ci_gate.py"),
            "--repo",
            "owner/repo",
            "--sha",
            SHA,
        ],
        capture_output=True,
        text=True,
        env={**os.environ, "PATH": f"{tmp_path}{os.pathsep}{os.environ['PATH']}"},
    )
    assert result.returncode == 1 and "::error::Not releasing" in result.stdout
    assert calls.read_text().split() == [
        "run",
        "list",
        "--repo",
        "owner/repo",
        "--workflow",
        "ci.yml",
        "--commit",
        SHA,
        "--limit",
        "20",
        "--json",
        "databaseId,status,conclusion,createdAt,event,headSha,url",
    ]


def test_windows_installer_starts_the_recorder_again_when_an_update_does_not_go_ahead() -> None:
    """An update that could not stop the recorder in time gave up after it had
    stopped, and left the cameras unrecorded (2026-12-15)."""
    script = (ROOT / "scripts/installer/windows.iss").read_text()
    prepare = script[
        script.index("function PrepareToInstall") : script.index("procedure DeinitializeSetup")
    ]
    failed = prepare[prepare.index("if not RunServiceCommand('stop') then") :]
    assert "RestartService();" in failed
    assert prepare.index("ServiceStopped := ServiceWasRunning;") < prepare.index("'stop'")
    # Cancelled or rolled back later: when Setup ends, unless it was started.
    ends = script[script.index("procedure DeinitializeSetup();") :]
    ends = ends[: ends.index("\nend;")]
    assert ends.index("if not ServiceStopped then") < ends.index("RestartService();")
    restart = script[
        script.index("procedure RestartService();") : script.index("procedure RegisterBootStart")
    ]
    assert "ServiceStopped := False;" in restart
    assert "WizardForm" not in restart, "Setup's window may be gone when it runs"


def test_windows_installer_ticks_recording_from_boot_on_a_new_install_only() -> None:
    script = (ROOT / "scripts/installer/windows.iss").read_text()
    tasks = script[script.index("[Tasks]") : script.index("[Files]")]
    line = next(line for line in tasks.splitlines() if line.startswith("Name: bootrecord;"))
    assert "Flags: unchecked" in line and "before anyone signs in" in line
    assert "administrator" in line
    # Never ticked again by an update after it was turned off in Settings, nor
    # by a silent install: only the wizard of a new install ticks it, once.
    assert "UsePreviousTasks=no" in script
    assert script.count("WizardSelectTasks(") == 1
    page = script[script.index("procedure CurPageChanged") :]
    ticked = page[: page.index("WizardSelectTasks('bootrecord');")]
    for condition in (
        "CurPageID = wpSelectTasks",
        "PreviousVersion = ''",
        "not WizardSilent",
        "not BootStartOffered",
        "BootStartOffered := True;",
    ):
        assert condition in ticked
    assert "PrivilegesRequired=lowest" in script, "per-user install; only the task asks"


def test_windows_installer_registers_the_startup_task_before_restarting_the_recorder() -> None:
    script = (ROOT / "scripts/installer/windows.iss").read_text()
    register = script[
        script.index("procedure RegisterBootStart();") : script.index("function PrepareToInstall")
    ]
    assert "WizardIsTaskSelected('bootrecord')" in register
    assert "RunServiceCommand('install --at-boot')" in register
    post_install = script[script.index("procedure CurStepChanged") :]
    # Registered first, so the update's restart goes through the task.
    assert (
        post_install.index("RemoveLeftovers();")
        < post_install.index("RegisterBootStart();")
        < post_install.index("RestartService();")
    )
    finished = script[script.index("procedure CurPageChanged") :]
    assert "NeuroWatch records from boot" in finished
    assert "could not be set to record from boot" in finished


def test_windows_uninstall_removes_the_startup_task_or_stops() -> None:
    script = (ROOT / "scripts/installer/windows.iss").read_text()
    uninstall = script[
        script.index("function StopForUninstall") : script.index(
            "procedure CurUninstallStepChanged"
        )
    ]
    # `service uninstall` removes the Run value and the startup task; it fails
    # (and the uninstall stops, saying why) when the task cannot be removed.
    assert uninstall.index("RunServiceCommand('stop')") < uninstall.index(
        "RunServiceCommand('uninstall')"
    )
    assert "administrator" in uninstall
    manager = (ROOT / "ui/neurowatch/service/manager.py").read_text()
    body = manager[
        manager.index("    def uninstall(self)") : manager.index("    def set_start_at_boot")
    ]
    assert "self.set_start_at_boot(False)" in body and "raise ServiceError" in body


def test_windows_uninstall_stops_and_says_what_to_do_when_the_task_stays() -> None:
    script = (ROOT / "scripts/installer/windows.iss").read_text()
    # A command that exits non-zero (a refused administrator prompt makes
    # `service uninstall` exit 1) counts as failed.
    run = script[
        script.index("function RunServiceCommand") : script.index("function ServiceRunning")
    ]
    assert "ewWaitUntilTerminated, ExitCode) and (ExitCode = 0)" in run
    uninstall = script[
        script.index("function StopForUninstall") : script.index(
            "procedure CurUninstallStepChanged"
        )
    ]
    # Nothing sets the result to True: the uninstall goes on only when both
    # commands succeeded.
    assert "Result := True" not in uninstall
    stop, remove = uninstall.split("Result := RunServiceCommand('uninstall');")
    assert "Result := RunServiceCommand('stop');" in stop
    assert re.search(
        r"if not Result then\s+begin\s+SuppressibleMsgBox\('[^']*stop[^']*'.*\);\s+Exit;", stop
    )
    failed = re.search(
        r"if not Result then\s+begin\s+SuppressibleMsgBox\('((?:[^']|'')*)', "
        r"mbError, MB_OK, IDOK\);\s+Exit;",
        remove,
    )
    assert failed is not None
    assert failed.group(1).replace("''", "'") == (
        "NeuroWatch could not remove its startup entries. Removing record from boot needs an"
        " administrator's permission. Accept the prompt, or turn Record from boot off in"
        " NeuroWatch, Settings, Startup, then uninstall again."
    )


def test_windows_uninstall_touches_nothing_before_the_user_confirms_it() -> None:
    """InitializeUninstall runs before "Are you sure?": answering No left the
    recorder stopped and no longer starting with Windows (2027-01-01)."""
    script = (ROOT / "scripts/installer/windows.iss").read_text()
    assert "function InitializeUninstall" not in script
    step = script[script.index("procedure CurUninstallStepChanged") :]
    step = step[: step.index("\nend;")]
    assert "if CurUninstallStep <> usAppMutexCheck then" in step
    # One that does not go ahead leaves the recorder as it was.
    assert (
        step.index("ServiceWasRunning := ServiceRunning();")
        < step.index("if not StopForUninstall() then")
        < step.index("RestartService();")
        < step.index("Abort;")
    )


def test_windows_uninstall_closes_the_window_and_the_tray_icon() -> None:
    """The tray icon outlived the app and kept 41 files in place (2027-01-01)."""
    script = (ROOT / "scripts/installer/windows.iss").read_text()
    stop = script[
        script.index("function StopForUninstall") : script.index(
            "procedure CurUninstallStepChanged"
        )
    ]
    # After the startup entries are gone, so nothing starts them again; and a
    # recorder the tray had started in between is stopped too.
    assert (
        stop.index("RunServiceCommand('uninstall')")
        < stop.index("CloseApp();")
        < stop.index("if ServiceRunning() then")
    )
    find = script[script.index("function AppProcesses") : script.index("procedure CloseApp")]
    assert "if Lowercase(Running) = Exe then" in find, "only this installation's own"
    assert r"{app}\app\neurowatch-ui\neurowatch-ui.exe" in find
    smoke = (ROOT / "scripts/smoke_windows_installer.ps1").read_text()
    assert smoke.index("-ArgumentList '--tray'") < smoke.index("'unins000.exe'")
    for said in ("left the tray icon running", "left files behind", "did not stay running"):
        assert said in smoke


def test_windows_installer_smoke_checks_the_startup_task_is_registered_and_removed() -> None:
    smoke = (ROOT / "scripts/smoke_windows_installer.ps1").read_text()
    assert "'/TASKS=\"bootrecord\"'" in smoke
    assert "schtasks.exe /Query /TN $BootTask /XML" in smoke
    for checked in ("'S4U'", "'LeastPrivilege'", "'PT0S'", "'service boot'"):
        assert checked in smoke
    # Windows leaves RunLevel out of the task XML when it is LeastPrivilege, and
    # strict mode throws on a missing property: the default must be read safely.
    assert "Set-StrictMode -Version Latest" in smoke
    assert "$Node.PSObject.Properties[$Name]" in smoke
    assert "Get-TaskValue $Principal 'RunLevel' 'LeastPrivilege'" in smoke
    assert "$Principal.RunLevel" not in smoke
    assert "$TaskRunLevel -ne 'LeastPrivilege'" in smoke
    after_uninstall = smoke[smoke.index("Uninstaller left the backend installed") :]
    assert "Uninstaller left the startup task registered" in after_uninstall
    assert "$global:LASTEXITCODE = 0" in after_uninstall


def test_the_startup_task_name_matches_the_smoke_check() -> None:
    from neurowatch.service.boot_task import TASK_NAME

    smoke = (ROOT / "scripts/smoke_windows_installer.ps1").read_text()
    assert f"$BootTask = '{TASK_NAME}'" in smoke
