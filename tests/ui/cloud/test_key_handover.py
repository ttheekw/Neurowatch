"""Handing the cloud key to a recorder started at boot (Windows): the app's
side (``neurowatch.cloud.key_handover``) against a fake recorder that checks
what a real one checks (``cloud/link/key_handover.rs``). DPAPI is faked: the
key file holds the "protected" bytes and ``unprotect`` maps them back."""

from __future__ import annotations

import base64
import hashlib
import hmac
import json
import logging
import os
import stat
import sys
from pathlib import Path
from typing import Any

import pytest

from neurowatch.cloud import key_handover
from neurowatch.cloud.key_handover import (
    FILE_PREFIX,
    HANDED_OVER,
    METHOD,
    NO_KEY,
    NO_STATE,
    NOT_NEEDED,
    PUBLIC_KEY_FILE,
    REFUSED,
    UNAVAILABLE,
    UNTRUSTED,
    CloudFiles,
    KeyHandoverPoll,
    client_proof,
    hand_over,
    public_key_line,
    recorder_proof,
    save_public_key,
)

NODE = "6f2c1f0e-1111-4222-8333-944455556666"
SEED = bytes([42]) * 32
SEALED = b"dpapi blob for the seed"
#: ``node.pub`` for ``SEED``; the recorder's tests (``key_handover.rs``)
#: check the same vector against the line the recorder writes.
SEED_PUBLIC_LINE = b"GX9rI-FshTLGq8g4-s1ep4m-DHaykgM0A5v6iz02jWE\n"
ENDPOINT = "tcp:127.0.0.1:7676"


def _state(phase: str = "linked", node_id: str = NODE) -> str:
    return json.dumps(
        {
            "status": {
                "phase": phase,
                "endpoint": "https://cloud.invalid",
                "tenant_id": "tenant",
                "node_id": node_id,
                "auth_epoch": 1,
                "last_check_in": None,
            },
            "pending": None,
        }
    )


@pytest.fixture
def files(tmp_path: Path) -> CloudFiles:
    cloud_dir = tmp_path / "config" / "cloud-node"
    cloud_dir.mkdir(parents=True)
    (cloud_dir / "node.key").write_bytes(SEALED)
    (cloud_dir / "cloud-state.json").write_text(_state(), encoding="utf-8")
    # As the recorder saved it when it last opened the key file itself.
    (cloud_dir / PUBLIC_KEY_FILE).write_bytes(SEED_PUBLIC_LINE)
    return CloudFiles(cloud_dir=cloud_dir, proof_dir=tmp_path / "local" / "neurowatch")


def unprotect(blob: bytes) -> bytes | None:
    return SEED if blob == SEALED else None


class Recorder:
    """A recorder waiting for its key, checking a handover the way the real
    one does (against ``node.pub``: without one it refuses at ``prove``
    unless the app says it saves it, and refuses the key while it is still
    missing); or, with ``genuine=False``, another account's program on the
    port, which cannot read this user's nonce file."""

    def __init__(self, files: CloudFiles, *, needed: bool = True, genuine: bool = True) -> None:
        self.files = files
        self.needed = needed
        self.node_id = NODE
        self.genuine = genuine
        self.public_at_prove: list[bool] = []
        self.calls: list[dict[str, Any]] = []
        self.nonces: dict[str, bytes] = {}
        self.seen_nonces: list[bytes] = []
        self.nonce_file_modes: list[int] = []
        self.key: bytes | None = None

    def __call__(self, method: str, params: dict[str, Any], *, endpoint: str, timeout: float):
        assert method == METHOD and endpoint == ENDPOINT and timeout <= 5.0
        self.calls.append(dict(params))
        step = params["step"]
        if step == "query":
            return {"needed": self.needed}
        if step == "prove":
            if not self.needed:
                return {"needed": False}
            challenge = params["id"]
            public = self.files.cloud_dir / PUBLIC_KEY_FILE
            self.public_at_prove.append(public.exists())
            if not public.exists() and params.get("saves_public_key") is not True:
                return None  # an error answer: it cannot check a key yet
            if not self.genuine:
                return {"needed": True, "proof": "00" * 32}
            path = self.files.proof_dir / f"{FILE_PREFIX}{challenge}"
            self.nonce_file_modes.append(stat.S_IMODE(path.stat().st_mode))
            nonce = bytes.fromhex(path.read_text(encoding="ascii"))
            path.unlink()
            self.nonces[challenge] = nonce
            self.seen_nonces.append(nonce)
            return {"needed": True, "proof": recorder_proof(nonce, challenge)}
        if step == "key":
            nonce = self.nonces.pop(params["id"])
            expected = client_proof(
                nonce, params["id"], params["node_id"], params["key_file_sha256"], params["seed"]
            )
            stored = (self.files.cloud_dir / "node.key").read_bytes()
            if (
                hmac.compare_digest(params["proof"], expected)
                and params["node_id"] == self.node_id
                and params["key_file_sha256"] == hashlib.sha256(stored).hexdigest()
                and self._saved_public_line() == public_key_line(bytes.fromhex(params["seed"]))
            ):
                self.key = bytes.fromhex(params["seed"])
                self.needed = False
                return {"accepted": True}
            return None  # an error answer: probe.request gives None
        raise AssertionError(step)

    def _saved_public_line(self) -> bytes | None:
        try:
            return (self.files.cloud_dir / PUBLIC_KEY_FILE).read_bytes()
        except OSError:
            return None

    def steps(self) -> list[str]:
        return [call["step"] for call in self.calls]


