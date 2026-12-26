"""What checking an exported clip or evidence pack found (``export.verify``,
``crates/nw-backend/src/export/signing.rs``), in words. No Qt.

An evidence pack's answer has ``kind`` ``evidence_pack``; a file in the pack
that its manifest does not list is reported as ``added`` and shown as extra."""

from __future__ import annotations

from typing import Any

from neurowatch.models.clip_export import grouped_fingerprint

VALID = "valid"
OTHER_RECORDER = "other_recorder"
MODIFIED = "modified"
UNSIGNED = "unsigned"
BAD_SIGNATURE = "bad_signature"
INVALID = "invalid"

PACK_KIND = "evidence_pack"

#: Shown in the file picker: a clip, a manifest, or an evidence pack's
#: ``.zip`` (a pack folder: any file in it).
FILE_FILTER = (
    "Exports and evidence packs (*.mp4 *.manifest.json *.zip);;"
    "Evidence packs (*.zip evidence-pack.manifest.json);;All files (*)"
)


def _files(result: dict[str, Any], states: tuple[str, ...]) -> list[str]:
    files = result.get("files")
    if not isinstance(files, list):
        return []
    pack = result.get("kind") == PACK_KIND
    shown = []
    for entry in files:
        if not isinstance(entry, dict) or entry.get("state") not in states:
            continue
        state = entry.get("state")
        if state == "ok":
            shown.append(str(entry.get("name")))
        else:
            word = "extra" if pack and state == "added" else state
            shown.append(f"{entry.get('name')} {word}")
    return shown


def _pack_valid_text(result: dict[str, Any], signer: str) -> str:
    files = _files(result, ("ok",))
    manifest = result.get("manifest")
    title = ""
    if isinstance(manifest, dict):
        incident = manifest.get("incident")
        if isinstance(incident, dict) and str(incident.get("title") or "").strip():
            title = f" “{str(incident['title']).strip()}”"
    return (
        f"Valid evidence pack{title}: signed by this recorder (key fingerprint {signer}). "
        f"All {len(files)} files are as they were exported."
    )


def verification_text(result: object) -> tuple[str, str]:
    """``(text, tone)`` for an ``export.verify`` answer (tone as
    ``set_status_tone`` takes it)."""
    if not isinstance(result, dict):
        return (f"The export could not be checked: {result}", "error")
    status = result.get("status")
    detail = str(result.get("detail", "") or "")
    signer = grouped_fingerprint(str(result.get("fingerprint", "") or ""))
    pack = result.get("kind") == PACK_KIND
    if status == VALID and pack:
        return (_pack_valid_text(result, signer), "success")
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
            f"check the fingerprint with whoever exported the {'pack' if pack else 'clip'}.",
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
