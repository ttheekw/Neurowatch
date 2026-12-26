"""Evidence packs, as the desktop UI sees them: request parameters, job status
and the words shown for them. No Qt.

The backend makes the pack (``export.pack_start`` / ``export.pack_status`` /
``export.pack_cancel``, ``crates/nw-backend/src/export/pack``): one folder or
``.zip`` with a clip per camera, a contact sheet, a summary and one signed
manifest. See ``PackJob`` for what a job reports.
"""

from __future__ import annotations

import os
import re
from collections.abc import Iterable, Sequence
from dataclasses import dataclass, field
from typing import Any

from neurowatch.models.clip_export import (
    CANCELLED,
    DONE,
    FAILED,
    MAX_CLIP_MS,
    POLL_INTERVAL_MS,
    RUNNING,
    format_size,
    grouped_fingerprint,
)
from neurowatch.utils import recorder_time

__all__ = [
    "CANCELLED",
    "DONE",
    "FAILED",
    "POLL_INTERVAL_MS",
    "RUNNING",
]

#: Most cameras in one pack.
MAX_CAMERAS = 16
MAX_TITLE_CHARS = 200
MAX_NOTES_CHARS = 4000

FOLDER = "folder"
ZIP = "zip"
#: Every clip H.264 ("Play anywhere"), or each camera's video as recorded.
H264 = "h264"
ORIGINAL = "original"

#: What each step of a running pack is called.
STEP_TEXT = {
    "preparing": "Preparing",
    "exporting": "Exporting",
    "stills": "Making the contact sheet",
    "summary": "Writing the summary",
    "signing": "Signing",
    "archiving": "Writing the .zip",
    "finished": "Finishing",
}


@dataclass(frozen=True)
class PackCamera:
    """One camera of a pack job."""

    id: str
    name: str
    #: ``pending``, ``running``, ``done``, ``no_recordings``, ``skipped`` or
    #: ``failed``.
    state: str
    note: str = ""


@dataclass(frozen=True)
class PackJob:
    """One ``export.pack_status`` answer."""

    job_id: str
    state: str
    progress: float
    step: str = ""
    step_camera_id: str = ""
    path: str = ""
    format: str = FOLDER
    camera_ids: tuple[str, ...] = ()
    cameras: tuple[PackCamera, ...] = ()
    file_count: int | None = None
    size_bytes: int | None = None
    #: Done: ``signed``, ``unsigned`` or ``""`` (the service did not say).
    signature_state: str = ""
    manifest_path: str = ""
    fingerprint: str = ""
    signature_reason: str = ""
    warnings: tuple[str, ...] = ()
    error: str = ""
    watermarked: bool = False

    @classmethod
    def from_json(cls, value: dict[str, Any]) -> PackJob:
        def optional_int(key: str) -> int | None:
            raw = value.get(key)
            return int(raw) if isinstance(raw, int | float) and not isinstance(raw, bool) else None

        def texts(key: str) -> tuple[str, ...]:
            raw = value.get(key)
            return tuple(str(item) for item in raw) if isinstance(raw, list) else ()

        signature = value.get("signature")
        signature = signature if isinstance(signature, dict) else {}
        cameras = []
        for raw in value.get("cameras") or []:
            if isinstance(raw, dict):
                cameras.append(
                    PackCamera(
                        id=str(raw.get("id", "")),
                        name=str(raw.get("name", "") or raw.get("id", "")),
                        state=str(raw.get("state", "") or ""),
                        note=str(raw.get("note", "") or ""),
                    )
                )
        progress = value.get("progress", 0.0)
        progress = float(progress) if isinstance(progress, int | float) else 0.0
        return cls(
            job_id=str(value.get("job_id", "")),
            state=str(value.get("state", RUNNING)),
            progress=max(0.0, min(1.0, progress)),
            step=str(value.get("step", "") or ""),
            step_camera_id=str(value.get("step_camera_id", "") or ""),
            path=str(value.get("path", "") or ""),
            format=str(value.get("format", FOLDER) or FOLDER),
            camera_ids=texts("camera_ids"),
            cameras=tuple(cameras),
            file_count=optional_int("file_count"),
            size_bytes=optional_int("size_bytes"),
            signature_state=str(signature.get("state", "") or ""),
            manifest_path=str(signature.get("manifest_path", "") or ""),
            fingerprint=str(signature.get("fingerprint", "") or ""),
            signature_reason=str(signature.get("reason", "") or ""),
            warnings=texts("warnings"),
            error=str(value.get("error", "") or ""),
            watermarked=value.get("watermarked") is True,
        )

    @property
    def finished(self) -> bool:
        return self.state != RUNNING


