"""Judging recorded files: playable (decodes end to end), duration, gaps."""

from __future__ import annotations

import json
import shutil
import subprocess
from pathlib import Path


def have(tool: str) -> bool:
    return shutil.which(tool) is not None


def probe(path: Path) -> dict:
    """``ffprobe`` facts: ``{"duration": s, "video": bool}``. Raises on an unreadable file."""
    out = subprocess.run(
        [
            "ffprobe",
            "-v",
            "error",
            "-print_format",
            "json",
            "-show_format",
            "-show_streams",
            str(path),
        ],
        capture_output=True,
        text=True,
        timeout=60,
    )
    if out.returncode != 0:
        raise ValueError(f"{path.name}: ffprobe failed: {out.stderr.strip()[:200]}")
    data = json.loads(out.stdout)
    video = [s for s in data.get("streams", []) if s.get("codec_type") == "video"]
    duration = float(data.get("format", {}).get("duration") or 0)
    return {
        "duration": duration,
        "video": bool(video),
        "codec": video[0].get("codec_name") if video else None,
    }


def decodes(path: Path) -> str | None:
    """None when every frame decodes; otherwise what ffmpeg complained about."""
    out = subprocess.run(
        ["ffmpeg", "-v", "error", "-i", str(path), "-f", "null", "-"],
        capture_output=True,
        text=True,
        timeout=120,
    )
    return (
        (out.stderr.strip()[:300] or f"exit {out.returncode}")
        if (out.returncode or out.stderr.strip())
        else None
    )


def playable(path: Path) -> str | None:
    """None if `path` is a non-empty video that probes and decodes; else the reason."""
    if not path.exists() or path.stat().st_size == 0:
        return "empty or missing"
    try:
        facts = probe(path)
    except ValueError as error:
        return str(error)
    if not facts["video"] or facts["duration"] <= 0:
        return f"no video or no duration ({facts})"
    return decodes(path)
