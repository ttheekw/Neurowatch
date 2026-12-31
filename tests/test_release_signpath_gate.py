"""Contract tests for the optional SignPath signing of the Windows packages.

Signing is off unless the repository variable SIGNPATH_ENABLED is 'true', and
even then only the build of a release tag signs, once CI passed on its commit
(docs/code-signing.md). These tests check that the steps are gated, which runs
sign (by running the workflow's own scripts and evaluating its own conditions),
that a run without signing runs the same steps as before, and that the SignPath
artifact configurations match the files the workflow sends. Nothing is built or
signed.
"""

from __future__ import annotations

import hashlib
import os
import re
import subprocess
import textwrap
import xml.etree.ElementTree as ET
from dataclasses import dataclass
from pathlib import Path
from typing import Any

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

# The one condition for signing, computed once in the job's env: on, in the
# official repository, never for a pull request, and only for the build of a
# release tag (pushed or published, not a manual run) whose CI check passed.
GATE = (
    "vars.SIGNPATH_ENABLED == 'true' && github.repository == 'ttheekw/Neurowatch' && "
    "!startsWith(github.event_name, 'pull_request') && "
    "(github.event_name == 'push' || github.event_name == 'release') && "
    "startsWith(github.ref, 'refs/tags/v') && "
    "needs.version.outputs.release-build == 'true' && "
    "needs.ci-passed.result == 'success' && needs.ci-passed.outputs.passed == 'true'"
)
STEP_GATE = "env.SIGNPATH_SIGN == 'true'"

