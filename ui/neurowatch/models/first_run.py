"""The first-run checklist: its steps, judged from what the recorder reports,
and whether it shows, kept in ``<state>/first-run.json``. No Qt here.

The steps are worked out from data the window already has: the camera list,
``recording.status_all`` (``recording`` only while video reaches a file), the
free space the status bar reads where recordings are saved, ``cloud.status``
and the plugins analysing cameras. The choice to show it is the desktop's
own, per user of this computer, beside ``updates.json`` and ``startup.json``;
it is not part of the recorder's configuration.
"""

from __future__ import annotations

import json
import logging
from collections.abc import Mapping, Sequence
from dataclasses import dataclass
from enum import StrEnum

from neurowatch.service.paths import state_dir

logger = logging.getLogger(__name__)

_FILE = "first-run.json"
_KEY = "checklist"

#: Free space under which the recording drive step is not done.
LOW_SPACE_BYTES = 10 * 1024**3
_GB = 1024**3


class Saved(StrEnum):
    """What was decided about the checklist on this computer."""

    #: Nothing yet: the next start decides.
    NEW = "new"
    #: A new setup: shown at each start until closed or done.
    ACTIVE = "active"
    #: Closed by the user.
    DISMISSED = "dismissed"
    #: Its required steps were all done.
    COMPLETED = "completed"


def load_saved() -> Saved:
    """The saved choice; a missing or unreadable file is ``NEW``."""
    try:
        raw = json.loads((state_dir() / _FILE).read_text(encoding="utf-8"))
    except (OSError, ValueError):
        return Saved.NEW
    value = raw.get(_KEY) if isinstance(raw, dict) else None
    if not isinstance(value, str):
        return Saved.NEW
    try:
        return Saved(value)
    except ValueError:
        return Saved.NEW


def save_saved(saved: Saved) -> None:
    """Keep the choice: written to a temporary file, then moved into place.
    A failure (including a state folder that cannot be made) is logged."""
    try:
        path = state_dir() / _FILE
        path.parent.mkdir(parents=True, exist_ok=True)
        temporary = path.with_suffix(".tmp")
        temporary.write_text(json.dumps({_KEY: saved.value}, indent=2), encoding="utf-8")
        temporary.replace(path)
    except OSError as error:
        logger.warning("Could not save the first-run checklist choice: %s", error)


def activate_for_new_setup(saved: Saved, camera_count: int) -> Saved:
    """A recorder without cameras, and no choice saved yet, is a new setup:
    the checklist is on. Anything else keeps what was saved."""
    if saved is Saved.NEW and camera_count == 0:
        return Saved.ACTIVE
    return saved


@dataclass(frozen=True)
class Inputs:
    """What the steps are judged from."""

    camera_count: int
    #: ``recording.status_all``: camera id → ``recording``, ``starting``,
    #: ``failed`` or ``idle``.
    recording_states: Mapping[str, str]
    #: Free bytes where recordings are saved (the status bar's reading of
    #: the current recording folder); None while there is no reading.
    free_bytes: int | None
    #: ``cloud.status`` says linked; None while it has not been read.
    cloud_linked: bool | None
    #: Cameras that a plugin analyses.
    plugin_cameras: int


@dataclass(frozen=True)
class Step:
    """One row of the checklist."""

    key: str
    title: str
    #: Where it stands now, in a few words.
    detail: str
    done: bool
    required: bool
    #: What its button says.
    button: str
    #: Something is wrong (recording failed, little free space): the line
    #: is shown as a warning.
    problem: bool = False


def _cameras(count: int) -> str:
    return f"{count} camera" if count == 1 else f"{count} cameras"


def _camera_step(inputs: Inputs) -> Step:
    count = inputs.camera_count
    return Step(
        key="camera",
        title="Add a camera",
        detail=(
            f"{_cameras(count)} added"
            if count
            else "Find cameras on your network, or enter an address."
        ),
        done=count > 0,
        required=True,
        button="Add Camera…",
    )


def _recording_step(inputs: Inputs) -> Step:
    states = list(inputs.recording_states.values())
    recording = states.count("recording")
    failed = False
    if recording:
        detail = f"Recording {_cameras(recording)}"
    elif not inputs.camera_count:
        detail = "Add a camera first."
    elif "starting" in states:
        detail = "Starting: waiting for video to reach the disk."
    elif "failed" in states:
        failed = True
        detail = "Recording failed: no video is reaching the disk."
    else:
        detail = "Not recording now."
    return Step(
        key="recording",
        title="Record video",
        detail=detail,
        done=recording > 0,
        required=True,
        button="Recording Settings…",
        problem=failed,
    )


def _storage_step(inputs: Inputs) -> Step:
    free = inputs.free_bytes
    if free is None:
        detail = "Free space not known yet."
    elif free >= LOW_SPACE_BYTES:
        detail = f"{free / _GB:.0f} GB free"
    else:
        # Rounded down: never "Only 10 GB" under a 10 GB limit.
        detail = f"Only {free // _GB} GB free. Choose a larger drive."
    return Step(
        key="storage",
        title="Recording drive",
        detail=detail,
        done=free is not None and free >= LOW_SPACE_BYTES,
        required=True,
        button="Storage Settings…",
        problem=free is not None and free < LOW_SPACE_BYTES,
    )


def _cloud_step(inputs: Inputs) -> Step:
    linked = inputs.cloud_linked is True
    return Step(
        key="cloud",
        title="Watch in a browser",
        detail=(
            "Linked to NeuroWatch Cloud."
            if linked
            else "Link NeuroWatch Cloud to watch live video and recordings in a browser."
        ),
        done=linked,
        required=False,
        button="Cloud Settings…",
    )


def _plugin_step(inputs: Inputs) -> Step:
    count = inputs.plugin_cameras
    return Step(
        key="plugin",
        title="Add a plugin",
        detail=(
            f"Analysing {_cameras(count)}"
            if count
            else "Install Motion or object detection with one click."
        ),
        done=count > 0,
        required=False,
        button="Open Plugins",
    )


def steps(inputs: Inputs) -> tuple[Step, ...]:
    """The checklist's rows, required ones first."""
    return (
        _camera_step(inputs),
        _recording_step(inputs),
        _storage_step(inputs),
        _cloud_step(inputs),
        _plugin_step(inputs),
    )


def required_done(rows: Sequence[Step]) -> bool:
    """Every required step is done."""
    return all(step.done for step in rows if step.required)


def progress_text(rows: Sequence[Step]) -> str:
    """``"1 of 3 done"``, counting the required steps."""
    required = [step for step in rows if step.required]
    done = sum(1 for step in required if step.done)
    return f"{done} of {len(required)} done"
