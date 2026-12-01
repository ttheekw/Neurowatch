#!/usr/bin/env python3
"""Refuse to release a commit whose CI did not pass.

    scripts/release_ci_gate.py --repo owner/name --sha COMMIT [--workflow ci.yml]

The release workflow runs this before it builds anything. It reads the CI
workflow's runs for that exact commit (`gh run list --commit`, the job's
`GITHUB_TOKEN` with `actions: read`) and:

- passes when the newest run finished successfully;
- waits while the newest run is queued or running (a tag is usually pushed
  with its commit, so CI is still running), up to ``--wait-minutes``;
- fails when the newest run failed, was cancelled or timed out, or when no
  run exists for the commit after ``--no-run-minutes`` (CI runs on pushes to
  main and develop: a tag on a commit pushed nowhere else has none).

A CI run that failed and was re-run successfully counts as passed: GitHub
reports a run's latest attempt.
"""

from __future__ import annotations

import argparse
import json
import subprocess
import sys
import time
from collections.abc import Callable
from typing import Any

PASS, WAIT, FAIL = "pass", "wait", "fail"
FIELDS = "databaseId,status,conclusion,createdAt,event,headSha,url"


def judge(runs: list[dict[str, Any]], sha: str) -> tuple[str, str]:
    """(PASS | WAIT | FAIL, why) for the CI runs `gh run list` gave for `sha`.

    Only the newest run of the commit counts: a newer run (CI started again by
    hand) replaces what an older one said.
    """
    mine = [run for run in runs if not run.get("headSha") or run.get("headSha") == sha]
    if not mine:
        return WAIT, f"no CI run for {sha[:12]} yet"
    newest = max(
        mine, key=lambda run: (str(run.get("createdAt", "")), int(run.get("databaseId") or 0))
    )
    where = newest.get("url") or f"run {newest.get('databaseId')}"
    if newest.get("status") != "completed":
        return WAIT, f"CI is {newest.get('status') or 'not finished'} for {sha[:12]} ({where})"
    if newest.get("conclusion") == "success":
        return PASS, f"CI passed for {sha[:12]} ({where})"
    return FAIL, (
        f"CI {newest.get('conclusion') or 'did not pass'} for {sha[:12]} ({where}). "
        "Fix it and tag a new commit, or re-run the failed CI jobs and then this release."
    )


def gh_runs(repo: str, workflow: str, sha: str) -> list[dict[str, Any]]:
    out = subprocess.run(
        [
            "gh",
            "run",
            "list",
            "--repo",
            repo,
            "--workflow",
            workflow,
            "--commit",
            sha,
            "--limit",
            "20",
            "--json",
            FIELDS,
        ],
        capture_output=True,
        text=True,
        check=True,
    ).stdout
    runs = json.loads(out or "[]")
    return runs if isinstance(runs, list) else []


def gate(
    sha: str,
    runs: Callable[[], list[dict[str, Any]]],
    *,
    wait_s: float,
    no_run_s: float,
    poll_s: float,
    sleep: Callable[[float], None] = time.sleep,
    clock: Callable[[], float] = time.monotonic,
    say: Callable[[str], None] = print,
) -> bool:
    started = clock()
    last = ""
    while True:
        try:
            verdict, why = judge(runs(), sha)
        except (subprocess.CalledProcessError, ValueError) as error:
            # A failed listing is not a failed CI: try again until the deadline.
            verdict, why = WAIT, f"could not list CI runs: {error}"
        if why != last:
            say(why)
            last = why
        if verdict == PASS:
            return True
        if verdict == FAIL:
            return False
        waited = clock() - started
        if why.startswith("no CI run") and waited >= no_run_s:
            say(
                f"No CI run exists for {sha[:12]}: CI runs on pushes to main and develop. "
                "Push the commit there (or start CI on it by hand), then run this release again."
            )
            return False
        if waited >= wait_s:
            say(
                f"CI did not finish for {sha[:12]} within {wait_s / 60:.0f} minutes: "
                "run this release again once it has passed."
            )
            return False
        sleep(poll_s)


def main(argv: list[str]) -> int:
    parser = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    parser.add_argument("--repo", required=True)
    parser.add_argument("--sha", required=True)
    parser.add_argument("--workflow", default="ci.yml")
    parser.add_argument("--wait-minutes", type=float, default=100)
    parser.add_argument("--no-run-minutes", type=float, default=10)
    parser.add_argument("--poll-seconds", type=float, default=60)
    args = parser.parse_args(argv)
    passed = gate(
        args.sha,
        lambda: gh_runs(args.repo, args.workflow, args.sha),
        wait_s=args.wait_minutes * 60,
        no_run_s=args.no_run_minutes * 60,
        poll_s=args.poll_seconds,
    )
    if not passed:
        print(f"::error::Not releasing {args.sha[:12]}: its CI ({args.workflow}) has not passed")
        return 1
    return 0


if __name__ == "__main__":
    raise SystemExit(main(sys.argv[1:]))