@dataclass(frozen=True)
class PackChoice:
    """A camera the pack window offers (``export.pack_cameras``)."""

    id: str
    name: str
    has_recordings: bool
    watermarked: bool = False
    onvif: bool = False


def choices_from(result: object) -> list[PackChoice]:
    """The cameras of an ``export.pack_cameras`` answer (anything else: none)."""
    cameras = result.get("cameras") if isinstance(result, dict) else None
    choices = []
    for raw in cameras if isinstance(cameras, list) else []:
        if isinstance(raw, dict) and isinstance(raw.get("id"), str):
            choices.append(
                PackChoice(
                    id=raw["id"],
                    name=str(raw.get("name", "") or raw["id"]),
                    has_recordings=raw.get("has_recordings") is True,
                    watermarked=raw.get("watermarked") is True,
                    onvif=raw.get("onvif") is True,
                )
            )
    return choices


@dataclass(frozen=True)
class Prefill:
    """What the pack window starts with, from an event, review item or bookmark."""

    camera_ids: tuple[str, ...]
    start_ms: int
    end_ms: int
    title: str = ""
    source_kind: str = "custom"
    event_ids: tuple[int, ...] = field(default_factory=tuple)


def prefill(
    event: Any, *, now_ms: int, pre_sec: int, post_sec: int, title: str = ""
) -> Prefill | None:
    """The pack an event suggests: its camera, its padded range (as **Export
    Clip…** pads it) and what it was. ``None`` when it has no camera or no
    footage yet. ``event`` is an ``Event``, a ``ReviewItem`` or a bookmark."""
    from neurowatch.models.event_clips import requested_range

    camera_id = getattr(event, "camera_id", None)
    if not camera_id:
        return None
    padded = requested_range(event, now_ms=now_ms, pre_sec=pre_sec, post_sec=post_sec)
    if padded is None:
        return None
    start, end = padded
    member_ids = getattr(event, "member_ids", None)
    kind = getattr(event, "kind", "")
    if isinstance(member_ids, tuple) and member_ids:
        source, ids = "review_item", tuple(int(i) for i in member_ids)
    elif kind == "bookmark":
        source, ids = "bookmark", (int(event.id),)
        title = title or str(getattr(event, "detail", "") or "")
    else:
        source, ids = "event", (int(event.id),)
    return Prefill(
        camera_ids=(camera_id,),
        start_ms=int(start),
        end_ms=int(end),
        title=title.strip()[:MAX_TITLE_CHARS],
        source_kind=source,
        event_ids=ids,
    )


def check_request(
    camera_ids: Sequence[str], start_ms: int, end_ms: int, title: str, notes: str
) -> str | None:
    """Why this pack cannot be made, or ``None``."""
    if not camera_ids:
        return "Choose at least one camera."
    if len(camera_ids) > MAX_CAMERAS:
        return f"Choose at most {MAX_CAMERAS} cameras for one evidence pack."
    if end_ms <= start_ms:
        return "The end must be later than the start."
    if end_ms - start_ms > MAX_CLIP_MS:
        return "An evidence pack can cover at most 24 hours."
    if len(title) > MAX_TITLE_CHARS:
        return f"The title can be at most {MAX_TITLE_CHARS} characters."
    if len(notes) > MAX_NOTES_CHARS:
        return f"The notes can be at most {MAX_NOTES_CHARS} characters."
    return None


