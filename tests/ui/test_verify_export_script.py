"""The standalone export verifier (``scripts/verify_export.py``) and the
command-line steps ``docs/signed-exports.md`` gives, on a real signed export
(``tests/fixtures/signed-export``, written by the recorder's own export code
with a test key)."""

from __future__ import annotations

import hashlib
import importlib.util
import json
import os
import shutil
import subprocess
from pathlib import Path

import pytest

ROOT = Path(__file__).resolve().parents[2]
FIXTURE = ROOT / "tests" / "fixtures" / "signed-export"
_spec = importlib.util.spec_from_file_location(
    "verify_export", ROOT / "scripts" / "verify_export.py"
)
assert _spec is not None and _spec.loader is not None
verifier = importlib.util.module_from_spec(_spec)
_spec.loader.exec_module(verifier)

#: The fixture's key fingerprint (its key is the test seed ``[1; 32]``).
FINGERPRINT = "34750f98bd59fcfc946da45aaabe933be154a4b5094e1c4abf42866505f3c97e"


@pytest.fixture
def export(tmp_path: Path) -> Path:
    """A copy of the signed export; returns its clip."""
    for item in FIXTURE.iterdir():
        shutil.copy(item, tmp_path / item.name)
    return tmp_path / "clip.mp4"


def test_ed25519_matches_rfc_8032_and_openssl():
    public = bytes.fromhex("d75a980182b10ab7d54bfed3c964073a0ee172f3daa62325af021a68f707511a")
    # RFC 8032 section 7.1, test 1 (empty message).
    rfc = bytes.fromhex(
        "e5564300c360ac729086e2cc806e828a84877f1eb8e5d974d873e065224901555fb8821590a33bac"
        "c61e39701cf9b46bd25bf5f0595bbe24655141438e7a100b"
    )
    # The same key's signature of b"r", made with OpenSSL 3.
    made = bytes.fromhex(
        "1b79abc415a34efe5915b4c1b53d2435e731b3c92d0ba440de29cab2999fa885bd0eb3c71dfd8df6"
        "fbecf8c0ef403e8902dec8e2abd00ab9b04b1df027929609"
    )
    assert verifier.ed25519_verify(public, b"", rfc)
    assert verifier.ed25519_verify(public, b"r", made)
    assert not verifier.ed25519_verify(public, b"s", made)
    assert not verifier.ed25519_verify(public, b"", made)
    flipped = bytes([rfc[0] ^ 1]) + rfc[1:]
    assert not verifier.ed25519_verify(public, b"", flipped)
    # S at or above the group order is refused (no malleable signatures).
    big_s = rfc[:32] + (int.from_bytes(rfc[32:], "little") + verifier._L).to_bytes(32, "little")
    assert not verifier.ed25519_verify(public, b"", big_s)
    # The identity as a key (a small-order point) verifies nothing.
    identity = (1).to_bytes(32, "little")
    assert not verifier.ed25519_verify(identity, b"", rfc[:32] + bytes(32))


