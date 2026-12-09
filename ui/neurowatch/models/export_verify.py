"""What checking an exported clip found (``export.verify``,
``crates/nw-backend/src/export/signing.rs``), in words. No Qt."""

from __future__ import annotations

from typing import Any

from neurowatch.models.clip_export import grouped_fingerprint

VALID = "valid"
OTHER_RECORDER = "other_recorder"
MODIFIED = "modified"
UNSIGNED = "unsigned"
BAD_SIGNATURE = "bad_signature"
INVALID = "invalid"

#: Shown in the file picker.
FILE_FILTER = "Exported clips (*.mp4 *.manifest.json);;All files (*)"


def _files(result: dict[str, Any], states: tuple[str, ...]) -> list[str]:
    files = result.get("files")
    if not isinstance(files, list):
        return []
    return [
        f"{entry.get('name')} {entry.get('state')}"
        if entry.get("state") != "ok"
        else str(entry.get("name"))
        for entry in files
        if isinstance(entry, dict) and entry.get("state") in states
    ]


def verification_text(result: object) -> tuple[str, str]:
    """``(text, tone)`` for an ``export.verify`` answer (tone as
    ``set_status_tone`` takes it)."""
    if not isinstance(result, dict):
        return (f"The export could not be checked: {result}", "error")
    status = result.get("status")
    detail = str(result.get("detail", "") or "")
    signer = grouped_fingerprint(str(result.get("fingerprint", "") or ""))
    if status == VALID:
        files = ", ".join(_files(result, ("ok",)))
        return (
            f"Valid: signed by this recorder (key fingerprint {signer}). "
            f"Every file is as it was exported: {files}.",
            "success",
        )
    if status == OTHER_RECORDER:
        own = grouped_fingerprint(str(result.get("recorder_fingerprint", "") or ""))
        mine = f"; this recorder's is {own}" if own else "; this recorder has signed nothing yet"
        return (
            "Signed by a different recorder than this one "
            f"(key fingerprint {signer}{mine}). The files are as that key signed them: "
            "check the fingerprint with whoever exported the clip.",
            "warning",
        )
    if status == MODIFIED:
        changed = ", ".join(_files(result, ("changed", "missing", "added")))
        return (
            f"Modified: {changed}. The files are not as they were signed (key fingerprint "
            f"{signer}).",
            "error",
        )
    if status == UNSIGNED:
        return (f"Unsigned: {detail}", "warning")
    if status == BAD_SIGNATURE:
        return (f"Bad signature: {detail}", "error")
    if status == INVALID:
        return (f"Not a valid export manifest: {detail}", "error")
    return (f"The export could not be checked: {detail or result}", "error")