def test_a_waiting_recorder_gets_the_key_decrypted_from_its_own_key_file(files) -> None:
    recorder = Recorder(files)
    assert hand_over(recorder, ENDPOINT, files, unprotect) == HANDED_OVER
    assert recorder.steps() == ["query", "prove", "key"]
    assert recorder.key == SEED
    key_call = recorder.calls[-1]
    assert set(key_call) == {"step", "id", "node_id", "key_file_sha256", "seed", "proof"}
    assert key_call["key_file_sha256"] == hashlib.sha256(SEALED).hexdigest()
    # The nonce file was private and is gone; nothing else was written.
    if os.name == "posix":
        assert recorder.nonce_file_modes == [0o600]
    assert list(files.proof_dir.iterdir()) == []
    assert sorted(path.name for path in files.cloud_dir.iterdir()) == [
        "cloud-state.json",
        "node.key",
        "node.pub",
    ]
    assert (files.cloud_dir / PUBLIC_KEY_FILE).read_bytes() == SEED_PUBLIC_LINE
    assert "saves_public_key" not in recorder.calls[1], "one is saved already"
    # Has its key now: the next attempt stops at the question.
    assert hand_over(recorder, ENDPOINT, files, unprotect) == NOT_NEEDED


@pytest.mark.parametrize("answer", [None, {}, {"needed": False}, {"needed": "yes"}, []])
def test_nothing_happens_unless_the_recorder_waits_for_a_key(files, answer) -> None:
    calls: list[str] = []

    def request(method: str, params: dict[str, Any], **_: Any) -> Any:
        calls.append(params["step"])
        return answer

    def never(_: bytes) -> bytes | None:
        raise AssertionError("nothing is decrypted")

    # None: an older recorder (method not found) or none running.
    assert hand_over(request, ENDPOINT, files, never) == NOT_NEEDED
    assert calls == ["query"]
    assert not files.proof_dir.exists()


@pytest.mark.parametrize(
    "phase", [None, "unlinked", "awaiting_claim", "awaiting_local_confirmation"]
)
def test_a_recorder_that_is_not_linked_gets_its_key_too(files, phase) -> None:
    # Settings > Cloud can then link it without a restart. An empty node id
    # says that no link goes with the key.
    state_file = files.cloud_dir / "cloud-state.json"
    if phase is None:
        state_file.unlink()
    else:
        state_file.write_text(_state(phase), encoding="utf-8")
    recorder = Recorder(files)
    recorder.node_id = ""
    assert hand_over(recorder, ENDPOINT, files, unprotect) == HANDED_OVER
    assert recorder.calls[-1]["node_id"] == ""
    assert recorder.key == SEED