# The package-windows steps of a run without signing, in order: name or action,
# condition, and a digest of the step's text (comment lines left out). They are
# the steps the job ran before signing was added (since then collapsed to one
# official build: no edition matrix, no private staging); change a digest only
# together with a deliberate change to that step.
UNSIGNED_STEPS = [
    ("actions/checkout@3d3c42e5aac5ba805825da76410c181273ba90b1 # v7", None, "e470010ca3a718d9"),
    ("Set up MSVC (x64)", None, "6d78c269472e76d7"),
    ("Install GStreamer (MSVC)", None, "114e28aceb44f1c1"),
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
    ("Build Windows installer and zip", None, "8c227cdc57b36082"),
    ("Test silent install, packaged service and uninstall", None, "8bddc993ca5ae93f"),
    (f"{UPLOAD_ARTIFACT} # v7", None, "69ee474b7e323540"),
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


def _folded(header: str, key: str) -> str:
    """The value of ``key: >-`` in the job header, folded to one line as YAML does."""
    lines = header.splitlines()
    [start] = [i for i, line in enumerate(lines) if line.strip() == f"{key}: >-"]
    indent = len(lines[start]) - len(lines[start].lstrip())
    body = []
    for line in lines[start + 1 :]:
        if len(line) - len(line.lstrip()) <= indent:
            break
        body.append(line)
    # Folding joins lines with a space only when they share one indentation.
    assert len({len(line) - len(line.lstrip()) for line in body}) == 1, key
    return " ".join(line.strip() for line in body)


def _expression(value: str) -> str:
    assert value.startswith("${{ ") and value.endswith(" }}"), value
    return value[4:-3]


# --- GitHub Actions expressions ------------------------------------------------
# Enough of the expression language to evaluate the workflow's own conditions:
# literals, context properties, !, ==, !=, &&, ||, parentheses and startsWith().
# As in GitHub, strings compare case-insensitively, a missing property is null,
# and && and || give one of their operands.

_TOKEN = re.compile(
    r"\s*(?:(?P<string>'(?:[^']|'')*')|(?P<number>\d+)|(?P<op>&&|\|\||==|!=|[!(),])"
    r"|(?P<name>[A-Za-z_][\w.-]*))"
)


def _tokens(expression: str) -> list[tuple[str, str]]:
    tokens, position = [], 0
    while expression[position:].strip():
        match = _TOKEN.match(expression, position)
        assert match, f"cannot read {expression[position:]!r}"
        tokens.append((match.lastgroup, match.group(match.lastgroup)))
        position = match.end()
    return tokens


def _number(value: Any) -> float:
    if value is None:
        return 0.0
    if isinstance(value, (bool, int, float)):
        return float(value)
    try:
        return float(value) if value.strip() else 0.0
    except ValueError:
        return float("nan")


def _equal(left: Any, right: Any) -> bool:
    if isinstance(left, str) and isinstance(right, str):
        return left.casefold() == right.casefold()
    if type(left) is type(right):
        return left == right
    return _number(left) == _number(right)


def _truthy(value: Any) -> bool:
    return value not in (None, False, 0, "")


def evaluate(expression: str, context: dict[str, Any]) -> Any:
    """Evaluate ``expression`` with ``context`` (dotted names such as ``github.ref``)."""
    tokens = _tokens(expression)
    position = 0

    def peek() -> str | None:
        return tokens[position][1] if position < len(tokens) else None

    def take(expected: str | None = None) -> tuple[str, str]:
        nonlocal position
        kind, text = tokens[position]
        assert expected is None or text == expected, (expected, text)
        position += 1
        return kind, text

    def either() -> Any:
        value = both()
        while peek() == "||":
            take()
            right = both()
            value = value if _truthy(value) else right
        return value

    def both() -> Any:
        value = compare()
        while peek() == "&&":
            take()
            right = compare()
            value = right if _truthy(value) else value
        return value

    def compare() -> Any:
        value = unary()
        if peek() in ("==", "!="):
            _, op = take()
            equal = _equal(value, unary())
            value = equal if op == "==" else not equal
        return value

    def unary() -> Any:
        if peek() == "!":
            take()
            return not _truthy(unary())
        return primary()

    def primary() -> Any:
        kind, text = take()
        if text == "(":
            value = either()
            take(")")
            return value
        if kind == "string":
            return text[1:-1].replace("''", "'")
        if kind == "number":
            return int(text)
        if text in ("true", "false"):
            return text == "true"
        if text == "null":
            return None
        if peek() == "(":
            take("(")
            args = [either()]
            while peek() == ",":
                take()
                args.append(either())
            take(")")
            assert text == "startsWith", f"unsupported function {text}"
            haystack, needle = ("" if arg is None else str(arg) for arg in args)
            return haystack.casefold().startswith(needle.casefold())
        assert kind == "name", text
        return context.get(text)

    value = either()
    assert position == len(tokens), f"unread: {tokens[position:]}"
    return value


def _as_env(value: Any) -> str:
    """How GitHub writes an expression's result into an environment variable."""
    if isinstance(value, bool):
        return "true" if value else "false"
    return "" if value is None else str(value)


def test_the_expression_evaluator_follows_github() -> None:
    context = {"github.ref": "refs/tags/v1.2.3", "vars.ON": "true"}
    assert evaluate("startsWith(github.ref, 'refs/tags/v')", context) is True
    assert evaluate("startsWith(github.ref, 'REFS/TAGS/V')", context) is True
    assert evaluate("startsWith(github.missing, 'refs/')", context) is False
    assert evaluate("vars.ON == 'TRUE'", context) is True
    assert evaluate("vars.OFF == 'true'", context) is False
    assert evaluate("vars.OFF == ''", context) is True  # null and '' are both 0
    assert evaluate("!vars.OFF && 'x' || 'y'", context) == "x"
    assert evaluate("(vars.OFF == 'true') && 360 || 90", context) == 90
    assert evaluate("(vars.ON == 'true') && 360 || 90", context) == 360
    assert evaluate("'it''s' != 'its'", context) is True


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
    assert _expression(_folded(header, "SIGNPATH_SIGN")) == GATE
    # The longer time limit only for a signing run: 90 minutes as before otherwise.
    assert _expression(_folded(header, "timeout-minutes")) == f"({GATE}) && 360 || 90"
    # The job runs only when the version and CI gate jobs succeeded.
    assert "    needs: [version, ci-passed]" in header.splitlines()
    assert not re.search(r"^    if:", header, re.MULTILINE)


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
    # The only variable the header reads is SIGNPATH_ENABLED, in the gate.
    assert set(re.findall(r"vars\.\w+", header)) == {"vars.SIGNPATH_ENABLED"}
    assert header.count("vars.") == 2  # SIGNPATH_SIGN and timeout-minutes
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
        './scripts/package_windows.ps1 -Version "$env:RELEASE_VERSION" -OutDir dist/release'
    )
    smoke = _step(steps, "Test silent install, packaged service and uninstall")
    assert smoke.run == "./scripts/smoke_windows_installer.ps1 -OutDir dist/release"
    release = _step(steps, f"{UPLOAD_ARTIFACT} # v7")
    assert "name: release-windows-x86_64\n" in release.text
    assert "dist/release/*.zip\n            dist/release/*-setup.exe" in release.text
    header = _header(job)
    assert "    runs-on: windows-2022" in header
    assert "    needs: [version, ci-passed]" in header
    # One official build: no edition matrix.
    assert "matrix" not in header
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
    assert "pattern: release-*\n" in jobs["publish"]
    assert "xargs sha256sum > SHA256SUMS" in jobs["publish"]
    for step in steps:
        if step.condition == STEP_GATE and step.uses and step.uses.startswith(UPLOAD_ARTIFACT):
            name = re.search(r"^          name: (.+)$", step.text, re.MULTILINE).group(1)
            assert name in ("signpath-program-files", "signpath-installer")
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


