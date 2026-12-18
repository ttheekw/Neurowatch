"""Hand NeuroWatch Cloud's key to a recorder that started without it.

On Windows the cloud link's key (``<config dir>/cloud-node/node.key``) is
encrypted for the user with DPAPI. A recorder started when Windows starts
("Record from boot": a Task Scheduler task that runs as the user without
their password) cannot decrypt it, so it records but cannot reach NeuroWatch
Cloud. Once the user signs in, the tray or the window (running in their
session, where DPAPI works) hands the key over through the recorder's
``cloud.key_handover`` method (see ``cloud/link/key_handover.rs``):

1. ``query``: does the recorder wait for a key?
2. ``prove``: this app writes a fresh nonce to a file in its private folder
   (the IPC token's, ``%LOCALAPPDATA%\\neurowatch``); the recorder reads it
   and answers with an HMAC of it. Only a process of this Windows account can
   read that file, so nothing is decrypted or sent to anything else that
   listens on the recorder's port.
3. ``key``: the key decrypted from ``node.key``, the file's SHA-256 (so the
   recorder knows it is the key it would have read), the link's node id
   (empty when the recorder is not linked: it needs its key to be linked from
   Settings), and an HMAC of all of them with the nonce.

The key is never written anywhere or logged. Nothing happens off Windows or
when the recorder does not ask. No Qt: this runs
on the tray's and the cloud light's worker threads.
"""

from __future__ import annotations

import hashlib
import hmac
import json
import logging
import os
import secrets
import sys
import time
from collections.abc import Callable
from dataclasses import dataclass
from pathlib import Path
from typing import Any

from neurowatch.ipc.auth import data_local_dir

logger = logging.getLogger(__name__)

METHOD = "cloud.key_handover"
#: The nonce file's name before the challenge id.
FILE_PREFIX = "key-handover-"
#: Domain of the proofs, shared with the recorder.
_LABEL = b"neurowatch key handover v1"
#: The DPAPI entropy the recorder protects the key with (``dpapi.rs``).
_ENTROPY = b"NeuroWatch cloud node key v1"
_CRYPTPROTECT_UI_FORBIDDEN = 0x1
#: How often a running app asks the recorder whether it waits for a key.
RETRY_S = 30.0

#: Outcomes of :func:`hand_over`.
NOT_NEEDED = "not_needed"
NO_STATE = "no_state"
NO_KEY = "no_key"
UNTRUSTED = "untrusted"
UNAVAILABLE = "unavailable"
REFUSED = "refused"
HANDED_OVER = "handed_over"

#: ``probe.request``: the result of one call, or None on any error.
Request = Callable[..., Any]
#: Decrypts the key file's contents; None when it cannot.
Unprotect = Callable[[bytes], bytes | None]


def config_dir() -> Path:
    """The recorder's configuration folder (``runtime.rs config_path``)."""
    override = os.environ.get("NW_CONFIG")
    if override:
        return Path(override).parent
    if sys.platform == "win32":
        base = os.environ.get("APPDATA") or os.path.expanduser("~/AppData/Roaming")
    else:
        base = os.environ.get("XDG_CONFIG_HOME") or os.path.expanduser("~/.config")
    return Path(base) / "neurowatch"


@dataclass(frozen=True)
class CloudFiles:
    """Where the cloud node keeps its key and state, and where this app
    writes its nonce."""

    cloud_dir: Path
    proof_dir: Path

    @classmethod
    def default(cls) -> CloudFiles:
        return cls(
            cloud_dir=config_dir() / "cloud-node",
            proof_dir=data_local_dir() / "neurowatch",
        )


def _mac(nonce: bytes, role: bytes, fields: list[str]) -> str:
    message = _LABEL + b"\0" + role + b"".join(b"\0" + field.encode() for field in fields)
    return hmac.new(nonce, message, hashlib.sha256).hexdigest()


