"""Core guarantee tests: the real ``nw-backend`` in a sandbox, mock cameras, a fake cloud.

Run: ``cargo build -p nw-backend`` (a debug build), then ``uv run pytest tests/core``.
They are not part of the default test run (``testpaths`` is ``tests/ui``) and each
scenario takes minutes: ``tests/core/run_parallel.py`` runs them side by side, as
CI does. See README.md in this folder.
"""

from __future__ import annotations

import os
import shutil
import sys
from pathlib import Path

import pytest

sys.path.insert(0, str(Path(__file__).parent))

from nwcore import media
from nwcore.cameras import MockCamera
from nwcore.fakecloud import FakeCloud
from nwcore.sandbox import Sandbox, backend_binary


def pytest_configure(config: pytest.Config) -> None:
    config.addinivalue_line(
        "markers", "core: core guarantee scenario (real recorder, minutes long)"
    )


def pytest_collection_modifyitems(items: list[pytest.Item]) -> None:
    for item in items:
        if "tests/core/" in item.nodeid.replace("\\", "/"):
            item.add_marker(pytest.mark.core)


_measured: list[tuple[str, str, object]] = []


def pytest_runtest_logreport(report: pytest.TestReport) -> None:
    if report.when == "call":
        for name, value in report.user_properties:
            _measured.append((report.nodeid.split("::")[-1], name, value))


def pytest_terminal_summary(terminalreporter) -> None:  # type: ignore[no-untyped-def]
    if _measured:
        terminalreporter.section("core measurements")
        for test, name, value in _measured:
            terminalreporter.write_line(f"{test}: {name} = {value}")


@pytest.fixture(scope="session", autouse=True)
def _tools() -> None:
    try:
        backend_binary()
    except FileNotFoundError as error:
        pytest.fail(str(error))
    for tool in ("ffprobe", "ffmpeg"):
        if not media.have(tool):
            pytest.fail(f"{tool} is needed to judge recordings (apt install ffmpeg)")


@pytest.hookimpl(hookwrapper=True)
def pytest_runtest_makereport(item: pytest.Item, call: pytest.CallInfo):  # type: ignore[type-arg]
    outcome = yield
    setattr(item, f"rep_{call.when}", outcome.get_result())


@pytest.fixture
def make_sandbox(request: pytest.FixtureRequest):
    made: list[Sandbox] = []

    def make(**options) -> Sandbox:
        box = Sandbox(request.node.name.replace("test_", "")[:12], **options)
        made.append(box)
        return box

    yield make
    report = getattr(request.node, "rep_call", None)
    failed = report is not None and report.failed
    logs = os.environ.get("NW_CORE_LOGS")
    for box in made:
        if failed and logs:
            target = Path(logs) / request.node.name
            target.mkdir(parents=True, exist_ok=True)
            for log in box.root.glob("*.log"):
                shutil.copy2(log, target / log.name)
        box.keep = box.keep or (failed and os.environ.get("NW_CORE_KEEP_ON_FAIL") == "1")
        box.close()


@pytest.fixture
def make_camera(make_sandbox):
    cameras: list[MockCamera] = []

    def make(sandbox: Sandbox, name: str, **options) -> MockCamera:
        camera = MockCamera(name, sandbox.root, **options).start()
        cameras.append(camera)
        return camera

    yield make
    for camera in cameras:
        camera.thaw()
        camera.stop()


@pytest.fixture
def fake_cloud():
    cloud = FakeCloud().start()
    yield cloud
    cloud.stop()
