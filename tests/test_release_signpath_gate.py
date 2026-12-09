"""Static contract tests for the optional SignPath signing of the Windows packages.

Signing is off unless the repository variable SIGNPATH_ENABLED is 'true'
(docs/code-signing.md). These tests check that the steps are gated, that a run
without signing runs the same steps as before, and that the SignPath artifact
configurations match the files the workflow sends. Nothing is built or signed.
"""

from __future__ import annotations

import hashlib
import os
import re
import subprocess
import xml.etree.ElementTree as ET
from pathlib import Path

import pytest
from test_release_packaging import RELEASE_WORKFLOW, ROOT, WINDOWS_SCRIPT, _jobs

ARTIFACT_CONFIGURATIONS = ROOT / ".signpath/artifact-configurations"
DOCS = ROOT / "docs/code-signing.md"
NAMESPACE = "{http://signpath.io/artifact-configuration/v1}"
SIGNPATH_ACTION = (
    "signpath/github-action-submit-signing-request@a2c5b60d9c75f073142b653c354b632eedce097b"
)
UPLOAD_ARTIFACT = "actions/upload-artifact@cf430e030ddbb5b0abf93d22962f4752f3646cd9"
BUNDLE = "build/release-windows-x86_64/bundle/neurowatch"

# The one condition for signing, computed once in the job's env.
GATE = (
    "vars.SIGNPATH_ENABLED == 'true' && github.repository == 'ttheekw/Neurowatch' && "
    "!startsWith(github.event_name, 'pull_request') && "
    "(matrix.edition == 'free' || vars.SIGNPATH_SIGN_UNLIMITED == 'true')"
)
STEP_GATE = "env.SIGNPATH_SIGN == 'true'"

# The package-windows steps of a run without signing, in order: name or action,
# condition, and a digest of the step's text (comment lines left out). They are
# the steps the job ran before signing was added; change a digest only together
# with a deliberate change to that step.
UNSIGNED_STEPS = [
    ("actions/checkout@3d3c42e5aac5ba805825da76410c181273ba90b1 # v7", None, "e470010ca3a718d9"),
    ("Set up MSVC (x64)", None, "6d78c269472e76d7"),
    ("Install GStreamer (MSVC)", None, "0cbd0d8ad743d298"),
    (
        "actions/setup-python@6d4fd22b20465ccc0f7354476588e8df7c9ca0e0 # v7",
        None,
        "7cd17abafc1ab6e0",
    ),
    (
        "dtolnay/rust-toolchain@39008827e6b4319a349e9a42dfc90579dd25f1ca # stable",
        None,
        "2e18e593e02e2fb0",
    ),
    ("Build Windows installer and zip", None, "d32aaf11b382ed28"),
    ("Test silent install, packaged service and uninstall", None, "782e586be86971e7"),
    (f"{UPLOAD_ARTIFACT} # v7", "matrix.edition == 'free'", "161752c8a4a3bb8a"),
    ("Stage Unlimited packages privately", "matrix.edition == 'unlimited'", "7ee523e6224539a3"),
]

SIGNING_STEPS = [
    "Check the SignPath settings",
    "Upload the program files to sign",
    "Sign the program files (SignPath)",
    "Put the signed program files in the bundle and rebuild the zip and installer",
    "Upload the installer to sign",
    "Sign the installer (SignPath)",
    "Put the signed installer in place",
]


class Step:
    def __init__(self, text: str) -> None:
        # Comments between steps belong to the next step, not this one.
        self.text = "\n".join(
            line
            for line in text.splitlines()
            if not (line.strip().startswith("#") and len(line) - len(line.lstrip()) <= 8)
        )
        self.label = self._value("name") or self._value("uses") or ""

    def _value(self, key: str) -> str | None:
        match = re.search(rf"^        {key}: (.+)$", self.text, re.MULTILINE)
        return match.group(1) if match else None

    @property
    def condition(self) -> str | None:
        return self._value("if")

    @property
    def uses(self) -> str | None:
        return self._value("uses")

    @property
    def run(self) -> str:
        if "\n        run: |\n" in self.text:
            body = self.text.split("\n        run: |\n", 1)[1]
            lines = []
            for line in body.splitlines():
                if line.strip() and not line.startswith("          "):
                    break
                lines.append(line[10:])
            return "\n".join(lines) + "\n"
        return self._value("run") or ""

    @property
    def digest(self) -> str:
        lines = [
            line.rstrip()
            for line in self.text.splitlines()
            if line.strip() and not line.strip().startswith("#")
        ]
        return hashlib.sha256("\n".join(lines).encode()).hexdigest()[:16]


@pytest.fixture(scope="module")
def workflow() -> str:
    return RELEASE_WORKFLOW.read_text()