def recorder_proof(nonce: bytes, challenge: str) -> str:
    """What a genuine recorder answers to ``prove``."""
    return _mac(nonce, b"recorder", [challenge])


def client_proof(nonce: bytes, challenge: str, node_id: str, digest: str, seed_hex: str) -> str:
    """What this app sends with the key."""
    return _mac(nonce, b"client", [challenge, node_id, digest, seed_hex])


def linked_node(cloud_dir: Path) -> str | None:
    """The node id of the saved link; empty without a complete (``linked``)
    one, None when the state cannot be read (``mod.rs saved_link``)."""
    try:
        state = json.loads((cloud_dir / "cloud-state.json").read_text(encoding="utf-8"))
    except FileNotFoundError:
        return ""  # never linked
    except (OSError, ValueError):
        return None
    status = state.get("status") if isinstance(state, dict) else None
    if not isinstance(status, dict):
        return None
    node_id = status.get("node_id") if status.get("phase") == "linked" else None
    return node_id if isinstance(node_id, str) else ""


def dpapi_unprotect(blob: bytes) -> bytes | None:
    """The key file decrypted for this Windows user; None when Windows will
    not (another user's or a damaged file, or no DPAPI here)."""
    if sys.platform != "win32":
        return None
    import ctypes
    from ctypes import wintypes

    class DataBlob(ctypes.Structure):
        _fields_ = [("cbData", wintypes.DWORD), ("pbData", ctypes.POINTER(ctypes.c_ubyte))]

    def blob_of(data: bytes) -> tuple[DataBlob, Any]:
        buffer = ctypes.create_string_buffer(data, len(data))
        pointer = ctypes.cast(buffer, ctypes.POINTER(ctypes.c_ubyte))
        return DataBlob(len(data), pointer), buffer

    crypt32 = ctypes.WinDLL("crypt32", use_last_error=True)  # type: ignore[attr-defined,unused-ignore]
    kernel32 = ctypes.WinDLL("kernel32", use_last_error=True)  # type: ignore[attr-defined,unused-ignore]
    crypt32.CryptUnprotectData.argtypes = [
        ctypes.POINTER(DataBlob),
        ctypes.c_void_p,
        ctypes.POINTER(DataBlob),
        ctypes.c_void_p,
        ctypes.c_void_p,
        wintypes.DWORD,
        ctypes.POINTER(DataBlob),
    ]
    crypt32.CryptUnprotectData.restype = wintypes.BOOL
    kernel32.LocalFree.argtypes = [ctypes.c_void_p]
    kernel32.LocalFree.restype = ctypes.c_void_p
    sealed, _sealed_buffer = blob_of(blob)
    entropy, _entropy_buffer = blob_of(_ENTROPY)
    output = DataBlob()
    if not crypt32.CryptUnprotectData(
        ctypes.byref(sealed),
        None,
        ctypes.byref(entropy),
        None,
        None,
        _CRYPTPROTECT_UI_FORBIDDEN,
        ctypes.byref(output),
    ):
        return None
    try:
        return ctypes.string_at(output.pbData, output.cbData)
    finally:
        ctypes.memset(output.pbData, 0, output.cbData)
        kernel32.LocalFree(output.pbData)


def _write_private(path: Path, text: str) -> None:
    """A new file only this user can read (0600; on Windows the folder's
    owner-only access is inherited)."""
    path.parent.mkdir(parents=True, exist_ok=True)
    flags = os.O_WRONLY | os.O_CREAT | os.O_EXCL | getattr(os, "O_BINARY", 0)
    descriptor = os.open(path, flags, 0o600)
    with os.fdopen(descriptor, "w", encoding="ascii") as handle:
        handle.write(text)


def _remove(path: Path) -> None:
    try:
        path.unlink()
    except OSError:
        pass  # the recorder deleted it after reading it