def test_an_unreadable_state_or_a_missing_key_file_hands_nothing_over(files) -> None:
    (files.cloud_dir / "node.key").unlink()
    recorder = Recorder(files)
    assert hand_over(recorder, ENDPOINT, files, unprotect) == NO_KEY
    (files.cloud_dir / "cloud-state.json").write_text("not json", encoding="utf-8")
    assert hand_over(recorder, ENDPOINT, files, unprotect) == NO_STATE
    assert recorder.steps() == ["query", "query"]


def test_another_accounts_program_on_the_port_gets_nothing(files) -> None:
    decrypted: list[bytes] = []

    def watching(blob: bytes) -> bytes | None:
        decrypted.append(blob)
        return unprotect(blob)

    impostor = Recorder(files, genuine=False)
    assert hand_over(impostor, ENDPOINT, files, watching) == UNTRUSTED
    assert impostor.steps() == ["query", "prove"]
    assert decrypted == [], "nothing is decrypted before the recorder proved itself"
    assert all("seed" not in call for call in impostor.calls)
    assert list(files.proof_dir.iterdir()) == [], "the nonce file is removed"


@pytest.mark.parametrize("proof", [None, 7, "", "é" * 64])
def test_a_malformed_recorder_proof_is_untrusted(files, proof) -> None:
    def request(method: str, params: dict[str, Any], **_: Any) -> Any:
        return {"needed": True, "proof": proof} if params["step"] == "prove" else {"needed": True}

    assert hand_over(request, ENDPOINT, files, unprotect) == UNTRUSTED


def test_a_key_windows_will_not_decrypt_is_not_sent(files) -> None:
    recorder = Recorder(files)
    assert hand_over(recorder, ENDPOINT, files, lambda blob: None) == UNAVAILABLE
    assert hand_over(recorder, ENDPOINT, files, lambda blob: b"short") == UNAVAILABLE
    assert "key" not in recorder.steps()


def test_a_refused_key_is_reported(files) -> None:
    recorder = Recorder(files)
    # The key file changed under the app (another link's key): the recorder
    # refuses the digest.
    original = files.cloud_dir / "node.key"

    def swapped(blob: bytes) -> bytes | None:
        original.write_bytes(b"another blob")
        return unprotect(blob)

    assert hand_over(recorder, ENDPOINT, files, swapped) == REFUSED
    assert recorder.key is None


def test_a_key_that_is_not_the_recorders_own_is_refused_and_the_right_one_taken_next(
    files,
) -> None:
    # The key file decrypts to a key whose public half is not the one the
    # recorder saved: it refuses and goes on waiting; the right key works.
    recorder = Recorder(files)
    assert hand_over(recorder, ENDPOINT, files, lambda blob: bytes([43]) * 32) == REFUSED
    assert recorder.key is None and recorder.needed
    assert hand_over(recorder, ENDPOINT, files, unprotect) == HANDED_OVER
    assert recorder.key == SEED


def test_without_a_public_key_an_older_app_is_refused_before_decrypting(files) -> None:
    def never(_: bytes) -> bytes | None:
        raise AssertionError("nothing is decrypted")

    # An older app (no saves_public_key) and no node.pub: refused at prove.
    (files.cloud_dir / PUBLIC_KEY_FILE).unlink()
    recorder = Recorder(files)

    def older_app(method: str, params: dict[str, Any], **kwargs: Any) -> Any:
        return recorder(
            method, {k: v for k, v in params.items() if k != "saves_public_key"}, **kwargs
        )

    assert hand_over(older_app, ENDPOINT, files, never) == NOT_NEEDED
    assert recorder.steps() == ["query", "prove"]
    assert list(files.proof_dir.iterdir()) == [], "the nonce file is removed"
    assert not (files.cloud_dir / PUBLIC_KEY_FILE).exists()