@pytest.fixture(scope="module")
def job(workflow: str) -> str:
    return _jobs(workflow)["package-windows"]


@pytest.fixture(scope="module")
def steps(job: str) -> list[Step]:
    body = job.split("\n    steps:\n", 1)[1]
    return [Step("        " + chunk) for chunk in re.split(r"(?m)^      - ", body)[1:]]


def _step(steps: list[Step], label: str) -> Step:
    [step] = [step for step in steps if step.label == label]
    return step


def _header(job: str) -> str:
    return job.split("\n    steps:\n", 1)[0]


def _configuration_files(name: str) -> list[str]:
    root = ET.parse(ARTIFACT_CONFIGURATIONS / f"{name}.xml").getroot()
    [archive] = root.findall(f"{NAMESPACE}zip-file")
    files = []

    def walk(element: ET.Element, prefix: str) -> None:
        for child in element:
            path = child.get("path", "")
            if child.tag == f"{NAMESPACE}directory":
                walk(child, f"{prefix}{path}/")
            elif child.tag == f"{NAMESPACE}pe-file":
                assert child.find(f"{NAMESPACE}authenticode-sign") is not None, path
                files.append(prefix + path)

    walk(archive, "")
    return files


# --- the gate -------------------------------------------------------------------


def test_signing_is_decided_once_in_the_job_env(job: str) -> None:
    header = _header(job)
    assert f"      SIGNPATH_SIGN: ${{{{ {GATE} }}}}" in header.splitlines()
    # The longer time limit only for a signing run: 90 minutes as before otherwise.
    assert f"    timeout-minutes: ${{{{ ({GATE}) && 360 || 90 }}}}" in header.splitlines()


def test_every_signing_step_is_gated_and_nothing_else_is(steps: list[Step]) -> None:
    gated = [step.label for step in steps if step.condition == STEP_GATE]
    assert gated == SIGNING_STEPS
    for step in steps:
        touches_signing = (
            "SIGNPATH" in step.text
            or (step.uses or "").startswith("signpath/")
            or "Get-AuthenticodeSignature" in step.text
            or "build/signpath" in step.text
        )
        assert touches_signing == (step.condition == STEP_GATE), step.label


def test_signpath_settings_and_secrets_are_read_only_in_gated_steps(
    workflow: str, job: str, steps: list[Step]
) -> None:
    jobs = _jobs(workflow)
    assert [name for name, body in jobs.items() if "SIGNPATH" in body] == ["package-windows"]
    header = _header(job)
    assert "secrets." not in header
    assert [line for line in header.splitlines() if "vars." in line] == [
        line for line in header.splitlines() if GATE in line
    ]
    for step in steps:
        if step.condition == STEP_GATE:
            continue
        assert "vars." not in step.text, step.label
        assert "SIGNPATH" not in step.text, step.label
    for step in steps:
        if "secrets.SIGNPATH_API_TOKEN" in step.text:
            assert step.condition == STEP_GATE, step.label


def test_a_run_without_signing_runs_the_same_steps_as_before(job: str, steps: list[Step]) -> None:
    unsigned = [step for step in steps if step.condition != STEP_GATE]
    assert [(step.label, step.condition, step.digest) for step in unsigned] == UNSIGNED_STEPS
    build = _step(steps, "Build Windows installer and zip")
    assert build.run == (
        './scripts/package_windows.ps1 -Version "$env:RELEASE_VERSION" '
        '-Edition "${{ matrix.edition }}" -OutDir dist/release'
    )
    smoke = _step(steps, "Test silent install, packaged service and uninstall")
    assert smoke.run == "./scripts/smoke_windows_installer.ps1 -OutDir dist/release"
    release = _step(steps, f"{UPLOAD_ARTIFACT} # v7")
    assert "name: release-windows-x86_64-${{ matrix.edition }}" in release.text
    assert "dist/release/*.zip\n            dist/release/*-setup.exe" in release.text
    header = _header(job)
    assert "    runs-on: windows-2022" in header
    assert "    needs: [version, ci-passed]" in header
    assert "edition: [free, unlimited]" in header
    # The job keeps the workflow's read-only token.
    assert "permissions:" not in header


def test_signing_happens_after_the_build_and_before_the_install_test_and_uploads(
    steps: list[Step],
) -> None:
    labels = [step.label for step in steps]
    assert labels[0] == "Check the SignPath settings", "fails before the long build"
    build = labels.index("Build Windows installer and zip")
    smoke = labels.index("Test silent install, packaged service and uninstall")
    assert labels[build + 1 : smoke] == SIGNING_STEPS[1:]


