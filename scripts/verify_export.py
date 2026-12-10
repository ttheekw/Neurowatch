#!/usr/bin/env python3
"""Check a NeuroWatch export against its signed manifest, without NeuroWatch.

    python3 verify_export.py <exported file or manifest> [--expect-fingerprint HEX] [--json]

Needs only Python 3 and its standard library (tested with 3.12 and 3.13): the
Ed25519 check below follows RFC 8032, section 5.1.7. ``docs/signed-exports.md``
describes the manifest and what a valid signature does and does not prove.

An export ``<stem>.mp4`` comes with ``<stem>.manifest.json`` (the signed bytes,
exactly as stored) and ``<stem>.manifest.sig`` (64-byte Ed25519 signature).
The manifest names the signer's public key, and anyone can sign with a key
of their own: pass ``--expect-fingerprint`` (SHA-256 of the recorder's key, as
the recorder shows it) to check it is the recorder you expect.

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
from typing import Any

FORMAT = "neurowatch-export-manifest"
VERSION = 1
MANIFEST_SUFFIX = ".manifest.json"
SIGNATURE_SUFFIX = ".manifest.sig"
EXPORT_SUFFIXES = (".mp4", ".analytics.jsonl")
MAX_MANIFEST_BYTES = 1024 * 1024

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
    """The manifest covering ``path`` (an exported file, the manifest or its signature)."""
    folder, name = os.path.split(path)
    for suffix in (MANIFEST_SUFFIX, SIGNATURE_SUFFIX):
        if name.endswith(suffix):
            return os.path.join(folder, name[: -len(suffix)] + MANIFEST_SUFFIX)
    dots = [at for at, char in enumerate(name) if char == "."]
    for at in reversed(dots):
        candidate = os.path.join(folder, name[:at] + MANIFEST_SUFFIX)
        if os.path.isfile(candidate):
            return candidate
    return None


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
    sha = hashlib.sha256()
    size = 0
    with open(path, "rb") as stream:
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
    ``invalid``."""
    manifest_path = find_manifest(path)
    if manifest_path is None or not os.path.isfile(manifest_path):
        return _result(
            "unsigned",
            "No manifest was found beside this file: it was exported without a signature, "
            "by an older version, or the manifest was removed.",
        )
    result = _check(manifest_path, expect_fingerprint)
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


def _check(manifest_path: str, expect_fingerprint: str | None) -> dict[str, Any]:
    try:
        with open(manifest_path, "rb") as stream:
            data = stream.read(MAX_MANIFEST_BYTES + 1)
    except OSError as error:
        return _result("invalid", f"The manifest could not be read: {error}")
    if len(data) > MAX_MANIFEST_BYTES:
        return _result("invalid", "The manifest could not be read: the file is too large")
    stem = os.path.basename(manifest_path)[: -len(MANIFEST_SUFFIX)]
    folder = os.path.dirname(manifest_path)
    try:
        with open(os.path.join(folder, stem + SIGNATURE_SUFFIX), "rb") as stream:
            signature = stream.read(65)
    except FileNotFoundError:
        return _result(
            "unsigned", "The manifest has no signature file beside it, so nothing vouches for it."
        )
    except OSError:
        return _result("bad_signature", "The signature file is not a signature.")
    try:
        manifest = json.loads(data.decode("utf-8"))
    except (UnicodeDecodeError, ValueError) as error:
        return _result("invalid", f"The manifest is not JSON: {error}")
    if not isinstance(manifest, dict) or manifest.get("format") != FORMAT:
        return _result("invalid", "This is not a NeuroWatch export manifest.")
    if type(manifest.get("version")) is not int or manifest.get("version") != VERSION:
        return _result(
            "invalid",
            f"The manifest is version {manifest.get('version')}; "
            f"this verifier reads version {VERSION}.",
        )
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


def describe(result: dict[str, Any]) -> str:
    lines = [f"{HEADLINES[result['status']]}: {result['detail']}"]
    if result.get("manifest_path"):
        lines.append(f"Manifest: {result['manifest_path']}")
    if result.get("fingerprint"):
        lines.append(f"Signer key fingerprint: {grouped(result['fingerprint'])}")
    manifest = result.get("manifest")
    if isinstance(manifest, dict):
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
    lines.extend(f"  {f['state']:<8} {f['name']}" for f in result["files"])
    return "\n".join(lines) + "\n"


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description="Check a NeuroWatch export's signature.")
    parser.add_argument("path", help="the exported MP4, its drawings file or its manifest")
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
