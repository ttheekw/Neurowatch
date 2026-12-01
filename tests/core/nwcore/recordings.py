"""What the core tests ask of a recorder's footage."""

from __future__ import annotations

import time
from pathlib import Path
from typing import Any

from . import media
from .sandbox import Sandbox

MIN_USEFUL_BYTES = 1024


def camera_files(sandbox: Sandbox, camera_id: str, root: Path | None = None) -> list[Path]:
    return sorted((root or sandbox.rec / camera_id).rglob("*.mkv"))


def newest_age(files: list[Path]) -> float:
    return min((time.time() - f.stat().st_mtime for f in files), default=float("inf"))


def gaps_ms(rows: list[dict[str, Any]]) -> list[int]:
    """The time between each finished segment's end and the next one's start."""
    done = sorted((r for r in rows if r.get("end_ts") is not None), key=lambda r: r["start_ts"])
    return [done[i + 1]["start_ts"] - done[i]["end_ts"] for i in range(len(done) - 1)]


def not_playable(files: list[Path]) -> dict[str, str]:
    """Every file that is empty, unreadable or does not decode end to end."""
    problems = {}
    for path in files:
        reason = media.playable(path)
        if reason:
            problems[str(path)] = reason
    return problems


def unindexed(sandbox: Sandbox, camera_id: str, files: list[Path]) -> list[str]:
    known = {row["path"] for row in sandbox.indexed(camera_id)}
    return [str(f) for f in files if str(f) not in known]


def recording(sandbox: Sandbox, camera_ids: list[str]) -> bool:
    states = sandbox.recording_states()
    return all(states.get(c) == "recording" for c in camera_ids)


def segment_count(sandbox: Sandbox, camera_id: str) -> int:
    return len(camera_files(sandbox, camera_id))


def grown_since(sandbox: Sandbox, camera_id: str, count: int) -> bool:
    """A new segment file (or growth of the newest) appeared since `count` files."""
    return segment_count(sandbox, camera_id) > count