def test_publish_and_checksums_still_take_only_the_release_artifacts(
    workflow: str, steps: list[Step]
) -> None:
    jobs = _jobs(workflow)
    assert "pattern: release-*-free" in jobs["publish"]
    assert "xargs sha256sum > SHA256SUMS" in jobs["publish"]
    for step in steps:
        if step.condition == STEP_GATE and step.uses and step.uses.startswith(UPLOAD_ARTIFACT):
            name = re.search(r"^          name: (.+)$", step.text, re.MULTILINE).group(1)
            assert name.startswith("signpath-") and name.endswith("-${{ matrix.edition }}")
            assert "retention-days: 1" in step.text
            assert "if-no-files-found: error" in step.text
            # Not a release asset: the signed files reach dist/release by replacement.
            assert not name.startswith("release-")


def test_enabled_runs_fail_without_the_signpath_settings(steps: list[Step], tmp_path: Path) -> None:
    script = _step(steps, "Check the SignPath settings").run

    def run(token: str, organization: str) -> tuple[subprocess.CompletedProcess[str], str]:
        output = tmp_path / "output"
        output.write_text("")
        result = subprocess.run(
            ["bash", "-c", script],
            capture_output=True,
            text=True,
            env={
                "PATH": os.defpath,
                "SIGNPATH_API_TOKEN": token,
                "SIGNPATH_ORGANIZATION_ID": organization,
                "RELEASE_VERSION": "v1.2.3-rc.1",
                "GITHUB_OUTPUT": str(output),
            },
        )
        return result, output.read_text()

    result, output = run("", "")
    assert result.returncode == 1 and output == ""
    assert "::error::SIGNPATH_ENABLED is 'true' but the secret SIGNPATH_API_TOKEN" in result.stdout
    assert "the variable SIGNPATH_ORGANIZATION_ID is not set" in result.stdout
    result, _ = run("token", "")
    assert result.returncode == 1 and "SIGNPATH_API_TOKEN" not in result.stdout
    result, output = run("token", "organization")
    assert result.returncode == 0, result.stdout + result.stderr
    assert output == "version=1.2.3-rc.1\n"


# --- the SignPath requests ------------------------------------------------------------


def test_signpath_action_and_uploads_are_pinned_to_commits(steps: list[Step]) -> None:
    signing = [step for step in steps if step.condition == STEP_GATE and step.uses]
    assert [step.uses for step in signing] == [
        f"{UPLOAD_ARTIFACT} # v7",
        f"{SIGNPATH_ACTION} # v3.2",
        f"{UPLOAD_ARTIFACT} # v7",
        f"{SIGNPATH_ACTION} # v3.2",
    ]
    for step in signing:
        assert re.fullmatch(r"[\w./-]+@[0-9a-f]{40} # v[\d.]+", step.uses), step.uses


@pytest.mark.parametrize(
    ("label", "upload_id", "configuration", "output"),
    [
        (
            "Sign the program files (SignPath)",
            "signpath-upload-program-files",
            "windows-program-files",
            "build/signpath/program-files",
        ),
        (
            "Sign the installer (SignPath)",
            "signpath-upload-installer",
            "windows-installer",
            "build/signpath/installer",
        ),
    ],
)
def test_each_request_names_its_settings_artifact_and_configuration(
    steps: list[Step], label: str, upload_id: str, configuration: str, output: str
) -> None:
    step = _step(steps, label)
    expected = [
        "api-token: ${{ secrets.SIGNPATH_API_TOKEN }}",
        "organization-id: ${{ vars.SIGNPATH_ORGANIZATION_ID }}",
        "project-slug: ${{ vars.SIGNPATH_PROJECT_SLUG || 'neurowatch' }}",
        "signing-policy-slug: ${{ vars.SIGNPATH_POLICY_SLUG || 'release-signing' }}",
        f"artifact-configuration-slug: {configuration}",
        f"github-artifact-id: ${{{{ steps.{upload_id}.outputs.artifact-id }}}}",
        "wait-for-completion: true",
        f"output-artifact-directory: {output}",
        "version: ${{ toJSON(steps.signpath-settings.outputs.version) }}",
    ]
    for line in expected:
        assert line in step.text, line
    upload = [s for s in steps if f"id: {upload_id}" in s.text]
    assert len(upload) == 1 and upload[0].condition == STEP_GATE
    assert (ARTIFACT_CONFIGURATIONS / f"{configuration}.xml").is_file()


def test_signed_files_are_checked_before_they_are_used(steps: list[Step]) -> None:
    program = _step(
        steps, "Put the signed program files in the bundle and rebuild the zip and installer"
    ).run
    installer = _step(steps, "Put the signed installer in place").run
    for script in (program, installer):
        assert "Get-AuthenticodeSignature" in script
        assert "-ne 'Valid') { throw" in script
    # The bundle copy is checked before the zip and installer are built from it,
    # and the zip's copy afterwards.
    assert program.index("Assert-Signed (Join-Path $BundleDir $file)") < program.index(
        "Compress-Archive"
    )
    assert program.index("& $ISCC @IsccArgs") < program.index("Expand-Archive")