# --- which runs sign: the workflow's own scripts and conditions -------------------

OFFICIAL = "ttheekw/Neurowatch"


@dataclass(frozen=True)
class Run:
    """One run of the release workflow, as GitHub would start it."""

    event: str
    ref: str
    version_input: str = ""  # workflow_dispatch's `version`
    release_tag: str = ""  # github.event.release.tag_name
    ci_passes: bool = True  # what scripts/release_ci_gate.py decides
    enabled: str | None = "true"  # vars.SIGNPATH_ENABLED (None: not set)
    repository: str = OFFICIAL


def _step_script(job: str, marker: str) -> str:
    """The ``run: |`` script of the step after ``marker``: its lines indented 10+."""
    script = job.split(marker, 1)[1].split("        run: |\n", 1)[1]
    lines = []
    for line in script.splitlines():
        if line.strip() and not line.startswith(" " * 10):
            break
        lines.append(line)
    return textwrap.dedent("\n".join(lines)) + "\n"


def _outputs(path: Path) -> dict[str, str]:
    return dict(line.split("=", 1) for line in path.read_text().splitlines())


def _simulate(workflow: str, run: Run, tmp_path: Path) -> dict[str, Any] | None:
    """What package-windows does in ``run``: None when the job does not run."""
    jobs = _jobs(workflow)
    github = {
        "github.event_name": run.event,
        "github.ref": run.ref,
        "github.repository": run.repository,
    }
    env = {
        "PATH": os.defpath,
        "GITHUB_EVENT_NAME": run.event,
        "GITHUB_REF": run.ref,
        "GITHUB_REF_NAME": run.ref.split("/", 2)[2],
        "GITHUB_REPOSITORY": run.repository,
        "GITHUB_SHA": "a" * 40,
    }

    # The version job.
    version_output = tmp_path / "version-output"
    version_output.write_text("")
    version = subprocess.run(
        ["bash", "-e", "-c", _step_script(jobs["version"], "      - id: version")],
        capture_output=True,
        text=True,
        env={
            **env,
            "INPUT_VERSION": run.version_input,
            "RELEASE_TAG": run.release_tag,
            "GITHUB_OUTPUT": str(version_output),
        },
    )
    if version.returncode != 0:
        return None
    version_outputs = _outputs(version_output)

    # The CI gate job, with a stand-in for scripts/release_ci_gate.py.
    gate = jobs["ci-passed"]
    ci_output = tmp_path / "ci-output"
    ci_output.write_text("")
    condition = re.search(r"^        if: (.+)$", gate, re.MULTILINE).group(1)
    if _truthy(evaluate(condition, github)):
        bin_dir = tmp_path / "bin"
        bin_dir.mkdir(exist_ok=True)
        python = bin_dir / "python3"
        python.write_text(f"#!/bin/sh\nexit {0 if run.ci_passes else 1}\n")
        python.chmod(0o755)
        ci = subprocess.run(
            ["bash", "-e", "-c", _step_script(gate, "        id: ci\n")],
            capture_output=True,
            text=True,
            env={
                **env,
                "PATH": f"{bin_dir}{os.pathsep}{os.defpath}",
                "GITHUB_OUTPUT": str(ci_output),
            },
        )
        if ci.returncode != 0:
            return None  # ci-passed failed, so package-windows does not run
    ci_outputs = _outputs(ci_output)

    # package-windows (it runs: both jobs it needs succeeded).
    context = {
        **github,
        "vars.SIGNPATH_ENABLED": run.enabled,
        "needs.version.outputs.release-build": version_outputs.get("release-build", ""),
        "needs.ci-passed.result": "success",
        "needs.ci-passed.outputs.passed": ci_outputs.get("passed", ""),
    }
    return _package_windows(workflow, context)