def hand_over(
    request: Request,
    endpoint: str,
    files: CloudFiles | None = None,
    unprotect: Unprotect = dpapi_unprotect,
    randbytes: Callable[[int], bytes] = secrets.token_bytes,
) -> str:
    """Hands the cloud key to the recorder at ``endpoint`` when it waits for
    one; returns one of the outcomes above."""
    answer = request(METHOD, {"step": "query"}, endpoint=endpoint, timeout=2.0)
    if not isinstance(answer, dict) or answer.get("needed") is not True:
        return NOT_NEEDED  # has its key, or an older recorder
    files = files or CloudFiles.default()
    node_id = linked_node(files.cloud_dir)
    if node_id is None:
        return NO_STATE
    try:
        stored = (files.cloud_dir / "node.key").read_bytes()
    except OSError:
        return NO_KEY
    nonce = randbytes(32)
    challenge = randbytes(16).hex()
    nonce_file = files.proof_dir / f"{FILE_PREFIX}{challenge}"
    try:
        _write_private(nonce_file, nonce.hex())
    except OSError:
        return UNAVAILABLE
    try:
        proved = request(METHOD, {"step": "prove", "id": challenge}, endpoint=endpoint, timeout=2.0)
    finally:
        _remove(nonce_file)
    if not isinstance(proved, dict) or proved.get("needed") is not True:
        return NOT_NEEDED
    proof = proved.get("proof")
    if not (
        isinstance(proof, str)
        and proof.isascii()
        and hmac.compare_digest(proof, recorder_proof(nonce, challenge))
    ):
        # Not a process of this Windows account: decrypt and send nothing.
        return UNTRUSTED
    seed = unprotect(stored)
    if seed is None or len(seed) != 32:
        return UNAVAILABLE
    seed_hex = seed.hex()
    digest = hashlib.sha256(stored).hexdigest()
    accepted = request(
        METHOD,
        {
            "step": "key",
            "id": challenge,
            "node_id": node_id,
            "key_file_sha256": digest,
            "seed": seed_hex,
            "proof": client_proof(nonce, challenge, node_id, digest, seed_hex),
        },
        endpoint=endpoint,
        timeout=5.0,
    )
    if isinstance(accepted, dict) and accepted.get("accepted") is True:
        return HANDED_OVER
    if isinstance(accepted, dict) and accepted.get("needed") is False:
        return NOT_NEEDED  # the tray or the window handed it over meanwhile
    return REFUSED


def _default_request() -> Request:
    from neurowatch.service import probe

    return probe.request


class KeyHandoverPoll:
    """Asks the recorder now and then (Windows only) and hands the key over
    when it waits for one. Never raises; never blocks longer than its
    requests' timeouts. Call :meth:`maybe` from a worker thread."""

    def __init__(
        self,
        request: Request | None = None,
        *,
        windows: bool | None = None,
        interval_s: float = RETRY_S,
        clock: Callable[[], float] = time.monotonic,
        run: Callable[[Request, str], str] = hand_over,
    ) -> None:
        self._request = request
        self._windows = (sys.platform == "win32") if windows is None else windows
        self._interval_s = interval_s
        self._clock = clock
        self._run = run
        self._last: float | None = None

    def maybe(self, endpoint: str) -> str | None:
        """The outcome of an attempt, or None when none was due."""
        if not self._windows:
            return None
        now = self._clock()
        if self._last is not None and now - self._last < self._interval_s:
            return None
        self._last = now
        request = self._request or _default_request()
        try:
            outcome = self._run(request, endpoint)
        except Exception as error:  # never break the caller's status loop
            logger.warning("Handing the cloud key to the recorder failed: %s", type(error).__name__)
            return None
        if outcome == HANDED_OVER:
            logger.info("Handed NeuroWatch Cloud's key to the recorder started at boot")
        elif outcome == UNTRUSTED:
            logger.warning(
                "The program on the recorder's address could not prove it runs as this "
                "Windows user; the cloud key was not handed over"
            )
        elif outcome in (UNAVAILABLE, REFUSED):
            logger.warning("The recorder started at boot did not get the cloud key (%s)", outcome)
        return outcome