def test_the_app_saves_the_public_key_from_the_key_it_decrypted_when_none_is_saved(
    files,
) -> None:
    # Record from boot with a key file from an older version: the recorder
    # never opened it itself, so there is no node.pub.
    public = files.cloud_dir / PUBLIC_KEY_FILE
    public.unlink()
    recorder = Recorder(files)
    seen: list[tuple[list[str], bool]] = []

    def watching(blob: bytes) -> bytes | None:
        seen.append((recorder.steps(), public.exists()))
        return unprotect(blob)

    assert hand_over(recorder, ENDPOINT, files, watching) == HANDED_OVER
    # Decrypted only after the recorder proved itself; saved after that.
    assert seen == [(["query", "prove"], False)]
    assert recorder.calls[1]["saves_public_key"] is True
    assert recorder.public_at_prove == [False]
    assert recorder.key == SEED
    assert public.read_bytes() == SEED_PUBLIC_LINE
    if os.name == "posix":
        assert stat.S_IMODE(public.stat().st_mode) == 0o600
        assert public.stat().st_nlink == 1
    assert sorted(path.name for path in files.cloud_dir.iterdir()) == [
        "cloud-state.json",
        "node.key",
        "node.pub",
    ], "no temporary file is left"


def test_an_existing_public_key_is_never_replaced(files) -> None:
    # node.pub names another key (the key file changed since): the app
    # leaves it, and the recorder refuses the key.
    public = files.cloud_dir / PUBLIC_KEY_FILE
    other = public_key_line(bytes([43]) * 32)
    public.write_bytes(other)
    before = public.stat()
    recorder = Recorder(files)
    assert hand_over(recorder, ENDPOINT, files, unprotect) == REFUSED
    assert "saves_public_key" not in recorder.calls[1]
    assert recorder.key is None and recorder.needed
    assert save_public_key(files.cloud_dir, SEED) is False
    assert public.read_bytes() == other
    assert public.stat().st_ino == before.st_ino


def test_a_public_key_saved_meanwhile_is_not_replaced(files) -> None:
    # Missing when the app looked, saved by the other app (tray or window)
    # before this one got to it: left as it is.
    public = files.cloud_dir / PUBLIC_KEY_FILE
    public.unlink()
    other = public_key_line(bytes([43]) * 32)

    def meanwhile(blob: bytes) -> bytes | None:
        public.write_bytes(other)
        return unprotect(blob)

    recorder = Recorder(files)
    assert hand_over(recorder, ENDPOINT, files, meanwhile) == REFUSED
    assert public.read_bytes() == other


@pytest.mark.skipif(os.name != "posix", reason="symbolic links")
def test_a_link_named_like_the_public_key_is_not_followed(files, tmp_path) -> None:
    public = files.cloud_dir / PUBLIC_KEY_FILE
    public.unlink()
    target = tmp_path / "elsewhere"
    public.symlink_to(target)
    recorder = Recorder(files)
    assert hand_over(recorder, ENDPOINT, files, unprotect) == NOT_NEEDED
    assert "saves_public_key" not in recorder.calls[1]
    assert save_public_key(files.cloud_dir, SEED) is False
    assert public.is_symlink() and not target.exists()


def test_nothing_is_saved_for_a_program_that_does_not_prove_itself(files) -> None:
    public = files.cloud_dir / PUBLIC_KEY_FILE
    public.unlink()
    impostor = Recorder(files, genuine=False)
    assert hand_over(impostor, ENDPOINT, files, unprotect) == UNTRUSTED
    assert not public.exists()


def test_a_public_key_that_cannot_be_saved_sends_no_key(files, monkeypatch) -> None:
    public = files.cloud_dir / PUBLIC_KEY_FILE
    public.unlink()

    def refused_link(*_: Any) -> None:
        raise PermissionError("denied")

    monkeypatch.setattr(key_handover.os, "link", refused_link)
    recorder = Recorder(files)
    assert hand_over(recorder, ENDPOINT, files, unprotect) == UNAVAILABLE
    assert "key" not in recorder.steps()
    assert sorted(path.name for path in files.cloud_dir.iterdir()) == [
        "cloud-state.json",
        "node.key",
    ], "no file is left"


def test_the_public_key_line_is_the_recorders() -> None:
    # The same vector as the recorder's key_handover.rs tests.
    assert public_key_line(SEED) == SEED_PUBLIC_LINE
    # RFC 8032, section 7.1, test 1.
    seed = bytes.fromhex("9d61b19deffd5a60ba844af492ec2cc44449c5697b326919703bac031cae7f60")
    public = bytes.fromhex("d75a980182b10ab7d54bfed3c964073a0ee172f3daa62325af021a68f707511a")
    expected = base64.urlsafe_b64encode(public).rstrip(b"=") + b"\n"
    assert public_key_line(bytearray(seed)) == expected


