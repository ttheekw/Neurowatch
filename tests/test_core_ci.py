"""Static contract tests: CI runs the core guarantee scenarios (nothing is run here).

The scenarios are described in ``tests/core/README.md``. These tests keep CI honest about
them: the jobs exist, build the recorder as a debug build (the cloud tests need one),
run every scenario, fail when the small filesystem cannot be mounted, and Windows gets
the tests only it can run.
"""

from __future__ import annotations

import re
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
CI = (ROOT / ".github/workflows/ci.yml").read_text()
CORE = ROOT / "tests" / "core"


def _job(name: str) -> str:
    start = re.search(rf"^  {re.escape(name)}:\n", CI, re.MULTILINE)
    assert start, f"ci.yml has no job {name}"
    rest = CI[start.end() :]
    following = re.search(r"^  [a-z][\w-]*:\n", rest, re.MULTILINE)
    return rest[: following.start()] if following else rest


def test_the_core_job_builds_the_recorder_and_runs_every_scenario() -> None:
    job = _job("core")
    assert "runs-on: ubuntu-24.04" in job
    # A debug build: release builds ignore NW_CLOUD_ENDPOINT, so the fake cloud needs one.
    assert "cargo build -p nw-backend" in job and "--release" not in job
    assert "nw-analytics-sdk" in job  # the plugin bridge for R6
    assert "scripts/install_clang21.sh" in job
    for package in (
        "gir1.2-gst-rtsp-server-1.0",
        "python3-gi",
        "ffmpeg",
        "gstreamer1.0-plugins-ugly",
    ):
        assert package in job, package
    assert "tests/core/run_parallel.py" in job
    # The small filesystem of R4 must be mounted in CI, not skipped.
    assert 'NW_CORE_REQUIRE_SMALL_FS: "1"' in job
    # Reports and the recorder's logs are kept even when a scenario failed.
    upload = job[job.index("Upload core reports") :]
    assert "if: ${{ !cancelled() }}" in upload and "reports/core/" in upload


def test_every_scenario_is_a_test_file_the_runner_and_the_readme_know() -> None:
    runner = (CORE / "run_parallel.py").read_text()
    readme = (CORE / "README.md").read_text()
    scenarios = {
        "R1": "test_r1_recording.py",
        "R2": "test_r2_camera_dropout.py",
        "R3": "test_r3_backend_killed.py",
        "R4": "test_r4_storage.py",
        "R5": "test_r5_cloud_misbehaves.py",
        "R6": "test_r6_plugin.py",
        "R7": "test_r7_upgrade.py",
        "R8": "test_r8_clock.py",
        "R12": "test_r12_wall_walk.py",
    }
    for name, filename in scenarios.items():
        assert (CORE / filename).is_file(), filename
        assert f'"{name}": "{filename}"' in runner, name
        assert re.search(rf"\b{name}\b", readme), name
        assert re.search(
            rf"^def test_{name.lower()}_", (CORE / filename).read_text(), re.MULTILINE
        ), name


def test_the_numbers_of_the_contract_are_what_the_scenarios_assert() -> None:
    """The plan's numbers (docs: core guarantees) live in the tests, not only in a document."""
    text = lambda name: (CORE / name).read_text()  # noqa: E731
    assert "GAP_LIMIT_MS = 2000" in text("test_r1_recording.py")
    assert "RETURN_LIMIT_S = 15" in text("test_r2_camera_dropout.py")
    assert "assert recovered <= RETURN_LIMIT_S" in text("test_r2_camera_dropout.py")
    assert "RESTART_LIMIT_S = 20" in text("test_r3_backend_killed.py")
    assert "BACK_WITHIN_S = 60" in text("nwcore/harness.py")
    assert "link_refused" in text("test_r5_cloud_misbehaves.py")  # only a 4401 close yields it
    assert "close(4401)" in text("test_r5_cloud_misbehaves.py")


def test_this_contract_runs_with_the_other_ci_contracts() -> None:
    assert re.search(r"pytest [^\n]*tests/test_ci_workflow\.py [^\n]*tests/test_core_ci\.py", CI)