#: ``(key, message, signature, valid)``, as ed25519-dalek's ``verify_strict``
#: (the recorder's check) answers them; its test holds the same cases.
EDGE_CASES = [
    # RFC 8032 section 7.1, tests 2 and 3.
    (
        "3d4017c3e843895a92b70aa74d1b7ebc9c982ccf2ec4968cc0cd55f12af4660c",
        "72",
        "92a009a9f0d4cab8720e820b5f642540a2b27b5416503f8fb3762223ebdb69da"
        "085ac1e43e15996e458f3613d0f11d8c387b2eaeb4302aeeb00d291612bb0c00",
        True,
    ),
    (
        "fc51cd8e6218a1a38da47ed00230f0580816ed13ba3303ac5deb911548908025",
        "af82",
        "6291d657deec24024827e69c3abe01a30ce548a284743a445e3680d7db5ac3ac"
        "18ff9b538d16f290ae67f760984dc6594a7c15e9716ed28dc027beceea1ec40a",
        True,
    ),
    (
        "03a107bff3ce10be1d70dd18e74bc09967e4d6309ba50d5f1ddc8664125531b8",
        "6e6575726f7761746368",
        "affc5761f7b0e0ab7b26bfc377297a95e016310cb4b734bd741dbe6b5cba3a11"
        "4916a46e2cd1341357b6b9aae8036ab9481e88f0dbc96219357750a184d11706",
        True,
    ),
    # S + L: the same signature, not reduced.
    (
        "03a107bff3ce10be1d70dd18e74bc09967e4d6309ba50d5f1ddc8664125531b8",
        "6e6575726f7761746368",
        "affc5761f7b0e0ab7b26bfc377297a95e016310cb4b734bd741dbe6b5cba3a11"
        "36ea99cb4634476b2d53b14dc7fd48ce481e88f0dbc96219357750a184d11716",
        False,
    ),
    # R is the identity (small order), S = k * a.
    (
        "03a107bff3ce10be1d70dd18e74bc09967e4d6309ba50d5f1ddc8664125531b8",
        "6e6575726f7761746368",
        "0100000000000000000000000000000000000000000000000000000000000000"
        "a53697efc5633dc1416d1f16b8cce8a75b1918643a5ea7b900b3c454a4b4ee03",
        False,
    ),
    # The identity as the key.
    (
        "0100000000000000000000000000000000000000000000000000000000000000",
        "6e6575726f7761746368",
        "0100000000000000000000000000000000000000000000000000000000000000"
        "0000000000000000000000000000000000000000000000000000000000000000",
        False,
    ),
    # A key with a small-order part, on a message where it cancels out.
    (
        "b502ff3d92e31d8190b4aa4ea0414005167fad089c4de9dac8a2fc850fed4f58",
        "6d697865642037",
        "26f3c95afc47f380558d4861218078f09630bde38dc93158e221b8f3012bd3c7"
        "90b774ec7d4efdb846b791058c7366f659c4926ef81da44e1ccbf68a707de70f",
        True,
    ),
]


@pytest.mark.parametrize(("key", "message", "signature", "valid"), EDGE_CASES)
def test_ed25519_edge_cases_match_the_recorder(key, message, signature, valid):
    checks = verifier.ed25519_verify(
        bytes.fromhex(key), bytes.fromhex(message), bytes.fromhex(signature)
    )
    assert checks is valid


def test_the_test_signer_makes_signatures_the_verifier_accepts():
    public, signature = _sign(bytes(range(32)), b"neurowatch")
    assert public.hex() == EDGE_CASES[2][0]
    assert signature.hex() == EDGE_CASES[2][2]


def _sign(seed: bytes, message: bytes) -> tuple[bytes, bytes]:
    """A test Ed25519 signer (RFC 8032, section 5.1.6): ``(public key, signature)``."""
    digest = hashlib.sha512(seed).digest()
    scalar = int.from_bytes(digest[:32], "little") & ((1 << 254) - 8) | (1 << 254)
    public = verifier._encode(verifier._multiply(scalar, verifier._BASE))

    def number(data: bytes) -> int:
        return int.from_bytes(hashlib.sha512(data).digest(), "little") % verifier._L

    r = number(digest[32:] + message)
    point = verifier._encode(verifier._multiply(r, verifier._BASE))
    s = (r + number(point + public + message) * scalar) % verifier._L
    return public, point + s.to_bytes(32, "little")