def test_the_rebuild_matches_package_windows_ps1(steps: list[Step]) -> None:
    script = WINDOWS_SCRIPT.read_text()
    rebuild = _step(
        steps, "Put the signed program files in the bundle and rebuild the zip and installer"
    ).run
    for line in (
        "$WorkDir = Join-Path $Root 'build/release-windows-x86_64'",
        "$BundleDir = Join-Path $WorkDir 'bundle/neurowatch'",
        "$AppIcon = Join-Path $Root 'ui/neurowatch/resources/icons/neurowatch.ico'",
        '$ZipPath = Join-Path $OutDir "neurowatch-$Version-windows-x86_64.zip"',
        "Set-Content -Path $PortableMarker -Value '' -Encoding ascii",
        "Compress-Archive -Path (Join-Path $WorkDir 'bundle/neurowatch') -DestinationPath $ZipPath",
        "Remove-Item -Force $PortableMarker",
        '$SetupPath = Join-Path $OutDir "neurowatch-$Version-windows-x86_64-setup.exe"',
    ):
        assert line in script, line
        assert line in rebuild, line
    defines = re.compile(r'"(/D\w+=\$\w+)"')
    assert defines.findall(rebuild) == defines.findall(script.split("[6/6]", 1)[1])
    assert "(Join-Path $Root 'scripts/installer/windows.iss')" in rebuild
    assert '"${env:ProgramFiles(x86)}\\Inno Setup 6\\ISCC.exe"' in rebuild
    assert '"${env:ProgramFiles(x86)}\\Inno Setup 6\\ISCC.exe"' in script


# --- artifact configurations ---------------------------------------------------


def test_artifact_configurations_are_well_formed_and_only_these_two() -> None:
    names = sorted(path.stem for path in ARTIFACT_CONFIGURATIONS.glob("*.xml"))
    assert names == ["windows-installer", "windows-program-files"]
    for name in names:
        root = ET.parse(ARTIFACT_CONFIGURATIONS / f"{name}.xml").getroot()
        assert root.tag == f"{NAMESPACE}artifact-configuration"
        [parameter] = root.iter(f"{NAMESPACE}parameter")
        assert parameter.get("name") == "version" and parameter.get("required") == "true"
        for pe in root.iter(f"{NAMESPACE}pe-file"):
            assert pe.get("product-name") == "NeuroWatch"
            assert pe.get("product-version") == "${version}"


def test_program_files_configuration_matches_the_upload(steps: list[Step]) -> None:
    upload = _step(steps, "Upload the program files to sign").text
    uploaded = re.findall(rf"^            {re.escape(BUNDLE)}/(.+)$", upload, re.MULTILINE)
    assert sorted(_configuration_files("windows-program-files")) == sorted(uploaded)
    rebuild = _step(
        steps, "Put the signed program files in the bundle and rebuild the zip and installer"
    ).run
    files = re.search(r"\$Files = @\((.+)\)", rebuild).group(1)
    assert sorted(re.findall(r"'([^']+)'", files)) == sorted(uploaded)


def test_installer_configuration_matches_the_upload(steps: list[Step]) -> None:
    [setup] = _configuration_files("windows-installer")
    assert setup == "neurowatch-${version}-windows-x86_64-setup.exe"
    script = WINDOWS_SCRIPT.read_text()
    assert setup.replace("${version}", "$Version") in script
    upload = _step(steps, "Upload the installer to sign").text
    assert "          path: dist/release/*-setup.exe" in upload.splitlines()


# --- documentation -------------------------------------------------------------


def test_the_docs_name_every_setting_the_workflow_reads(job: str) -> None:
    docs = DOCS.read_text()
    names = set(re.findall(r"(?:vars|secrets)\.(SIGNPATH_\w+)", job))
    assert names == {
        "SIGNPATH_ENABLED",
        "SIGNPATH_SIGN_UNLIMITED",
        "SIGNPATH_API_TOKEN",
        "SIGNPATH_ORGANIZATION_ID",
        "SIGNPATH_PROJECT_SLUG",
        "SIGNPATH_POLICY_SLUG",
    }
    for name in names | {"SIGNPATH_SIGN", "windows-program-files", "windows-installer"}:
        assert f"`{name}`" in docs, name
    for default in ("`neurowatch`", "`release-signing`", "GitHub.com", "SignPath GitHub App"):
        assert default in docs, default
    assert "**Status: prepared, off.**" in docs
    assert "(docs/code-signing.md)" in (ROOT / "README.md").read_text()
