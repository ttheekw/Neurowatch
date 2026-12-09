"""Frame ring names in /dev/shm: the same rule in the backend and the app.

Strict snap confinement only allows shared memory named
``snap.<SNAP_INSTANCE_NAME>.*``. Outside a snap the names do not change.
"""

from __future__ import annotations

import json
import os
import subprocess
import sys
from pathlib import Path

import pytest

from neurowatch.ipc import frame_reader

ROOT = Path(__file__).resolve().parents[2]
FIXTURE = ROOT / "tests" / "fixtures" / "shm_ring_names.json"
CASES = json.loads(FIXTURE.read_text(encoding="utf-8"))["cases"]


@pytest.mark.parametrize("case", CASES, ids=lambda case: repr(case["snap_instance_name"]))
def test_ring_name_prefix_matches_the_backend_fixture(case) -> None:
    # nw-core's ring_names_match_the_shared_fixture checks the same file.
    assert frame_reader.shm_name_prefix(case["snap_instance_name"]) == case["prefix"]


def test_ring_names_outside_a_snap_are_unchanged() -> None:
    assert frame_reader.shm_name_prefix(None) == "neurowatch_"
    assert frame_reader.shm_name_prefix("") == "neurowatch_"


def test_a_malformed_snap_instance_name_falls_back_to_the_usual_names() -> None:
    for bad in ("NeuroWatch", "../x", "n", "nw--x", "nw_", "a" * 41, "nw_abcdefghijk"):
        assert frame_reader.shm_name_prefix(bad) == "neurowatch_", bad
    assert frame_reader.is_snap_instance_name("a" * 40)


@pytest.mark.parametrize(
    ("snap_instance_name", "expected"),
    [
        (None, "/dev/shm/neurowatch_"),
        ("neurowatch", "/dev/shm/snap.neurowatch.neurowatch_"),
        ("Not/A/Snap", "/dev/shm/neurowatch_"),
    ],
)
def test_the_reader_opens_rings_named_for_its_environment(snap_instance_name, expected) -> None:
    env = {key: value for key, value in os.environ.items() if key != "SNAP_INSTANCE_NAME"}
    if snap_instance_name is not None:
        env["SNAP_INSTANCE_NAME"] = snap_instance_name
    env["PYTHONPATH"] = os.pathsep.join([str(ROOT / "ui"), env.get("PYTHONPATH", "")])
    script = "from neurowatch.ipc import frame_reader; print(frame_reader.SHM_PREFIX)"
    result = subprocess.run(
        [sys.executable, "-c", script],
        env=env,
        capture_output=True,
        text=True,
        check=True,
        timeout=60,
    )
    assert result.stdout.strip() == expected


def test_windows_section_names_ignore_snap_instance_name(monkeypatch) -> None:
    monkeypatch.setenv("SNAP_INSTANCE_NAME", "neurowatch")
    assert frame_reader.windows_mapping_name("cam-1") == "Local\\neurowatch_cam-1"