def _resign(clip: Path, seed: bytes, raw=None) -> str:
    """Write the fixture's manifest for ``clip`` as it is now, signed with
    ``seed``'s key (``raw`` stores it in another form); returns that key's
    fingerprint."""
    manifest = json.loads((FIXTURE / "clip.manifest.json").read_bytes())
    data = clip.read_bytes()
    manifest["files"] = [
        {"name": clip.name, "sha256": hashlib.sha256(data).hexdigest(), "size": len(data)}
    ]
    public, _ = _sign(seed, b"")
    manifest["signer"]["public_key"] = public.hex()
    manifest["signer"]["fingerprint"] = hashlib.sha256(public).hexdigest()
    stored = verifier._canonical(manifest) if raw is None else raw(manifest)
    stem = clip.name.removesuffix(".mp4")
    clip.with_name(stem + ".manifest.json").write_bytes(stored)
    clip.with_name(stem + ".manifest.sig").write_bytes(_sign(seed, stored)[1])
    return hashlib.sha256(public).hexdigest()


def test_the_signed_fixture_is_valid_from_any_of_its_files(export: Path):
    names = ("clip.mp4", "clip.manifest.json", "clip.manifest.sig")
    for path in (export.with_name(name) for name in names):
        result = verifier.verify(str(path), FINGERPRINT)
        assert result["status"] == "valid", result["detail"]
        assert result["fingerprint"] == FINGERPRINT
        assert result["files"] == [{"name": "clip.mp4", "state": "ok"}]
        assert result["manifest"]["camera"]["name"] == "Front Door"


def test_the_expected_fingerprint_is_compared_spaces_and_case_ignored(export: Path):
    shown = verifier.grouped(FINGERPRINT).upper()
    assert verifier.verify(str(export), shown)["status"] == "valid"
    other = verifier.verify(str(export), "00" * 32)
    assert other["status"] == "other_recorder"
    assert "another key" in other["detail"]