def test_core_tests_are_not_part_of_the_default_test_run() -> None:
    pyproject = (ROOT / "pyproject.toml").read_text()
    assert 'testpaths    = ["tests/ui"]' in pyproject
    # ...and the python job's other pytest runs name their own files.
    assert not re.search(r"pytest[^\n]*tests/core", CI)


def test_windows_runs_the_tests_only_windows_can_run() -> None:
    job = _job("core-windows")
    assert "runs-on: windows-" in job
    assert "cargo test -p nw-backend" in job and "windows_zone" in job
    # A full Windows build of the recorder is heavy: merges to main and manual runs only.
    assert "refs/heads/main" in job and "workflow_dispatch" in job
    assert "Install GStreamer (MSVC)" in job and "Set up MSVC (x64)" in job


def test_the_windows_only_tests_exist() -> None:
    zone = (ROOT / "crates/nw-backend/src/cloud/link/windows_zone.rs").read_text()
    assert "fn the_zone_is_read_many_times_from_many_threads" in zone
    assert re.search(r"#\[cfg\(windows\)\]\s*#\[test\]\s*fn the_zone_is_read_many_times", zone) or (
        "cfg(windows)" in zone
    )


def test_windows_runs_the_token_files_access_list_test() -> None:
    """The local connection token file's owner-only access list is Windows code: its test
    runs only in the Windows job."""
    assert "ipc::token" in _job("core-windows")
    token = (ROOT / "crates/nw-backend/src/ipc/token.rs").read_text()
    assert re.search(
        r"#\[cfg\(windows\)\]\s*#\[test\]\s*fn on_windows_only_the_current_user_is_allowed", token
    )


def test_the_fake_cloud_is_held_to_the_shared_fixtures() -> None:
    text = (CORE / "test_fakecloud.py").read_text()
    for fixture in ("node-auth-v1.json", "enrollment-v1.json"):
        assert fixture in text
        assert (ROOT / "crates/nw-backend/src/cloud/link/fixtures" / fixture).is_file()


def test_the_core_files_name_no_private_repository() -> None:
    """This repository is public: tests and docs never name the private ones (the names are
    assembled here so that this file does not name them either)."""
    forbidden = tuple(
        ("Neuro" + "watch-" + tail).lower()
        for tail in ("web" + "app", "Backup-" + "Ingest", "V" + "Count")
    )
    for path in [
        *CORE.rglob("*.py"),
        *CORE.rglob("*.md"),
        *CORE.rglob("*.c"),
        *CORE.rglob("*.json"),
        *CORE.rglob("*.sql"),
        Path(__file__),
    ]:
        text = path.read_text().lower()
        for name in forbidden:
            assert name not in text, f"{path}: {name}"


def test_the_frozen_fixture_is_not_hidden_by_gitignore() -> None:
    """``*.mkv`` and ``*.key`` are ignored everywhere else; the fixture needs both."""
    ignore = (ROOT / ".gitignore").read_text()
    assert "!tests/core/fixtures/**/*.mkv" in ignore and "!tests/core/fixtures/**/*.key" in ignore
    for needed in (
        "config.json",
        "index.sql",
        "cloud.json",
        "cloud-node/node.key",
        "rec/.neurowatch-storage",
    ):
        assert (CORE / "fixtures" / "v0.2.1" / needed).is_file(), needed
    assert list((CORE / "fixtures" / "v0.2.1" / "rec").rglob("*.mkv"))


def test_the_frozen_fixtures_recordings_are_real_video_not_lfs_pointers() -> None:
    """CI checks out without Git LFS: a fixture recording stored in LFS arrives as
    a pointer, the recorder rightly drops it from the index, and R7 reads "lost
    from the index" (2026-12-02). `.gitattributes` keeps them out of LFS."""
    recordings = sorted((ROOT / "tests/core/fixtures").rglob("*.mkv"))
    assert recordings, "the fixture has recordings"
    for path in recordings:
        head = path.read_bytes()[:4]
        assert head == b"\x1a\x45\xdf\xa3", f"{path.relative_to(ROOT)} is not Matroska: {head!r}"
    attributes = (ROOT / ".gitattributes").read_text()
    assert "tests/core/fixtures/**/*.mkv -filter -diff -merge -text" in attributes