def _package_windows(workflow: str, context: dict[str, Any]) -> dict[str, Any]:
    job = _jobs(workflow)["package-windows"]
    header = _header(job)
    sign = _as_env(evaluate(_expression(_folded(header, "SIGNPATH_SIGN")), context))
    timeout = evaluate(_expression(_folded(header, "timeout-minutes")), context)
    body = job.split("\n    steps:\n", 1)[1]
    steps = [Step("        " + chunk) for chunk in re.split(r"(?m)^      - ", body)[1:]]
    ran = [
        step.label
        for step in steps
        if step.condition is None
        or _truthy(evaluate(step.condition, {**context, "env.SIGNPATH_SIGN": sign}))
    ]
    return {"sign": sign, "timeout": timeout, "steps": ran}


UNSIGNED_LABELS = [label for label, _condition, _digest in UNSIGNED_STEPS]

SIGNING_RUNS = [
    Run("push", "refs/tags/v1.2.3"),
    Run("push", "refs/tags/v1.2.3-rc.1"),
    Run("push", "refs/tags/v10.20.30-rc.12"),
    Run("release", "refs/tags/v1.2.3", release_tag="v1.2.3"),
    Run("release", "refs/tags/v0.3.0-rc.2", release_tag="v0.3.0-rc.2"),
]

# Built and tested as usual, but not signed: signing on and its settings
# missing changes nothing for them.
UNSIGNED_RUNS = [
    # Manual test builds, on a branch or on a tag.
    Run("workflow_dispatch", "refs/heads/main", version_input="v1.2.3-rc.1"),
    Run("workflow_dispatch", "refs/heads/feature/signing", version_input="v1.2.3"),
    Run("workflow_dispatch", "refs/tags/v1.2.3", version_input="v1.2.3"),
    Run("workflow_dispatch", "refs/tags/v1.2.3-rc.1", version_input="v1.2.3-rc.1"),
    Run("workflow_dispatch", "refs/tags/v1.2.3", version_input="v1.2.4"),
    # A release whose tag is not the ref the run is for.
    Run("release", "refs/tags/v1.2.3", release_tag="v1.2.4"),
    # Signing off.
    Run("push", "refs/tags/v1.2.3", enabled=None),
    Run("push", "refs/tags/v1.2.3", enabled=""),
    Run("push", "refs/tags/v1.2.3", enabled="false"),
    Run("release", "refs/tags/v1.2.3", release_tag="v1.2.3", enabled="1"),
    # Forks.
    Run("push", "refs/tags/v1.2.3", repository="someone/Neurowatch"),
    Run("release", "refs/tags/v1.2.3-rc.1", release_tag="v1.2.3-rc.1", repository="x/y"),
]

# Nothing is built: an invalid ref or version, or CI did not pass.
UNBUILT_RUNS = [
    Run("push", "refs/tags/v1.2"),
    Run("push", "refs/tags/v1.2.3-beta"),
    Run("push", "refs/tags/v1.2.3-rc.0"),
    Run("push", "refs/tags/v1.2.3-rc.1.2"),
    Run("push", "refs/tags/1.2.3"),
    Run("push", "refs/heads/main"),
    Run("release", "refs/tags/latest", release_tag="latest"),
    Run("workflow_dispatch", "refs/heads/main", version_input="main"),
    Run("push", "refs/tags/v1.2.3", ci_passes=False),
    Run("release", "refs/tags/v1.2.3-rc.1", release_tag="v1.2.3-rc.1", ci_passes=False),
]