def start_params(
    camera_ids: Iterable[str],
    start_ms: int,
    end_ms: int,
    *,
    title: str = "",
    notes: str = "",
    format: str = FOLDER,
    compatibility: str = ORIGINAL,
    burn_timestamp: bool = False,
    source_kind: str = "custom",
    event_ids: Iterable[int] = (),
    path: str = "",
) -> dict[str, Any]:
    """``export.pack_start`` parameters. No ``path``: NeuroWatch's exports folder."""
    params: dict[str, Any] = {
        "camera_ids": list(camera_ids),
        "start_ms": int(start_ms),
        "end_ms": int(end_ms),
        "title": title.strip(),
        "notes": notes.strip(),
        "format": format,
        "compatibility": compatibility,
        "burn_timestamp": bool(burn_timestamp),
        "source": {"kind": source_kind, "event_ids": [int(i) for i in event_ids]},
    }
    if path:
        params["path"] = path
    return params


def pack_name(title: str, start_ms: int, format: str) -> str:
    """``Evidence_<YYYY-MM-DD_HH-MM-SS>[_<title>][.zip]`` in the recorder's time
    zone, as the backend names a pack."""
    at = recorder_time.to_local(start_ms)
    name = f"Evidence_{at:%Y-%m-%d_%H-%M-%S}"
    part = re.sub(r"[^\w-]", "_", title)[:40].strip("_")
    if part:
        name += f"_{part}"
    return name + (".zip" if format == ZIP else "")


def unused_path(folder: str, name: str) -> str:
    """``folder/name``, numbered `` (2)``, `` (3)`` … past existing ones (a
    pack never replaces anything)."""
    stem, extension = (name[:-4], ".zip") if name.endswith(".zip") else (name, "")
    number = 1
    while True:
        candidate = os.path.join(
            folder, f"{stem}{extension}" if number == 1 else f"{stem} ({number}){extension}"
        )
        if not os.path.exists(candidate):
            return candidate
        number += 1


def progress_text(job: PackJob) -> str:
    """``Exporting Gate (2 of 3)… 40%``."""
    percent = f"{round(job.progress * 100)}%"
    step = STEP_TEXT.get(job.step, "Making the evidence pack")
    if job.step == "exporting" and job.step_camera_id:
        ids = [camera.id for camera in job.cameras]
        name = next(
            (camera.name for camera in job.cameras if camera.id == job.step_camera_id),
            job.step_camera_id,
        )
        place = ""
        if job.step_camera_id in ids:
            place = f" ({ids.index(job.step_camera_id) + 1} of {len(ids)})"
        return f"{step} {name}{place}… {percent}"
    return f"{step}… {percent}"


def signature_note(job: PackJob) -> str:
    """Whether a done pack was signed, and with which key, or why not."""
    if job.signature_state == "signed":
        return (
            "Signed by this recorder: evidence-pack.manifest.json lists every file's checksum "
            f"(key fingerprint {grouped_fingerprint(job.fingerprint)})"
        )
    if job.signature_state == "unsigned":
        return f"Not signed: {job.signature_reason or 'no reason given'}"
    return "Not signed: the NeuroWatch service did not sign this pack"


def result_text(job: PackJob) -> str:
    """What a finished pack job says."""
    if job.state == CANCELLED:
        return "Evidence pack cancelled. Nothing was saved."
    if job.state == FAILED:
        return f"The evidence pack could not be made: {job.error or 'unknown error'}"
    details = []
    if job.file_count is not None:
        details.append(f"{job.file_count} file{'s' if job.file_count != 1 else ''}")
    if job.size_bytes is not None:
        details.append(format_size(job.size_bytes))
    saved = f"Saved the evidence pack {job.path or ''}".rstrip()
    if details:
        saved += f" ({', '.join(details)})"
    parts = [saved, signature_note(job)]
    parts.extend(warning.rstrip(".") for warning in job.warnings)
    return ". ".join(parts) + "."


def camera_lines(job: PackJob) -> list[str]:
    """One line per camera that has something to say (left out, failed, a note)."""
    shown = {
        "no_recordings": "no recordings in the range",
        "skipped": "left out",
        "failed": "failed",
    }
    lines = []
    for camera in job.cameras:
        state = shown.get(camera.state)
        if state is None and not camera.note:
            continue
        text = f"{camera.name}: {state or camera.state}"
        if camera.note:
            text += f" ({camera.note})"
        lines.append(text)
    return lines
