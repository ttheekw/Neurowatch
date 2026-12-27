"""How each camera is doing, in words for everyone (no Qt).

The recorder's stream health check (:mod:`neurowatch.models.stream_health`)
speaks of keyframes, frame rates and bitrates. This module says the same as
what it means for the person watching and what to do about it; the
measurements stay behind each camera's Details. The words are the web
portal's too (``tests/fixtures/stream-health-words.json`` holds both to the
same ones), so change both together.
"""

from __future__ import annotations

import re
from collections import Counter
from collections.abc import Iterable, Mapping
from dataclasses import dataclass

from neurowatch.models.stream_health import CameraStreamHealth, HealthFinding


@dataclass(frozen=True)
class Problem:
    title: str
    means: str
    fix: str


#: By finding code, or ``code:severity`` where one code means two things.
#: ``{gap}``: how often the camera sends a complete picture.
FINDING_WORDS: dict[str, Problem] = {
    "long_keyframe_interval": Problem(
        "Full pictures come too rarely",
        "This camera sends a complete picture only {gap}. After a lost connection the picture "
        "can take that long to come back, and a saved clip can start that much early.",
        "In the camera's own settings, set the I-frame interval (also called GOP) to 2 seconds: "
        "50 if the camera runs at 25 frames per second. If it cannot be changed, turn off H.265+ "
        "or Smart Codec. Recordings will take some more space.",
    ),
    "grid_decoding_main_stream": Problem(
        "The video wall works harder than it needs to",
        "It shows this camera's full-size video in a small tile.",
        "In the NeuroWatch app, right-click the camera's tile, open Stream and choose Sub.",
    ),
    "unstable_fps": Problem(
        "The video may look uneven",
        "The number of pictures per second keeps changing.",
        "In the camera's own settings, choose a fixed frame rate and turn off smart or automatic "
        "frame rate. Check its cable or Wi-Fi too.",
    ),
    "bitrate_swings": Problem(
        "Storage use is hard to predict",
        "This camera sometimes sends far more video than usual.",
        "In the camera's own settings, set a maximum bitrate.",
    ),
    "timestamp_jumps": Problem(
        "The camera's clock jumps",
        "The times inside its video keep changing, so recordings can skip or stutter.",
        "In the camera's own settings, turn on automatic time (NTP) and update its firmware. If "
        "NeuroWatch connects to it over UDP, change that to TCP.",
    ),
    "frequent_reconnects": Problem(
        "The connection keeps dropping",
        "Each drop can leave a gap in live view and in recordings.",
        "Check the camera's cable, power and Wi-Fi signal. On a weak or busy network, lower its "
        "bitrate.",
    ),
    "queue_drops:warning": Problem(
        "Some video was not recorded",
        "Saving could not keep up, so parts of the recording are missing.",
        "Check that the recording drive is fast enough and has free space.",
    ),
    "queue_drops:advisory": Problem(
        "A viewer fell behind",
        "A screen, plugin, backup or restream could not keep up and skipped some video. "
        "Recordings are not affected.",
        "Use the smaller stream (Sub) for viewing, or check the network's speed.",
    ),
    "audio_codec_notice": Problem(
        "Recordings have no sound",
        "This camera's sound is in a format that cannot be saved.",
        "In the camera's own settings, set the audio to AAC or G.711.",
    ),
}

#: The levels, the ones to look at first first.
DOWN, LOOK, BETTER, CHECKING, OK = LEVELS = ("down", "look", "better", "checking", "ok")
#: The levels that ask for something.
ATTENTION = (DOWN, LOOK, BETTER)
_BY_STATUS = {"warning": LOOK, "advisory": BETTER, "unknown": CHECKING, "healthy": OK}

_UNREACHABLE = Problem(
    "The recorder cannot reach this camera",
    "Nothing is recorded from it until it is back.",
    "Check that the camera has power, and its cable or Wi-Fi.",
)
#: Camera states (``cameras[].state``) that say more than the health check.
_STATES: dict[str, tuple[str, str, Problem | None]] = {
    "connecting": (CHECKING, "Connecting…", None),
    "reconnecting": (DOWN, "Reconnecting…", _UNREACHABLE),
    "offline": (DOWN, "Not connected", _UNREACHABLE),
    "error": (DOWN, "Not connected", _UNREACHABLE),
    "unauthorized": (
        DOWN,
        "Wrong password",
        Problem(
            "The camera refuses the saved user name or password",
            "Nothing is recorded from it until that is corrected.",
            "Open the camera's settings in NeuroWatch and enter them again.",
        ),
    ),
    "certificate_changed": (
        DOWN,
        "Not connected",
        Problem(
            "The camera's security certificate changed",
            "NeuroWatch stays away from it until you have checked that it is still your camera.",
            "Review the new certificate in the camera's settings.",
        ),
    ),
    "teardown_failed": (
        DOWN,
        "Needs a restart",
        Problem(
            "NeuroWatch could not finish a change to this camera",
            "It may not be recording.",
            "Restart NeuroWatch.",
        ),
    ),
}


@dataclass(frozen=True)
class CameraVerdict:
    level: str
    label: str
    problems: tuple[Problem, ...] = ()


def _gap(finding: HealthFinding, check: CameraStreamHealth) -> str:
    for stream in check.streams:
        if stream.stream == finding.stream and stream.keyframe_interval_s is not None:
            return f"every {max(1, round(stream.keyframe_interval_s.average))} seconds"
    return "now and then"


