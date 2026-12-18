"""Windows: the one cloud key file, locked to the user or to the computer
(``neurowatch.cloud.key_lock``), with a stand-in for DPAPI."""

from __future__ import annotations

import sys
from pathlib import Path

import pytest

from neurowatch.cloud import key_lock
from neurowatch.cloud.key_lock import COMPUTER, CloudKeyLock, Opened

SEED = bytes(range(32))


class FakeDpapi:
    """ "Encrypts" with a label; the user's data opens only while signed in."""

    def __init__(self, *, signed_in: bool = True) -> None:
        self.signed_in = signed_in
        self.broken = False

    def protect(self, secret: bytes, *, computer: bool) -> bytes | None:
        if self.broken:
            return b"C" + bytes(len(secret)) if computer else b"U" + bytes(len(secret))
        return (b"C" if computer else b"U") + secret[::-1]

    def unprotect(self, blob: bytes) -> Opened | None:
        if blob[:1] == b"C":
            return Opened(blob[:0:-1], COMPUTER)
        if blob[:1] == b"U" and self.signed_in:
            return Opened(blob[:0:-1], "")
        return None


@pytest.fixture
def key(tmp_path) -> Path:
    path = tmp_path / "cloud-node" / "node.key"
    path.parent.mkdir()
    path.write_bytes(b"U" + SEED[::-1])
    return path


def _lock(key: Path, dpapi: FakeDpapi | None = None, **kwargs) -> CloudKeyLock:
    return CloudKeyLock(
        key,
        dpapi or FakeDpapi(),
        restrict=kwargs.pop("restrict", lambda _path: True),
        sleep=lambda _s: None,
    )


def _only_the_key(key: Path) -> bool:
    return [p.name for p in key.parent.iterdir()] == ["node.key"]


def test_the_same_key_is_locked_to_the_computer_and_back(key) -> None:
    lock = _lock(key)
    before = key.read_bytes()
    assert not lock.on_computer()

    assert lock.set(True) is None
    assert lock.on_computer() and _only_the_key(key), "one file, in its place"
    # What the option is for: it opens with nobody signed in.
    opened = FakeDpapi(signed_in=False).unprotect(key.read_bytes())
    assert opened is not None and opened.secret == SEED

    assert lock.set(False) is None
    assert not lock.on_computer() and _only_the_key(key)
    assert key.read_bytes() == before
    assert FakeDpapi(signed_in=False).unprotect(key.read_bytes()) is None


def test_nothing_is_written_when_it_is_locked_that_way_already(key, monkeypatch) -> None:
    lock = _lock(key)
    lock.set(True)
    monkeypatch.setattr(
        key_lock.os, "replace", lambda *_a: pytest.fail("the key file was replaced")
    )
    assert lock.set(True) is None


def test_the_key_is_private_before_it_is_written(key) -> None:
    seen: list[bytes] = []

    def restrict(path: Path) -> bool:
        seen.append(path.read_bytes())
        return True

    assert _lock(key, restrict=restrict).set(True) is None
    assert seen == [b""]
    # The user's own lock needs no more than the folder's access.
    assert _lock(key, restrict=restrict).set(False) is None
    assert len(seen) == 1


def test_any_failure_leaves_the_old_key_as_it_was(key, monkeypatch) -> None:
    before = key.read_bytes()

    def unchanged(problem: str | None, words: str) -> None:
        assert problem is not None and words in problem
        assert key.read_bytes() == before and _only_the_key(key)

    unchanged(_lock(key, restrict=lambda _p: False).set(True), "private")
    broken = FakeDpapi()
    broken.broken = True
    unchanged(_lock(key, broken).set(True), "could not be opened again")

    held: list[int] = []

    def replace(*_args) -> None:
        held.append(1)
        raise PermissionError(13, "in use")

    monkeypatch.setattr(key_lock.os, "replace", replace)
    unchanged(_lock(key).set(True), "could not be saved")
    assert len(held) == key_lock._REPLACE_ATTEMPTS, "tried again while in use"


def test_a_key_file_in_use_for_a_moment_is_waited_for(key, monkeypatch) -> None:
    real, calls = key_lock.os.replace, []

    def replace(*args) -> None:
        calls.append(1)
        if len(calls) < 3:
            raise PermissionError(13, "in use")
        real(*args)

    monkeypatch.setattr(key_lock.os, "replace", replace)
    assert _lock(key).set(True) is None
    assert _lock(key).on_computer()


def test_a_key_replaced_meanwhile_is_not_overwritten(key) -> None:
    other = b"U" + bytes(32)

    def restrict(_path: Path) -> bool:
        key.write_bytes(other)
        return True

    problem = _lock(key, restrict=restrict).set(True)
    assert problem is not None and "changed" in problem
    assert key.read_bytes() == other and _only_the_key(key)


def test_no_key_or_one_windows_will_not_open(key) -> None:
    signed_out = _lock(key, FakeDpapi(signed_in=False))
    assert "did not open" in (signed_out.set(True) or "")
    assert signed_out.set(False) is None, "locked to the user already"
    key.unlink()
    assert "no cloud key yet" in (_lock(key).set(True) or "")
    assert _lock(key).set(False) is None
    assert not _lock(key).on_computer()
    assert not key.exists()


@pytest.mark.skipif(sys.platform == "win32", reason="not on Windows")
def test_off_windows_nothing_is_touched(key) -> None:
    before = key.read_bytes()
    lock = CloudKeyLock(key)
    assert lock.set(True) is not None and lock.set(False) is None
    assert key.read_bytes() == before


@pytest.mark.skipif(sys.platform != "win32", reason="needs Windows (DPAPI)")
def test_windows_locks_the_key_to_the_computer_and_back(key) -> None:
    dpapi = key_lock.WindowsProtector()
    sealed = dpapi.protect(SEED, computer=False)
    assert sealed is not None and SEED not in sealed
    key.write_bytes(sealed)
    lock = CloudKeyLock(key)
    assert not lock.on_computer()
    assert lock.set(True) is None and lock.on_computer()
    assert SEED not in key.read_bytes()
    assert dpapi.unprotect(key.read_bytes()) == Opened(SEED, COMPUTER)
    assert lock.set(False) is None and not lock.on_computer()
    assert dpapi.unprotect(key.read_bytes()) == Opened(SEED, "")
