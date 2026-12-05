"""Write the README's test and coverage badges (shields.io endpoint JSON).

The CI run on ``main`` writes them after its test jobs and publishes them on the
``badges`` branch; the README shows them through ``img.shields.io/endpoint``:

    python3 scripts/ci_badges.py --out badges \\
        --rust results/rust/counts-rust.json --rust-result success \\
        --ui results/python/counts-python.json --ui-result success \\
        --coverage results/rust/coverage-summary.txt

``rust.json`` and ``ui.json`` show passed out of the tests that ran (skipped
tests did not run): green only when the job succeeded and nothing failed, red
otherwise, grey when its results are missing. ``coverage.json`` is the Rust code's
line coverage from ``cargo llvm-cov report --summary-only``.
"""

from __future__ import annotations

import argparse
import json
import re
from dataclasses import dataclass
from pathlib import Path

# The coverage gate in ci.yml: below it the badge is not green.
COVERAGE_GATE = 85.0
_TOTAL = re.compile(r"^TOTAL\s+(.+)$", re.MULTILINE)
_PERCENT = re.compile(r"(\d+(?:\.\d+)?)%")


@dataclass
class Counts:
    passed: int = 0
    failed: int = 0
    skipped: int = 0


def read_counts(path: Path | None) -> Counts | None:
    """``ci_test_summary.py --json`` output, or None when there is none."""
    if path is None or not path.is_file():
        return None
    data = json.loads(path.read_text())
    return Counts(
        int(data.get("passed", 0)), int(data.get("failed", 0)), int(data.get("skipped", 0))
    )


def line_coverage(summary: str) -> float | None:
    """Line coverage from ``cargo llvm-cov report --summary-only``: the TOTAL row's
    third percentage (regions, functions, lines)."""
    match = _TOTAL.search(summary)
    if match is None:
        return None
    percents = _PERCENT.findall(match.group(1))
    return float(percents[2]) if len(percents) >= 3 else None


def badge(label: str, message: str, color: str) -> dict[str, object]:
    return {"schemaVersion": 1, "label": label, "message": message, "color": color}


def tests_badge(label: str, counts: Counts | None, result: str) -> dict[str, object]:
    if counts is None:
        return badge(label, "unknown", "lightgrey")
    message = f"{counts.passed:,}/{counts.passed + counts.failed:,} passed"
    if counts.failed:
        return badge(label, message, "red")
    if result != "success":  # a build error fails the job before any test fails
        return badge(label, f"{message}, job failing", "red")
    return badge(label, message, "brightgreen")


def coverage_badge(percent: float | None) -> dict[str, object]:
    if percent is None:
        return badge("coverage", "unknown", "lightgrey")
    color = "brightgreen" if percent >= COVERAGE_GATE else "yellow" if percent >= 75 else "red"
    return badge("coverage", f"{percent:.1f}%", color)


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--out", type=Path, required=True, help="folder for the badge files")
    parser.add_argument("--rust", type=Path, help="the Rust job's ci_test_summary.py --json")
    parser.add_argument("--rust-result", default="", help="the Rust job's result")
    parser.add_argument("--ui", type=Path, help="the Python job's ci_test_summary.py --json")
    parser.add_argument("--ui-result", default="", help="the Python job's result")
    parser.add_argument("--coverage", type=Path, help="cargo llvm-cov report --summary-only output")
    args = parser.parse_args(argv)
    summary = args.coverage.read_text() if args.coverage and args.coverage.is_file() else ""
    args.out.mkdir(parents=True, exist_ok=True)
    for name, data in (
        ("rust.json", tests_badge("Rust", read_counts(args.rust), args.rust_result)),
        ("ui.json", tests_badge("UI", read_counts(args.ui), args.ui_result)),
        ("coverage.json", coverage_badge(line_coverage(summary))),
    ):
        (args.out / name).write_text(json.dumps(data) + "\n")
        print(f"{name}: {data['message']} ({data['color']})")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