@pytest.mark.parametrize("outcome", ["accepted", "refused", "failed", "short"])
def test_the_decrypted_key_is_overwritten_once_it_is_sent(files, outcome) -> None:
    buffers: list[bytearray] = []

    def opened(blob: bytes) -> bytearray | None:
        buffer = bytearray(SEED if outcome != "short" else SEED[:31])
        buffers.append(buffer)
        return buffer

    recorder = Recorder(files)
    if outcome == "refused":
        (files.cloud_dir / PUBLIC_KEY_FILE).write_bytes(public_key_line(bytes([43]) * 32))
    if outcome == "failed":
        original = recorder.__call__

        def request(method: str, params: dict[str, Any], **kwargs: Any) -> Any:
            if params["step"] == "key":
                raise OSError("connection reset")
            return original(method, params, **kwargs)

        with pytest.raises(OSError):
            hand_over(request, ENDPOINT, files, opened)
    else:
        expected = {"accepted": HANDED_OVER, "refused": REFUSED, "short": UNAVAILABLE}[outcome]
        assert hand_over(recorder, ENDPOINT, files, opened) == expected
    assert len(buffers) == 1
    assert buffers[0] == bytearray(len(buffers[0])), "every byte is zero"
    if outcome == "accepted":
        assert recorder.key == SEED


def test_a_key_another_app_handed_over_first_is_not_reported_as_refused(files) -> None:
    # The tray and the window both try; the recorder ignores the second key.
    recorder = Recorder(files)
    original = recorder.__call__

    def second(method: str, params: dict[str, Any], **kwargs: Any) -> Any:
        if params["step"] == "key":
            return {"needed": False, "accepted": False}
        return original(method, params, **kwargs)

    assert hand_over(second, ENDPOINT, files, unprotect) == NOT_NEEDED


def test_the_nonce_file_is_removed_when_the_request_fails(files) -> None:
    def request(method: str, params: dict[str, Any], **_: Any) -> Any:
        if params["step"] == "prove":
            raise OSError("connection reset")
        return {"needed": True}

    with pytest.raises(OSError):
        hand_over(request, ENDPOINT, files, unprotect)
    assert list(files.proof_dir.iterdir()) == []


def test_the_proofs_match_the_recorders() -> None:
    # The same vector as `the_proofs_match_the_apps` in key_handover.rs.
    nonce = bytes(range(32))
    challenge = "0123456789abcdef0123456789abcdef"
    assert (
        recorder_proof(nonce, challenge)
        == "2c58e459bf619b49af0c8c528d58f450df777c0685cbdf05a7f67d58179679f2"
    )
    assert (
        client_proof(nonce, challenge, NODE, hashlib.sha256(b"blob").hexdigest(), "2a" * 32)
        == "2a9b6d4700b97e4ca123c8a661594b271afaa804c330cc6d7889268641f6b9c1"
    )


def test_the_poll_does_nothing_off_windows() -> None:
    def never(request: Any, endpoint: str) -> str:
        raise AssertionError("no attempt off Windows")

    poll = KeyHandoverPoll(request=lambda *a, **k: None, windows=False, run=never)
    assert poll.maybe(ENDPOINT) is None


def test_the_poll_asks_at_most_every_half_minute_and_never_raises(caplog) -> None:
    now = [100.0]
    runs: list[str] = []
    outcomes = iter([NOT_NEEDED, HANDED_OVER])

    def run(request: Any, endpoint: str) -> str:
        runs.append(endpoint)
        return next(outcomes)

    poll = KeyHandoverPoll(
        request=lambda *a, **k: None, windows=True, clock=lambda: now[0], run=run
    )
    assert poll.maybe(ENDPOINT) == NOT_NEEDED
    now[0] += 29.0
    assert poll.maybe(ENDPOINT) is None
    now[0] += 1.0
    with caplog.at_level(logging.INFO, logger=key_handover.__name__):
        assert poll.maybe(ENDPOINT) == HANDED_OVER
    assert runs == [ENDPOINT, ENDPOINT]
    assert "Handed NeuroWatch Cloud's key" in caplog.text

    def broken(request: Any, endpoint: str) -> str:
        raise ValueError("secret-looking detail")

    failing = KeyHandoverPoll(request=lambda *a, **k: None, windows=True, run=broken)
    with caplog.at_level(logging.WARNING, logger=key_handover.__name__):
        assert failing.maybe(ENDPOINT) is None
    assert "ValueError" in caplog.text
    assert "secret-looking detail" not in caplog.text