def plain_problem(finding: HealthFinding, check: CameraStreamHealth) -> Problem:
    """``finding`` in plain words; the recorder's own ones for a finding this
    version does not know."""
    words = FINDING_WORDS.get(f"{finding.code}:{finding.severity}") or FINDING_WORDS.get(
        finding.code
    )
    if words is None:
        return Problem(finding.summary, "", finding.advice)
    return Problem(words.title, words.means.replace("{gap}", _gap(finding, check)), words.fix)


def camera_verdict(state: object, check: CameraStreamHealth | None) -> CameraVerdict:
    """How a camera is doing: not being connected outweighs what was measured
    before; two streams with the same problem say it once."""
    known = _STATES.get(state) if isinstance(state, str) else None
    if known is not None:
        level, label, problem = known
        return CameraVerdict(level, label, (problem,) if problem else ())
    if check is None:  # an older recorder, or not measured
        if state in ("streaming", "recording_ready"):
            return CameraVerdict(OK, "Connected")
        return CameraVerdict(CHECKING, "No information yet")
    problems: dict[str, Problem] = {}
    for finding in check.findings:
        if finding.severity in ("advisory", "warning"):
            problem = plain_problem(finding, check)
            problems.setdefault(problem.title, problem)
    return CameraVerdict(_BY_STATUS[check.status], check.label, tuple(problems.values()))


# -- a list of many cameras -----------------------------------------------------


def natural_key(name: str) -> list[tuple[int, int, str]]:
    """Sorts "Camera 2" before "Camera 10"."""
    return [
        (0, int(part), "") if part.isdecimal() else (1, 0, part)
        for part in re.split(r"(\d+)", name.casefold())
        if part
    ]


#: Filter → its label. ``tips``: cameras with optional suggestions.
FILTERS = {
    "all": "All",
    "attention": "Needs attention",
    "down": "Not connected",
    "ok": "Working well",
    "tips": "Could save space",
}


def matches(chosen: str, level: str, tips: int) -> bool:
    if chosen == "attention":
        return level in ATTENTION
    if chosen == "tips":
        return tips > 0
    return chosen == "all" or chosen == level


def ordered(
    verdicts: Mapping[str, CameraVerdict],
    names: Mapping[str, str],
    tips: Mapping[str, int],
    chosen: str = "all",
    search: str = "",
) -> list[str]:
    """The cameras that match, the ones to look at first first, then by name."""
    words = search.casefold().split()

    def name(camera_id: str) -> str:
        return names.get(camera_id) or camera_id

    found = [
        camera_id
        for camera_id, verdict in verdicts.items()
        if matches(chosen, verdict.level, tips.get(camera_id, 0))
        and all(word in name(camera_id).casefold() for word in words)
    ]
    return sorted(found, key=lambda c: (LEVELS.index(verdicts[c].level), natural_key(name(c)), c))


def _cameras(count: int) -> str:
    return f"{count} camera{'' if count == 1 else 's'}"


def overview(levels: Iterable[str]) -> tuple[str, str, str]:
    """(tone, headline, the counts) of all cameras together. The tone is one
    of ``theme.STATUS_TONES``."""
    counts = Counter(levels)
    total = sum(counts.values())
    if not total:
        return "muted", "No cameras yet", ""
    parts = [
        (counts[DOWN], "not connected"),
        (counts[LOOK], "to look at"),
        (counts[BETTER], "could be better"),
        (counts[CHECKING], "being checked"),
        (counts[OK], "working well"),
    ]
    line = " · ".join(f"{count} {what}" for count, what in parts if count)
    urgent = counts[DOWN] + counts[LOOK]
    if urgent:
        verb = "needs" if urgent == 1 else "need"
        headline = (
            "Your camera needs a look"
            if total == 1
            else f"{urgent} of {total} cameras {verb} a look"
        )
        return ("error" if counts[DOWN] else "warning"), headline, line if total > 1 else ""
    if counts[OK] + counts[BETTER] == 0:
        return "info", f"Checking {_cameras(total)}…", ""
    headline = "Your camera is working" if total == 1 else f"All {total} cameras are working"
    if counts[CHECKING]:
        headline = f"{counts[OK] + counts[BETTER]} of {total} cameras are working"
    return "success", headline, line if total > 1 else ""


_COMPUTER = {
    "cpu": "This computer's processor is very busy. Show fewer cameras at once, or use their "
    "smaller streams (Sub).",
    "gpu": "This computer's graphics card is very busy. Show fewer cameras at once, or use their "
    "smaller streams (Sub).",
    "ram": "This computer is running low on memory. Close other programs, or add memory.",
    "ipc": "The app and the recorder are slow to answer each other. If it stays like this, "
    "restart NeuroWatch.",
    "decode_render": "Live pictures arrive late. Show fewer cameras at once, or use their smaller "
    "streams (Sub).",
}


def computer_line(bottleneck: object, process: object) -> tuple[str, str]:
    """(tone, sentence): whether this computer keeps up with the work."""
    found = bottleneck if isinstance(bottleneck, dict) else {}
    kind, severity = str(found.get("kind", "none")).lower(), str(found.get("severity", "ok"))
    values = process if isinstance(process, dict) else {}
    parts = []
    for key, what in (("system_cpu_percent", "processor"), ("system_memory_percent", "memory")):
        value = values.get(key)
        if isinstance(value, (int, float)) and not isinstance(value, bool):
            parts.append(f"{what} {value:.0f}% used")
    usage = f" ({', '.join(parts)})" if parts else ""
    if kind == "none" or severity.lower() == "ok":
        return "success", f"This computer keeps up with the work{usage}."
    tone = "error" if severity.lower() == "critical" else "warning"
    text = _COMPUTER.get(kind, "This computer is struggling to keep up. See Technical Details.")
    return tone, f"{text}{usage}"
