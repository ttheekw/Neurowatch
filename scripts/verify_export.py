#!/usr/bin/env python3
"""Check a NeuroWatch export against its signed manifest, without NeuroWatch.

    python3 verify_export.py <exported file, manifest, evidence pack folder or .zip>
                             [--expect-fingerprint HEX] [--json]

Needs only Python 3 and its standard library (tested with 3.12 and 3.13): the
Ed25519 check below follows RFC 8032, section 5.1.7. ``docs/signed-exports.md``
describes the manifest and what a valid signature does and does not prove.

An export ``<stem>.mp4`` comes with ``<stem>.manifest.json`` (the signed bytes,
exactly as stored) and ``<stem>.manifest.sig`` (64-byte Ed25519 signature).
The manifest names the signer's public key, and anyone can sign with a key
of their own: pass ``--expect-fingerprint`` (SHA-256 of the recorder's key, as
the recorder shows it) to check it is the recorder you expect.

An evidence pack (several cameras' clips, a contact sheet and a summary) has
one manifest for all of it, ``evidence-pack.manifest.json`` (version 2) with
``evidence-pack.manifest.sig``, at the top of the pack. Give the pack folder,
any file in it or the ``.zip`` it was saved as: every file is checked by its
path in the pack, and a file in the pack that the manifest does not list is
reported as extra.

Exit status: 0 when the signature holds, every file is as signed and the
signer's fingerprint is the expected one; 1 otherwise (also when no
fingerprint was given); 2 for bad usage.
"""

from __future__ import annotations

import argparse
import hashlib
import json
import os
import sys
import zipfile
from collections.abc import Callable
from typing import Any

FORMAT = "neurowatch-export-manifest"
VERSION = 1
MANIFEST_SUFFIX = ".manifest.json"
SIGNATURE_SUFFIX = ".manifest.sig"
EXPORT_SUFFIXES = (".mp4", ".analytics.jsonl")
MAX_MANIFEST_BYTES = 1024 * 1024
PACK_VERSION = 2
PACK_KIND = "evidence-pack"
PACK_MANIFEST = "evidence-pack.manifest.json"
PACK_SIGNATURE = "evidence-pack.manifest.sig"
#: ``kind`` of an evidence pack's result.
PACK_RESULT_KIND = "evidence_pack"
#: Most files (and folders) a pack checked here may hold.
MAX_PACK_ENTRIES = 10_000

# ---------------------------------------------------------------------------
# Ed25519 verification (RFC 8032), strict like the recorder's own check:
# canonical S and point encodings, no small-order key or R.
# ---------------------------------------------------------------------------