def test_nothing_secret_is_logged(files, caplog) -> None:
    recorder = Recorder(files)
    impostor = Recorder(files, genuine=False)
    with caplog.at_level(logging.DEBUG):
        for target in (impostor, recorder):
            poll = KeyHandoverPoll(
                request=target,
                windows=True,
                run=lambda request, endpoint: hand_over(request, endpoint, files, unprotect),
            )
            poll.maybe(ENDPOINT)
    assert recorder.key == SEED
    assert "could not prove" in caplog.text
    nonces = [nonce.hex() for nonce in recorder.seen_nonces]
    assert nonces
    for secret in [SEED.hex(), *nonces, *(c.get("proof", "") for c in recorder.calls)]:
        if secret:
            assert secret not in caplog.text


def test_files_follow_the_recorders_folders(monkeypatch, tmp_path) -> None:
    monkeypatch.setenv("NW_CONFIG", str(tmp_path / "custom" / "config.json"))
    assert key_handover.config_dir() == tmp_path / "custom"
    monkeypatch.delenv("NW_CONFIG")
    if sys.platform == "win32":
        monkeypatch.setenv("APPDATA", str(tmp_path / "roaming"))
        monkeypatch.setenv("LOCALAPPDATA", str(tmp_path / "local"))
        files = CloudFiles.default()
        assert files.cloud_dir == tmp_path / "roaming" / "neurowatch" / "cloud-node"
    else:
        monkeypatch.setenv("XDG_CONFIG_HOME", str(tmp_path / "config"))
        monkeypatch.setenv("XDG_DATA_HOME", str(tmp_path / "local"))
        files = CloudFiles.default()
        assert files.cloud_dir == tmp_path / "config" / "neurowatch" / "cloud-node"
    # The IPC token's folder (ipc/token.rs, ipc/auth.py).
    assert files.proof_dir == tmp_path / "local" / "neurowatch"


@pytest.mark.skipif(sys.platform == "win32", reason="DPAPI exists there")
def test_dpapi_is_not_used_off_windows() -> None:
    assert key_handover.dpapi_unprotect(SEALED) is None


def test_the_tray_hands_over_only_while_the_recorder_runs(qapp, monkeypatch) -> None:
    from neurowatch import tray
    from neurowatch.tray import ServiceStatus, TrayApp

    asked: list[str] = []
    running = [False]
    monkeypatch.setattr(tray, "read_status", lambda: ServiceStatus(running=running[0]))
    monkeypatch.setattr(tray, "service_endpoint", lambda: ENDPOINT)
    app = TrayApp(controller=object(), ensure_service=False)  # type: ignore[arg-type]
    try:
        monkeypatch.setattr(app._key_handover, "maybe", lambda endpoint: asked.append(endpoint))
        assert app._read_status().running is False
        assert asked == []
        running[0] = True
        assert app._read_status().running is True
        assert asked == [ENDPOINT]
    finally:
        app.shutdown()


def test_the_cloud_light_tries_a_handover_before_each_status(qtbot, monkeypatch) -> None:
    from neurowatch.cloud import desktop

    order: list[str] = []

    class _FakePoll:
        def maybe(self, endpoint: str) -> None:
            order.append(f"handover {endpoint}")

    class _FakeClient:
        def __init__(self, endpoint: str | None = None) -> None:
            pass

        def call(self, method: str, params: Any = None) -> dict:
            order.append(method)
            return {"phase": "unlinked"}

    monkeypatch.setattr(desktop, "KeyHandoverPoll", _FakePoll)
    monkeypatch.setattr(desktop, "SyncIpcClient", _FakeClient)
    worker = desktop._CloudPoll(ENDPOINT)
    with qtbot.waitSignal(worker.polled, timeout=3000):
        worker.start()
    worker.requestInterruption()
    worker.wait()
    assert order[:2] == [f"handover {ENDPOINT}", "cloud.status"]