def test_a_valid_signature_by_any_key_is_not_valid_without_the_fingerprint(export: Path, capsys):
    """Anyone can re-sign a changed clip with a key of their own."""
    data = bytearray(export.read_bytes())
    data[len(data) // 2] ^= 0x01
    export.write_bytes(bytes(data))
    forger = _resign(export, bytes(range(32)))
    assert verifier.main([str(export)]) == 1
    out = capsys.readouterr().out
    assert out.startswith("INTACT, SIGNER NOT CONFIRMED: "), out
    assert "--expect-fingerprint" in out
    assert verifier.main([str(export), "--expect-fingerprint", FINGERPRINT]) == 1
    assert "another key than the one expected" in capsys.readouterr().out
    # Only the forger's own fingerprint confirms the forger's signature.
    assert verifier.verify(str(export), forger)["status"] == "valid"


def test_a_file_the_manifest_does_not_list_is_not_vouched_for(export: Path):
    # Shown as ``clip.mp4`` where extensions are hidden.
    for forged in ("clip.mp4.mp4", "clip.final.mp4"):
        export.with_name(forged).write_bytes(b"forged video")
        result = verifier.verify(str(export.with_name(forged)), FINGERPRINT)
        assert result["status"] == "unsigned", result["detail"]
        assert "vouches only for clip.mp4" in result["detail"]
    assert verifier.verify(str(export), FINGERPRINT)["status"] == "valid"


@pytest.mark.skipif(os.name == "nt", reason="these names are not plain on Windows")
def test_names_that_are_plain_on_this_system_verify(export: Path):
    # A Linux user may save a clip as ``10:55 front\\door.mp4``.
    renamed = export.with_name("10:55 front\\door.mp4")
    export.rename(renamed)
    _resign(renamed, bytes([1] * 32))  # the fixture's own key
    result = verifier.verify(str(renamed), FINGERPRINT)
    assert result["status"] == "valid", result["detail"]
    assert result["files"] == [{"name": renamed.name, "state": "ok"}]


def test_only_the_canonical_manifest_is_read(export: Path):
    """Each signed by its key: only the form is wrong, and JSON readers
    disagree on such files (a repeated key, ``1.0`` for ``1``)."""
    seed = bytes([1] * 32)
    cases = [
        lambda m: json.dumps(m, indent=1).encode(),
        lambda m: verifier._canonical(m)[:-1] + b',"camera":{"id":"x","name":"Back"}}',
        lambda m: verifier._canonical(m).replace(b'"version":1', b'"version":1.0'),
        lambda m: b"\xef\xbb\xbf" + verifier._canonical(m),
    ]
    for raw in cases:
        _resign(export, seed, raw=raw)
        result = verifier.verify(str(export), FINGERPRINT)
        assert result["status"] == "invalid", result
    _resign(export, seed)
    assert verifier.verify(str(export), FINGERPRINT)["status"] == "valid"
    # What the recorder writes for odd text (its test holds the same bytes).
    recorder = (
        '{"n":-1,"name":"a\\"b\\\\c/d\\u0001\\b\\f\\n\\r\\t\\u001f\x7f\u00e9\u2028\U0001f600"}'
    ).encode()
    assert verifier._canonical(json.loads(recorder)) == recorder


def test_one_flipped_byte_is_reported_as_the_changed_file(export: Path):
    data = bytearray(export.read_bytes())
    data[len(data) // 2] ^= 0x01
    export.write_bytes(bytes(data))
    result = verifier.verify(str(export))
    assert result["status"] == "modified"
    assert result["files"] == [{"name": "clip.mp4", "state": "changed"}]
    assert "clip.mp4 changed" in result["detail"]


def test_a_watermarked_export_verifies_and_names_its_watermark(tmp_path: Path, capsys):
    """A watermarked export's manifest has a ``watermark`` object; it is signed
    like the rest and a changed byte of the watermarked clip is found."""
    clip = tmp_path / "gate.mp4"
    clip.write_bytes(b"watermarked pictures " * 64)
    manifest = json.loads((FIXTURE / "clip.manifest.json").read_bytes())
    data = clip.read_bytes()
    manifest["files"] = [
        {"name": clip.name, "sha256": hashlib.sha256(data).hexdigest(), "size": len(data)}
    ]
    manifest["watermark"] = {"opacity": 80, "position": "top-right", "user": "alice"}
    seed = bytes([7] * 32)
    public, _ = _sign(seed, b"")
    manifest["signer"]["public_key"] = public.hex()
    fingerprint = hashlib.sha256(public).hexdigest()
    manifest["signer"]["fingerprint"] = fingerprint
    stored = verifier._canonical(manifest)
    (tmp_path / "gate.manifest.json").write_bytes(stored)
    (tmp_path / "gate.manifest.sig").write_bytes(_sign(seed, stored)[1])

    assert verifier.main([str(clip), "--expect-fingerprint", fingerprint]) == 0
    out = capsys.readouterr().out
    assert out.startswith("VALID: ")
    assert "Watermark: drawn into the pictures, naming alice" in out
    flipped = bytearray(data)
    flipped[len(flipped) // 2] ^= 0x01
    clip.write_bytes(bytes(flipped))
    result = verifier.verify(str(clip), fingerprint)
    assert result["status"] == "modified"
    assert result["files"] == [{"name": "gate.mp4", "state": "changed"}]


def test_removed_and_added_files_are_reported(export: Path):
    folder = export.parent
    (folder / "clip.analytics.jsonl").write_text('{"forged": true}\n')
    (folder / "clip notes.txt").write_text("not part of the export")
    result = verifier.verify(str(export))
    assert result["status"] == "modified"
    assert {"name": "clip.analytics.jsonl", "state": "added"} in result["files"]
    assert all(f["name"] != "clip notes.txt" for f in result["files"])
    (folder / "clip.analytics.jsonl").unlink()
    export.unlink()
    result = verifier.verify(str(folder / "clip.manifest.json"))
    assert result["status"] == "modified"
    assert result["files"] == [{"name": "clip.mp4", "state": "missing"}]


def test_an_edited_manifest_or_a_swapped_key_breaks_the_signature(export: Path):
    manifest_path = export.with_name("clip.manifest.json")
    original = manifest_path.read_bytes()
    manifest_path.write_bytes(original.replace(b"Front Door", b"Back Door!"))
    assert verifier.verify(str(export))["status"] == "bad_signature"
    # Another key (with a matching fingerprint) in the manifest, same signature.
    manifest = json.loads(original)
    other = bytes.fromhex("3d4017c3e843895a92b70aa74d1b7ebc9c982ccf2ec4968cc0cd55f12af4660c")
    manifest["signer"]["public_key"] = other.hex()
    manifest["signer"]["fingerprint"] = hashlib.sha256(other).hexdigest()
    manifest_path.write_text(json.dumps(manifest, sort_keys=True, separators=(",", ":")))
    assert verifier.verify(str(export))["status"] == "bad_signature"


def test_unsigned_and_unreadable_exports(export: Path, tmp_path: Path):
    export.with_name("clip.manifest.sig").unlink()
    assert verifier.verify(str(export))["status"] == "unsigned"
    export.with_name("clip.manifest.sig").write_bytes(bytes(63))
    assert verifier.verify(str(export))["status"] == "bad_signature"
    export.with_name("clip.manifest.json").write_text("not json")
    assert verifier.verify(str(export))["status"] == "invalid"
    lone = tmp_path / "other.mp4"
    lone.write_bytes(b"video")
    assert verifier.verify(str(lone))["status"] == "unsigned"


def test_the_command_line_exit_status_and_output(export: Path, capsys):
    assert verifier.main([str(export), "--expect-fingerprint", FINGERPRINT]) == 0
    out = capsys.readouterr().out
    assert out.startswith("VALID: ")
    assert "Signer key fingerprint: 3475 0f98" in out
    assert "Camera: Front Door (cam)" in out
    assert verifier.main([str(export), "--json", "--expect-fingerprint", "00"]) == 1
    assert json.loads(capsys.readouterr().out)["status"] == "other_recorder"
    export.write_bytes(export.read_bytes() + b"\0")
    assert verifier.main([str(export)]) == 1
    assert capsys.readouterr().out.startswith("MODIFIED: ")


def _documented_steps_available() -> bool:
    return all(shutil.which(tool) for tool in ("openssl", "jq", "basenc", "sha256sum"))


@pytest.mark.skipif(
    not _documented_steps_available(), reason="openssl, jq, basenc or sha256sum missing"
)
def test_the_documented_shell_steps_agree(export: Path):
    """The commands in docs/signed-exports.md, as written there."""
    script = r"""
set -e
M=clip.manifest.json
KEY=$(jq -r .signer.public_key "$M")
printf '302a300506032b6570032100%s' "$KEY" | tr a-f A-F | basenc --base16 -d > signer.der
openssl pkeyutl -verify -pubin -inkey signer.der -keyform DER \
    -rawin -in "$M" -sigfile clip.manifest.sig
printf '%s' "$KEY" | tr a-f A-F | basenc --base16 -d | sha256sum
jq -r '.files[] | "\(.sha256)  \(.name)"' "$M" | sha256sum -c -
"""

    def run() -> subprocess.CompletedProcess[str]:
        return subprocess.run(
            ["bash", "-c", script], cwd=export.parent, capture_output=True, text=True, check=False
        )

    good = run()
    assert good.returncode == 0, good.stderr
    assert "Signature Verified Successfully" in good.stdout
    assert FINGERPRINT in good.stdout
    assert "clip.mp4: OK" in good.stdout
    data = bytearray(export.read_bytes())
    data[100] ^= 0x01
    export.write_bytes(bytes(data))
    changed = run()
    assert changed.returncode != 0
    assert "clip.mp4: FAILED" in changed.stdout
    export.write_bytes(bytes(data[:100]) + bytes([data[100] ^ 0x01]) + bytes(data[101:]))
    manifest = export.with_name("clip.manifest.json")
    manifest.write_bytes(manifest.read_bytes().replace(b"Front Door", b"Back Door!"))
    edited = run()
    assert edited.returncode != 0
    assert "Signature Verification Failure" in edited.stdout + edited.stderr