_P = 2**255 - 19
_L = 2**252 + 27742317777372353535851937790883648493
_D = -121665 * pow(121666, _P - 2, _P) % _P
_SQRT_M1 = pow(2, (_P - 1) // 4, _P)
_Point = tuple[int, int, int, int]


def _add(a: _Point, b: _Point) -> _Point:
    x1, y1, z1, t1 = a
    x2, y2, z2, t2 = b
    aa = (y1 - x1) * (y2 - x2) % _P
    bb = (y1 + x1) * (y2 + x2) % _P
    cc = 2 * t1 * t2 * _D % _P
    dd = 2 * z1 * z2 % _P
    e, f, g, h = bb - aa, dd - cc, dd + cc, bb + aa
    return (e * f % _P, g * h % _P, f * g % _P, e * h % _P)


def _multiply(scalar: int, point: _Point) -> _Point:
    result: _Point = (0, 1, 1, 0)
    while scalar:
        if scalar & 1:
            result = _add(result, point)
        point = _add(point, point)
        scalar >>= 1
    return result


def _equal(a: _Point, b: _Point) -> bool:
    return (a[0] * b[2] - b[0] * a[2]) % _P == 0 and (a[1] * b[2] - b[1] * a[2]) % _P == 0


def _decode(data: bytes) -> _Point | None:
    if len(data) != 32:
        return None
    y = int.from_bytes(data, "little")
    sign = y >> 255
    y &= (1 << 255) - 1
    if y >= _P:
        return None
    x2 = (y * y - 1) * pow(_D * y * y + 1, _P - 2, _P) % _P
    if x2 == 0:
        if sign:
            return None
        x = 0
    else:
        x = pow(x2, (_P + 3) // 8, _P)
        if (x * x - x2) % _P:
            x = x * _SQRT_M1 % _P
        if (x * x - x2) % _P:
            return None
        if x & 1 != sign:
            x = _P - x
    return (x, y, 1, x * y % _P)


def _encode(point: _Point) -> bytes:
    zinv = pow(point[2], _P - 2, _P)
    x, y = point[0] * zinv % _P, point[1] * zinv % _P
    return (y | ((x & 1) << 255)).to_bytes(32, "little")


_BASE = _decode((4 * pow(5, _P - 2, _P) % _P).to_bytes(32, "little"))
_IDENTITY: _Point = (0, 1, 1, 0)


def ed25519_verify(public_key: bytes, message: bytes, signature: bytes) -> bool:
    """Whether ``signature`` is ``public_key``'s Ed25519 signature of ``message``."""
    if len(public_key) != 32 or len(signature) != 64 or _BASE is None:
        return False
    a = _decode(public_key)
    r = _decode(signature[:32])
    s = int.from_bytes(signature[32:], "little")
    if a is None or r is None or s >= _L:
        return False
    if _equal(_multiply(8, a), _IDENTITY) or _equal(_multiply(8, r), _IDENTITY):
        return False
    k = int.from_bytes(hashlib.sha512(signature[:32] + public_key + message).digest(), "little")
    negative_a = ((_P - a[0]) % _P, a[1], a[2], (_P - a[3]) % _P)
    check = _add(_multiply(s, _BASE), _multiply(k % _L, negative_a))
    return _encode(check) == signature[:32]


# ---------------------------------------------------------------------------
# The export
# ---------------------------------------------------------------------------


def find_manifest(path: str) -> str | None:
    """The manifest covering ``path`` (an exported file, the manifest or its
    signature). Failing an export's own, an evidence pack's: in the folder
    ``path`` is (a pack folder), beside it, or in the folder above (``clips/``)."""
    if os.path.isdir(path):
        candidate = os.path.join(path, PACK_MANIFEST)
        return candidate if os.path.isfile(candidate) else None
    folder, name = os.path.split(path)
    for suffix in (MANIFEST_SUFFIX, SIGNATURE_SUFFIX):
        if name.endswith(suffix):
            return os.path.join(folder, name[: -len(suffix)] + MANIFEST_SUFFIX)
    dots = [at for at, char in enumerate(name) if char == "."]
    for at in reversed(dots):
        candidate = os.path.join(folder, name[:at] + MANIFEST_SUFFIX)
        if os.path.isfile(candidate):
            return candidate
    for place in (folder, os.path.dirname(os.path.abspath(folder or "."))):
        candidate = os.path.join(place, PACK_MANIFEST)
        if os.path.isfile(candidate):
            return candidate
    return None


def pack_name_ok(name: str) -> bool:
    """A path an evidence pack's manifest may name: ``/`` between at most two
    plain parts, no ``\\``, ``:`` or NUL (so it checks the same on Windows),
    never the manifest or its signature."""
    parts = name.split("/")
    return (
        not any(c in name for c in "\\:\0")
        and 1 <= len(parts) <= 2
        and all(part not in ("", ".", "..") for part in parts)
        and name not in (PACK_MANIFEST, PACK_SIGNATURE)
    )


def _plain_name(name: str) -> bool:
    # ``\`` and ``:`` are ordinary in Linux file names but lead out of the
    # folder on Windows.
    not_plain = "/\\:\0" if os.name == "nt" else "/\0"
    return name not in ("", ".", "..") and not any(c in name for c in not_plain)


def _canonical(value: Any) -> bytes:
    """The one form the recorder writes: keys sorted, no spaces, UTF-8."""
    text = json.dumps(value, sort_keys=True, separators=(",", ":"), ensure_ascii=False)
    return text.encode("utf-8", "surrogatepass")


def _digest(path: str) -> tuple[str, int]:
    with open(path, "rb") as stream:
        return _digest_stream(stream)


def _digest_stream(stream: Any) -> tuple[str, int]:
    sha = hashlib.sha256()
    size = 0
    for chunk in iter(lambda: stream.read(1024 * 1024), b""):
        sha.update(chunk)
        size += len(chunk)
    return sha.hexdigest(), size


def _result(status: str, detail: str, **extra: Any) -> dict[str, Any]:
    result: dict[str, Any] = {"status": status, "detail": detail, "files": []}
    result.update(extra)
    return result


def verify(path: str, expect_fingerprint: str | None = None) -> dict[str, Any]:
    """Check the export ``path`` belongs to. ``status`` is one of ``valid``,
    ``other_recorder`` (intact, but the signer is not the expected key, or no
    key was expected), ``modified``, ``unsigned``, ``bad_signature`` or
    ``invalid``. An evidence pack's result also has ``kind`` (``evidence_pack``)
    and ``container`` (``folder`` or ``zip``)."""
    if path.lower().endswith(".zip") and os.path.isfile(path):
        result = _check_zip(path, expect_fingerprint)
        result["manifest_path"] = path
        return result
    manifest_path = find_manifest(path)
    if manifest_path is None or not os.path.isfile(manifest_path):
        return _result(
            "unsigned",
            "No manifest was found beside this file: it was exported without a signature, "
            "by an older version, or the manifest was removed.",
        )
    result = _check(manifest_path, expect_fingerprint)
    if result.get("kind"):
        intact = result["status"] in ("valid", "other_recorder")
        if intact and not _vouches(result, os.path.dirname(manifest_path), path):
            result = _result(
                "unsigned", "The evidence pack's manifest beside this file does not list it."
            )
        result["manifest_path"] = manifest_path
        return result
    # ``clip.mp4.mp4`` next to an intact ``clip.mp4`` finds ``clip.manifest.json``,
    # which vouches for ``clip.mp4`` only.
    manifest_name = os.path.basename(manifest_path)
    vouched = [manifest_name, manifest_name[: -len(MANIFEST_SUFFIX)] + SIGNATURE_SUFFIX]
    vouched += [f["name"] for f in result["files"]]
    chosen = os.path.normcase(os.path.basename(path))
    if result["status"] in ("valid", "other_recorder") and chosen not in map(
        os.path.normcase, vouched
    ):
        listed = ", ".join(f["name"] for f in result["files"])
        result = _result(
            "unsigned",
            f"The manifest beside this file does not list it: it vouches only for {listed}.",
        )
    result["manifest_path"] = manifest_path
    return result


def _versions_read(version: Any) -> dict[str, Any]:
    return _result(
        "invalid",
        f"The manifest is version {version}; this verifier reads version {VERSION} "
        f"for one export and version {PACK_VERSION} for an evidence pack.",
    )


def _is_pack(manifest: dict[str, Any]) -> bool:
    version = manifest.get("version")
    return type(version) is int and version == PACK_VERSION and manifest.get("kind") == PACK_KIND


def _open_signed(
    data: bytes, signature: bytes | OSError
) -> tuple[dict[str, Any], str, str] | dict[str, Any]:
    """Check a manifest's bytes against its signature (as read, or the error
    reading it): ``(manifest, public key, fingerprint)``, or the result to report."""
    if isinstance(signature, FileNotFoundError):
        return _result(
            "unsigned", "The manifest has no signature file beside it, so nothing vouches for it."
        )
    if isinstance(signature, OSError):
        return _result("bad_signature", "The signature file is not a signature.")
    try:
        manifest = json.loads(data.decode("utf-8"))
    except (UnicodeDecodeError, ValueError) as error:
        return _result("invalid", f"The manifest is not JSON: {error}")
    if not isinstance(manifest, dict) or manifest.get("format") != FORMAT:
        return _result("invalid", "This is not a NeuroWatch export manifest.")
    version = manifest.get("version")
    if type(version) is not int or version not in (VERSION, PACK_VERSION):
        return _versions_read(version)
    signer = manifest.get("signer")
    if not isinstance(signer, dict):
        signer = {}
    if signer.get("algorithm") != "ed25519":
        return _result(
            "invalid", "The manifest names a signing method this verifier does not know."
        )
    public_hex = signer.get("public_key")
    try:
        public_key = bytes.fromhex(public_hex) if isinstance(public_hex, str) else b""
    except ValueError:
        public_key = b""
    if len(public_key) != 32 or public_hex != public_key.hex() or _decode(public_key) is None:
        return _result("invalid", "The manifest's public key is not an Ed25519 key.")
    fingerprint = hashlib.sha256(public_key).hexdigest()
    if signer.get("fingerprint") != fingerprint:
        return _result("invalid", "The manifest's key fingerprint does not match its key.")
    if len(signature) != 64:
        return _result("bad_signature", "The signature file is not a signature.")
    if not ed25519_verify(public_key, data, signature):
        return _result(
            "bad_signature",
            "The signature does not match the manifest: the manifest was edited, or signed by "
            "another key than the one it names.",
        )

    # The signature holds: the manifest is as the signer wrote it. Only the one
    # form the recorder writes is read, so every JSON reader (this one, the
    # recorder's, ``jq``) sees the same fields: no repeated keys, no spaces.
    if _canonical(manifest) != data:
        return _result("invalid", "The manifest is not in the canonical form the recorder writes.")
    return manifest, public_hex, fingerprint


def _check(manifest_path: str, expect_fingerprint: str | None) -> dict[str, Any]:
    try:
        with open(manifest_path, "rb") as stream:
            data = stream.read(MAX_MANIFEST_BYTES + 1)
    except OSError as error:
        return _result("invalid", f"The manifest could not be read: {error}")
    if len(data) > MAX_MANIFEST_BYTES:
        return _result("invalid", "The manifest could not be read: the file is too large")
    manifest_name = os.path.basename(manifest_path)
    stem = manifest_name[: -len(MANIFEST_SUFFIX)]
    folder = os.path.dirname(manifest_path)
    signature: bytes | OSError
    try:
        with open(os.path.join(folder, stem + SIGNATURE_SUFFIX), "rb") as stream:
            signature = stream.read(65)
    except OSError as error:
        signature = error
    opened = _open_signed(data, signature)
    if isinstance(opened, dict):
        return opened
    manifest, public_hex, fingerprint = opened
    if _is_pack(manifest):
        if manifest_name != PACK_MANIFEST:
            return _pack_result(
                "invalid", f"An evidence pack's manifest must be named {PACK_MANIFEST}.", "folder"
            )
        return _check_pack(
            manifest,
            public_hex,
            fingerprint,
            expect_fingerprint,
            "folder",
            lambda name: _digest(os.path.join(folder, *name.split("/"))),
            _pack_files(folder),
        )
    if manifest.get("version") != VERSION:
        return _versions_read(manifest.get("version"))
    result = _result("valid", "", public_key=public_hex, fingerprint=fingerprint)
    if expect_fingerprint:
        result["expected_fingerprint"] = expect_fingerprint
    listed = manifest.get("files")
    if not isinstance(listed, list) or not listed:
        return _result("invalid", "The manifest lists no files.")
    names: set[str] = set()
    for entry in listed:
        entry = entry if isinstance(entry, dict) else {}
        name, sha256, size = entry.get("name"), entry.get("sha256"), entry.get("size")
        if (
            not isinstance(name, str)
            or not isinstance(sha256, str)
            or not isinstance(size, int)
            or isinstance(size, bool)
            or size < 0
        ):
            return _result("invalid", "A file in the manifest has no name, hash or size.")
        if not _plain_name(name) or name in names:
            return _result("invalid", f"The manifest names the file {name!r} unsafely.")
        names.add(name)
        try:
            digest, length = _digest(os.path.join(folder, name))
            state = "ok" if length == size and digest == sha256.lower() else "changed"
        except FileNotFoundError:
            state = "missing"
        except OSError:
            state = "changed"
        result["files"].append({"name": name, "state": state})
    added = sorted(
        other
        for other in os.listdir(folder or ".")
        if other not in names
        and other.startswith(stem)
        and other[len(stem) :].lower() in EXPORT_SUFFIXES
    )
    result["files"].extend({"name": name, "state": "added"} for name in added)
    result["manifest"] = manifest
    return _conclude(result, fingerprint, expect_fingerprint)


def _conclude(
    result: dict[str, Any], fingerprint: str, expect_fingerprint: str | None
) -> dict[str, Any]:
    """Say what ``result`` (its files checked) comes to."""
    problems = [f"{f['name']} {f['state']}" for f in result["files"] if f["state"] != "ok"]
    if problems:
        result["status"] = "modified"
        result["detail"] = (
            f"The signature holds, but the files are not as signed: {', '.join(problems)}."
        )
    elif not expect_fingerprint:
        # Anyone can sign with a key of their own: only the fingerprint says
        # whose key it is.
        result["status"] = "other_recorder"
        result["detail"] = (
            "Every file is as it was signed, but no fingerprint was given to check whose key "
            "signed it: pass --expect-fingerprint with the recorder's fingerprint."
        )
    elif _bare(expect_fingerprint) != fingerprint:
        result["status"] = "other_recorder"
        result["detail"] = (
            "Every file is as it was signed, but by another key than the one expected."
        )
    else:
        result["detail"] = "Signed by the expected key; every file is as it was exported."
    return result


# ---------------------------------------------------------------------------
# Evidence packs
# ---------------------------------------------------------------------------


def _pack_result(status: str, detail: str, container: str) -> dict[str, Any]:
    return _result(status, detail, kind=PACK_RESULT_KIND, container=container)


def _check_pack(
    manifest: dict[str, Any],
    public_hex: str,
    fingerprint: str,
    expect_fingerprint: str | None,
    container: str,
    digest: Callable[[str], tuple[str, int]],
    present: list[str] | str,
) -> dict[str, Any]:
    """Check the files of a signed pack: each one listed through ``digest``
    (``FileNotFoundError``: missing), then ``present`` (every file in the pack,
    or why it could not be read) for those not listed."""
    listed = manifest.get("files")
    if not isinstance(listed, list) or not listed:
        return _pack_result("invalid", "The manifest lists no files.", container)
    result = _pack_result("valid", "", container)
    result.update(public_key=public_hex, fingerprint=fingerprint)
    if expect_fingerprint:
        result["expected_fingerprint"] = expect_fingerprint
    # Case is ignored, so a pack checks the same on Windows as where it was made.
    names: set[str] = set()
    for entry in listed:
        entry = entry if isinstance(entry, dict) else {}
        name, sha256, size = entry.get("name"), entry.get("sha256"), entry.get("size")
        if (
            not isinstance(name, str)
            or not isinstance(sha256, str)
            or not isinstance(size, int)
            or isinstance(size, bool)
            or size < 0
        ):
            return _pack_result(
                "invalid", "A file in the manifest has no name, hash or size.", container
            )
        if not pack_name_ok(name) or name.lower() in names:
            return _pack_result(
                "invalid", f"The manifest names the file {name!r} unsafely.", container
            )
        names.add(name.lower())
        try:
            found, length = digest(name)
            state = "ok" if length == size and found == sha256.lower() else "changed"
        except FileNotFoundError:
            state = "missing"
        except OSError:
            state = "changed"
        result["files"].append({"name": name, "state": state})
    if isinstance(present, str):
        return _pack_result("invalid", present, container)
    added = sorted(
        name
        for name in present
        if name not in (PACK_MANIFEST, PACK_SIGNATURE) and name.lower() not in names
    )
    result["files"].extend({"name": name, "state": "added"} for name in added)
    result["manifest"] = manifest
    return _conclude(result, fingerprint, expect_fingerprint)


def _pack_files(root: str) -> list[str] | str:
    """Every file in the pack folder ``root`` (paths in the pack), at most two
    folders deep: a folder deeper down is listed as itself (``clips/more/``)."""
    too_many = f"The pack holds more than {MAX_PACK_ENTRIES} files; it was not made by a recorder."
    files: list[str] = []
    try:
        with os.scandir(root or ".") as entries:
            for entry in entries:
                if entry.is_dir(follow_symlinks=False):
                    with os.scandir(entry.path) as inner_entries:
                        for inner in inner_entries:
                            deeper = inner.is_dir(follow_symlinks=False)
                            files.append(f"{entry.name}/{inner.name}" + ("/" if deeper else ""))
                            if len(files) > MAX_PACK_ENTRIES:
                                return too_many
                else:
                    files.append(entry.name)
                if len(files) > MAX_PACK_ENTRIES:
                    return too_many
    except OSError as error:
        return f"The pack's folder could not be read: {error}"
    return files


def _vouches(result: dict[str, Any], root: str, chosen: str) -> bool:
    """Whether the intact pack ``result`` (its manifest in ``root``) vouches for
    ``chosen``: the pack folder, its manifest or signature, or a file it lists."""
    if not os.path.exists(chosen):
        return False
    real_root, real_chosen = os.path.realpath(root or "."), os.path.realpath(chosen)
    if real_chosen == real_root:
        return True
    try:
        inside = os.path.relpath(real_chosen, real_root)
    except ValueError:  # another drive
        return False
    if inside == os.pardir or inside.startswith(os.pardir + os.sep) or os.path.isabs(inside):
        return False
    name = os.path.normcase(inside.replace(os.sep, "/"))
    listed = [PACK_MANIFEST, PACK_SIGNATURE] + [f["name"] for f in result["files"]]
    return any(os.path.normcase(other) == name for other in listed)


def _zip_entry_ok(name: str) -> bool:
    file_name = name.removesuffix("/")
    parts = file_name.split("/")
    return (
        bool(file_name)
        and len(parts) <= 3
        and not any(c in file_name for c in "\\:\0")
        and all(part not in ("", ".", "..") for part in parts)
    )


def _read_zip_entry(archive: zipfile.ZipFile, name: str, limit: int) -> bytes:
    """The entry ``name`` (``FileNotFoundError`` when there is none), at most
    ``limit`` + 1 bytes of it; other errors as ``OSError``."""
    try:
        info = archive.getinfo(name)
    except KeyError:
        raise FileNotFoundError(name) from None
    try:
        with archive.open(info) as stream:
            return stream.read(limit + 1)
    except (zipfile.BadZipFile, NotImplementedError, RuntimeError) as error:
        raise OSError(_zip_problem(error)) from error


def _zip_problem(error: Exception) -> str:
    if isinstance(error, NotImplementedError):
        return "the archive was compressed again after it was made; unpack it and check the folder"
    return str(error)


def _check_zip(path: str, expect_fingerprint: str | None) -> dict[str, Any]:
    """Check the evidence pack archive ``path``."""
    try:
        archive = zipfile.ZipFile(path)
    except zipfile.BadZipFile as error:
        return _pack_result("invalid", f"This is not a readable ZIP archive: {error}", "zip")
    except OSError as error:
        return _pack_result("invalid", f"The archive could not be read: {error}", "zip")
    with archive:
        infos = archive.infolist()
        if len(infos) > MAX_PACK_ENTRIES:
            return _pack_result(
                "invalid",
                f"The archive holds more than {MAX_PACK_ENTRIES} files; "
                "it was not made by a recorder.",
                "zip",
            )
        names = [info.filename for info in infos]
        if len(set(names)) != len(names):
            return _pack_result("invalid", "The archive holds two entries of the same name.", "zip")
        seen: set[str] = set()
        entries: list[str] = []
        for name in names:
            if not _zip_entry_ok(name) or name.lower() in seen:
                return _pack_result(
                    "invalid", f"The archive names an entry {name!r} unsafely.", "zip"
                )
            seen.add(name.lower())
            if not name.endswith("/"):
                entries.append(name)
        try:
            data = _read_zip_entry(archive, PACK_MANIFEST, MAX_MANIFEST_BYTES)
        except FileNotFoundError:
            return _pack_result(
                "unsigned",
                f"The archive holds no {PACK_MANIFEST}: it is not a signed evidence pack.",
                "zip",
            )
        except OSError as error:
            return _pack_result("invalid", f"The manifest could not be read: {error}", "zip")
        if len(data) > MAX_MANIFEST_BYTES:
            return _pack_result(
                "invalid", "The manifest could not be read: the file is too large", "zip"
            )
        signature: bytes | OSError
        try:
            signature = _read_zip_entry(archive, PACK_SIGNATURE, 64)
        except OSError as error:
            signature = error
        opened = _open_signed(data, signature)
        if isinstance(opened, dict):
            opened.update(kind=PACK_RESULT_KIND, container="zip")
            return opened
        manifest, public_hex, fingerprint = opened
        if not _is_pack(manifest):
            return _pack_result(
                "invalid", "The archive's manifest is not an evidence pack's.", "zip"
            )

        def digest(name: str) -> tuple[str, int]:
            try:
                info = archive.getinfo(name)
            except KeyError:
                raise FileNotFoundError(name) from None
            try:
                with archive.open(info) as stream:
                    return _digest_stream(stream)
            except (zipfile.BadZipFile, NotImplementedError, RuntimeError) as error:
                # A bad CRC: the entry was changed inside the archive.
                raise OSError(_zip_problem(error)) from error

        return _check_pack(
            manifest, public_hex, fingerprint, expect_fingerprint, "zip", digest, entries
        )


def _bare(fingerprint: str) -> str:
    return "".join(fingerprint.split()).lower()


def grouped(fingerprint: str) -> str:
    """``ab12 cd34 …``, as the recorder shows a fingerprint."""
    return " ".join(fingerprint[at : at + 4] for at in range(0, len(fingerprint), 4))


HEADLINES = {
    "valid": "VALID",
    "other_recorder": "INTACT, SIGNER NOT CONFIRMED",
    "modified": "MODIFIED",
    "unsigned": "UNSIGNED",
    "bad_signature": "BAD SIGNATURE",
    "invalid": "INVALID MANIFEST",
}


def _describe_pack(manifest: dict[str, Any]) -> list[str]:
    incident = manifest.get("incident") or {}
    span = manifest.get("range") or {}
    app = manifest.get("app") or {}
    title = incident.get("title")
    title = title if isinstance(title, str) and title.strip() else "(no title)"
    cameras = []
    for camera in manifest.get("cameras") or []:
        camera = camera if isinstance(camera, dict) else {}
        clip = ", no clip" if not isinstance(camera.get("clip"), str) else ""
        cameras.append(f"{camera.get('name')} ({camera.get('id')}{clip})")
    return [
        f"Evidence pack: {title}",
        f"Range: {span.get('requested_start')} to {span.get('requested_end')} "
        f"(UTC; recorder time zone {span.get('time_zone')})",
        f"Cameras: {', '.join(cameras)}",
        f"Exported: {manifest.get('exported_at')} (recorder clock) "
        f"by {app.get('name')} {app.get('version')}",
    ]


def describe(result: dict[str, Any]) -> str:
    lines = [f"{HEADLINES[result['status']]}: {result['detail']}"]
    if result.get("manifest_path"):
        label = "Archive" if result.get("container") == "zip" else "Manifest"
        lines.append(f"{label}: {result['manifest_path']}")
    if result.get("fingerprint"):
        lines.append(f"Signer key fingerprint: {grouped(result['fingerprint'])}")
    manifest = result.get("manifest")
    pack = result.get("kind") == PACK_RESULT_KIND
    if isinstance(manifest, dict) and pack:
        lines.extend(_describe_pack(manifest))
    elif isinstance(manifest, dict):
        camera = manifest.get("camera") or {}
        span = manifest.get("range") or {}
        app = manifest.get("app") or {}
        lines.append(f"Camera: {camera.get('name')} ({camera.get('id')})")
        lines.append(f"Recorded: {span.get('first')} to {span.get('last')} (UTC)")
        lines.append(
            f"Exported: {manifest.get('exported_at')} (recorder clock) "
            f"by {app.get('name')} {app.get('version')}"
        )
        watermark = manifest.get("watermark")
        if isinstance(watermark, dict) and isinstance(watermark.get("user"), str):
            lines.append(f"Watermark: drawn into the pictures, naming {watermark['user']}")
    for file in result["files"]:
        state = "extra" if pack and file["state"] == "added" else file["state"]
        lines.append(f"  {state:<8} {file['name']}")
    return "\n".join(lines) + "\n"


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description="Check a NeuroWatch export's signature.")
    parser.add_argument(
        "path",
        help="the exported MP4, its drawings file or its manifest; "
        "or an evidence pack's folder, a file in it, or its .zip",
    )
    parser.add_argument(
        "--expect-fingerprint",
        help="the recorder's key fingerprint (as NeuroWatch shows it; spaces are ignored)",
    )
    parser.add_argument("--json", action="store_true", help="print the result as JSON")
    args = parser.parse_args(argv)
    result = verify(args.path, args.expect_fingerprint)
    if args.json:
        print(json.dumps(result, indent=2, ensure_ascii=False))
    else:
        sys.stdout.write(describe(result))
    return 0 if result["status"] == "valid" else 1


if __name__ == "__main__":
    sys.exit(main())
