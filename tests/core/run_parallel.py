"""Run the core scenarios side by side, one pytest process per file (what CI does).

    uv run python tests/core/run_parallel.py [--reports DIR] [--only R1,R5] [-- extra pytest args]

Each scenario takes minutes of real time and owns its sandbox, cameras and ports, so up to
--jobs (4) run together: the suite takes about as long as the slowest (R5) plus a
little. ``uv run pytest tests/core`` runs them one after another instead. Exit status
is non-zero if any failed.
"""

from __future__ import annotations

import argparse
import os
import subprocess
import sys
import time
from pathlib import Path

HERE = Path(__file__).resolve().parent
# Scenarios at once: each runs a recorder, its mock cameras and (R5) a fake cloud; more than this
# makes a small CI machine slow enough to disturb the seconds the scenarios measure.
JOBS = 4
EXPECTED_MINUTES = {
    "R11": 7.5,
    "R5": 6.6,
    "R4": 6.2,
    "R10": 5.0,
    "R9": 3.7,
    "R1": 3.5,
    "R8": 3.1,
    "R12": 2.6,
    "R13": 2.8,
    "R6": 2.2,
    "R2": 1.8,
    "R3": 1.1,
}
SCENARIOS = {
    "R1": "test_r1_recording.py",
    "R2": "test_r2_camera_dropout.py",
    "R3": "test_r3_backend_killed.py",
    "R4": "test_r4_storage.py",
    "R5": "test_r5_cloud_misbehaves.py",
    "R6": "test_r6_plugin.py",
    "R7": "test_r7_upgrade.py",
    "R8": "test_r8_clock.py",
    "R9": "test_r9_keyframes_stop.py",
    "R10": "test_r10_drive_not_writable.py",
    "R11": "test_r11_recording_drives.py",
    "R12": "test_r12_wall_walk.py",
    "R13": "test_r13_disk_space.py",
    "fake cloud": "test_fakecloud.py",
}


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--reports", type=Path, default=Path("reports/core"))
    parser.add_argument("--only", default="", help="comma-separated, e.g. R1,R5")
    parser.add_argument(
        "--jobs", type=int, default=JOBS, help="scenarios at once (default %(default)s)"
    )
    options, extra = parser.parse_known_args()
    extra = [a for a in extra if a != "--"]
    wanted = [n.strip() for n in options.only.split(",") if n.strip()] or list(SCENARIOS)
    # The longest first, so the shortest fill the gaps behind them.
    chosen = sorted(wanted, key=lambda name: -EXPECTED_MINUTES.get(name, 1))
    options.reports.mkdir(parents=True, exist_ok=True)
    started = time.monotonic()
    running: dict[str, tuple[subprocess.Popen[bytes], float, Path]] = {}
    results: dict[str, tuple[int, float]] = {}
    queue = list(chosen)
    while queue or running:
        while queue and len(running) < options.jobs:
            name = queue.pop(0)
            stem = SCENARIOS[name].removesuffix(".py")
            log = options.reports / f"{stem}.log"
            junit = options.reports / f"{stem}.xml"
            process = subprocess.Popen(
                [
                    sys.executable,
                    "-m",
                    "pytest",
                    str(HERE / SCENARIOS[name]),
                    "-q",
                    "-p",
                    "no:cacheprovider",
                    f"--junitxml={junit}",
                    "-o",
                    "junit_family=xunit1",
                    "--tb=short",
                    *extra,
                ],
                stdout=log.open("wb"),
                stderr=subprocess.STDOUT,
                env=dict(os.environ),
            )
            running[name] = (process, time.monotonic(), log)
        for name, (process, begun, _log) in list(running.items()):
            code = process.poll()
            if code is not None:
                results[name] = (code, time.monotonic() - begun)
                del running[name]
        time.sleep(1)
    lines = ["| Scenario | Result | Time |", "|---|---|---|"]
    for name in chosen:
        code, took = results[name]
        lines.append(f"| {name} | {'passed' if code == 0 else 'FAILED'} | {took / 60:.1f} min |")
    lines.append(f"\nAll together: {(time.monotonic() - started) / 60:.1f} min")
    table = "\n".join(lines)
    print(table)
    summary = os.environ.get("GITHUB_STEP_SUMMARY")
    if summary:
        with open(summary, "a") as handle:
            handle.write(f"## Core guarantees\n\n{table}\n")
    for name in chosen:
        if results[name][0] != 0:
            log = options.reports / f"{SCENARIOS[name].removesuffix('.py')}.log"
            print(f"\n===== {name}: last lines of {log} =====")
            print("\n".join(log.read_text(errors="replace").splitlines()[-60:]))
    return 0 if all(code == 0 for code, _ in results.values()) else 1


if __name__ == "__main__":
    sys.exit(main())