@pytest.mark.parametrize("run", SIGNING_RUNS, ids=repr)
def test_a_release_tag_build_whose_ci_passed_signs(workflow: str, run: Run, tmp_path: Path) -> None:
    result = _simulate(workflow, run, tmp_path)
    assert result is not None
    assert result["sign"] == "true" and result["timeout"] == 360
    assert result["steps"][0] == "Check the SignPath settings"
    assert [label for label in result["steps"] if label in SIGNING_STEPS] == SIGNING_STEPS
    assert [label for label in result["steps"] if label not in SIGNING_STEPS] == UNSIGNED_LABELS


@pytest.mark.parametrize("run", UNSIGNED_RUNS, ids=repr)
def test_other_runs_build_unsigned_as_before(workflow: str, run: Run, tmp_path: Path) -> None:
    result = _simulate(workflow, run, tmp_path)
    assert result is not None, "still built"
    assert result["sign"] == "false" and result["timeout"] == 90
    # No signing step runs, so the SignPath settings are neither read nor needed.
    assert result["steps"] == UNSIGNED_LABELS


@pytest.mark.parametrize("run", UNBUILT_RUNS, ids=repr)
def test_invalid_refs_and_failed_ci_build_nothing(workflow: str, run: Run, tmp_path: Path) -> None:
    assert _simulate(workflow, run, tmp_path) is None


def test_the_ci_gate_reports_passed_only_after_the_check_ran(workflow: str) -> None:
    gate = _jobs(workflow)["ci-passed"]
    assert "      passed: ${{ steps.ci.outputs.passed }}" in gate.splitlines()
    script = _step_script(gate, "        id: ci\n")
    check, report = script.strip().splitlines()
    assert check.startswith("python3 scripts/release_ci_gate.py ")
    assert report == 'echo "passed=true" >> "$GITHUB_OUTPUT"'


SIGNING_CONTEXT = {
    "vars.SIGNPATH_ENABLED": "true",
    "github.repository": OFFICIAL,
    "github.event_name": "push",
    "github.ref": "refs/tags/v1.2.3",
    "needs.version.outputs.release-build": "true",
    "needs.ci-passed.result": "success",
    "needs.ci-passed.outputs.passed": "true",
}


@pytest.mark.parametrize(
    ("name", "value"),
    [
        ("vars.SIGNPATH_ENABLED", None),
        ("vars.SIGNPATH_ENABLED", "false"),
        ("github.repository", "fork/Neurowatch"),
        ("github.event_name", "workflow_dispatch"),
        ("github.event_name", "pull_request"),
        ("github.event_name", "pull_request_target"),
        ("github.event_name", "schedule"),
        ("github.ref", "refs/heads/main"),
        ("github.ref", "refs/pull/1/merge"),
        ("needs.version.outputs.release-build", "false"),
        ("needs.version.outputs.release-build", None),
        ("needs.ci-passed.result", "failure"),
        ("needs.ci-passed.result", "skipped"),
        ("needs.ci-passed.result", "cancelled"),
        ("needs.ci-passed.outputs.passed", None),
        ("needs.ci-passed.outputs.passed", ""),
    ],
)
def test_every_part_of_the_gate_is_required(workflow: str, name: str, value: Any) -> None:
    # Each part alone stops signing, even if package-windows ever ran after a
    # failed or skipped CI gate.
    assert _package_windows(workflow, SIGNING_CONTEXT)["sign"] == "true"
    result = _package_windows(workflow, {**SIGNING_CONTEXT, name: value})
    assert result["sign"] == "false" and result["timeout"] == 90
    assert result["steps"] == UNSIGNED_LABELS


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


def test_the_docs_say_only_release_tag_builds_sign() -> None:
    docs = DOCS.read_text()
    # Manual runs used to be the way to test signing; they no longer sign.
    assert "Testing with a manual run" not in docs
    for phrase in (
        "manual runs never do",
        "never by hand (`workflow_dispatch`), not even on a tag",
        "`release-build`",
        "`vMAJOR.MINOR.PATCH` or `vMAJOR.MINOR.PATCH-rc.N`",
        "`passed`",
        "A manual run (**Actions > Release > Run workflow**, on a branch or a tag) never\nsigns",
        "first the\nprogram files, then the installer",
    ):
        assert phrase in docs, phrase
    releasing = (ROOT / "docs/releasing.md").read_text()
    assert "never code-signed" in releasing
    assert "never Authenticode-signed, even with signing\nturned on" in releasing
