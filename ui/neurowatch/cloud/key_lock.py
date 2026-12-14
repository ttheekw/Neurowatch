"""Windows: whether NeuroWatch Cloud's key opens before anyone signs in.

The cloud link's key (``<config dir>/cloud-node/node.key``) is one file,
encrypted with Windows' DPAPI. Normally it is locked to the user: Windows
opens it only once they have signed in, so a recorder started when Windows
starts records but reaches NeuroWatch Cloud only after a sign-in. With
Settings → Startup → "Also connect to NeuroWatch Cloud before sign-in" the
same file is locked to this computer instead, which Windows opens at any
time; the file is then readable by this Windows account only. An
administrator of the computer (or someone who takes its unencrypted disk)
could then copy the key: the price of the option, which is off by default.

Only the lock changes: the key, its place and the link stay the same. The
recorder opens either kind the same way (``dpapi.rs`` ``unprotect``; older
versions too), so it needs no setting. How the file is locked is written in
the file itself (DPAPI's description), so what Settings shows is what is.

The new file is written beside the old one, read back and compared before it
takes its place in one step: on any failure the old file stays as it was.

No Qt: this runs on worker threads and in ``neurowatch service``.
"""

from __future__ import annotations

import hmac
import logging
import os
import subprocess
import sys
import time
import uuid
from collections.abc import Callable
from dataclasses import dataclass
from pathlib import Path
from typing import Any, Protocol

from neurowatch.cloud.key_handover import _ENTROPY, config_dir

logger = logging.getLogger(__name__)

#: DPAPI's description of a key locked to this computer (the recorder writes
#: a key locked to the user without one).
COMPUTER = "NeuroWatch cloud node key (this computer)"
_CRYPTPROTECT_UI_FORBIDDEN = 0x1
_CRYPTPROTECT_LOCAL_MACHINE = 0x4
#: Another program (a virus scanner, the recorder starting) may hold the file
#: for a moment when the new one takes its place.
_REPLACE_ATTEMPTS = 20


@dataclass(frozen=True)
class Opened:
    """A key file's contents, decrypted."""

    secret: bytes
    description: str


class Protector(Protocol):
    """DPAPI, or a test's stand-in."""

    def protect(self, secret: bytes, *, computer: bool) -> bytes | None: ...

    def unprotect(self, blob: bytes) -> Opened | None: ...


class WindowsProtector:
    """``CryptProtectData`` / ``CryptUnprotectData``; None on any failure and
    off Windows."""

    def protect(self, secret: bytes, *, computer: bool) -> bytes | None:
        if sys.platform != "win32":
            return None
        flags = _CRYPTPROTECT_UI_FORBIDDEN | (_CRYPTPROTECT_LOCAL_MACHINE if computer else 0)
        result = _crypt(secret, flags, COMPUTER if computer else None)
        return None if result is None else result.secret

    def unprotect(self, blob: bytes) -> Opened | None:
        if sys.platform != "win32":
            return None
        return _crypt(blob, _CRYPTPROTECT_UI_FORBIDDEN, None, decrypt=True)


def _crypt(
    data: bytes, flags: int, description: str | None, *, decrypt: bool = False
) -> Opened | None:
    import ctypes
    from ctypes import wintypes

    class DataBlob(ctypes.Structure):
        _fields_ = [("cbData", wintypes.DWORD), ("pbData", ctypes.c_void_p)]

    crypt32: Any = ctypes.WinDLL("crypt32", use_last_error=True)  # type: ignore[attr-defined,unused-ignore]
    kernel32: Any = ctypes.WinDLL("kernel32", use_last_error=True)  # type: ignore[attr-defined,unused-ignore]
    blob = ctypes.POINTER(DataBlob)
    tail = [blob, ctypes.c_void_p, ctypes.c_void_p, wintypes.DWORD, blob]
    crypt32.CryptProtectData.argtypes = [blob, wintypes.LPCWSTR, *tail]
    crypt32.CryptUnprotectData.argtypes = [blob, ctypes.POINTER(ctypes.c_void_p), *tail]
    crypt32.CryptProtectData.restype = crypt32.CryptUnprotectData.restype = wintypes.BOOL
    kernel32.LocalFree.argtypes = [ctypes.c_void_p]
    kernel32.LocalFree.restype = ctypes.c_void_p

    data_buffer = ctypes.create_string_buffer(data, len(data))
    entropy_buffer = ctypes.create_string_buffer(_ENTROPY, len(_ENTROPY))
    source = DataBlob(len(data), ctypes.cast(data_buffer, ctypes.c_void_p))
    entropy = DataBlob(len(_ENTROPY), ctypes.cast(entropy_buffer, ctypes.c_void_p))
    output = DataBlob()
    found = ctypes.c_void_p()
    rest = (ctypes.byref(entropy), None, None, flags, ctypes.byref(output))
    if decrypt:
        done = crypt32.CryptUnprotectData(ctypes.byref(source), ctypes.byref(found), *rest)
    else:
        done = crypt32.CryptProtectData(ctypes.byref(source), description, *rest)
    if not done:
        return None
    try:
        text = ctypes.wstring_at(found.value) if found.value else ""
        return Opened(ctypes.string_at(output.pbData, output.cbData), text)
    finally:
        ctypes.memset(output.pbData, 0, output.cbData)
        kernel32.LocalFree(output.pbData)
        if found.value:
            kernel32.LocalFree(found)


def only_this_user(path: Path) -> bool:
    """Windows: only this account may open ``path`` (nothing inherited from
    the folder), as for the recorder's access token (``windows_acl.rs``)."""
    if sys.platform != "win32":
        return False
    from neurowatch.service.boot_task import BootTask, BootTaskError

    try:
        sid = BootTask().identity().sid
        result = subprocess.run(
            ["icacls", str(path), "/inheritance:r", "/grant:r", f"*{sid}:F"],
            capture_output=True,
            timeout=30,
            check=False,
            creationflags=subprocess.CREATE_NO_WINDOW,  # type: ignore[attr-defined,unused-ignore]
        )
    except (OSError, subprocess.SubprocessError, BootTaskError):
        return False
    return result.returncode == 0


class CloudKeyLock:
    """How the cloud key file is locked, and changing it."""

    def __init__(
        self,
        path: Path | None = None,
        protector: Protector | None = None,
        restrict: Callable[[Path], bool] = only_this_user,
        sleep: Callable[[float], None] = time.sleep,
    ) -> None:
        self._path = path
        self._protector: Protector = protector or WindowsProtector()
        self._restrict = restrict
        self._sleep = sleep

    @property
    def path(self) -> Path:
        return self._path or config_dir() / "cloud-node" / "node.key"

    def on_computer(self) -> bool:
        """The key file is locked to this computer, not to the user."""
        try:
            opened = self._protector.unprotect(self.path.read_bytes())
        except OSError:
            return False
        return opened is not None and opened.description == COMPUTER

    def set(self, computer: bool) -> str | None:
        """Lock the key to this computer, or back to the user. Returns why it
        could not, in plain words (the file is then as it was)."""
        path = self.path
        try:
            stored = path.read_bytes()
        except FileNotFoundError:
            return "this recorder has no cloud key yet" if computer else None
        except OSError as error:
            return f"the cloud key could not be read ({error.strerror or 'unknown error'})"
        opened = self._protector.unprotect(stored)
        if opened is None or len(opened.secret) != 32:
            # Windows always opens a key locked to the computer, so this one is
            # not: nothing to undo.
            return "Windows did not open the cloud key for this account" if computer else None
        if (opened.description == COMPUTER) == computer:
            return None
        sealed = self._protector.protect(opened.secret, computer=computer)
        if sealed is None:
            return "Windows did not lock the cloud key again"
        temporary = path.with_name(f".node-key-{uuid.uuid4()}.tmp")
        try:
            return self._swap(path, stored, temporary, sealed, opened.secret, computer)
        except OSError as error:
            return f"the cloud key could not be saved ({error.strerror or 'unknown error'})"
        finally:
            try:
                temporary.unlink(missing_ok=True)
            except OSError:
                logger.warning("Could not remove a temporary cloud key file")

    def _swap(
        self,
        path: Path,
        stored: bytes,
        temporary: Path,
        sealed: bytes,
        secret: bytes,
        computer: bool,
    ) -> str | None:
        flags = os.O_WRONLY | os.O_CREAT | os.O_EXCL | getattr(os, "O_BINARY", 0)
        os.close(os.open(temporary, flags, 0o600))
        # Before the key is in it: a key any program here can decrypt must not
        # be readable by the computer's other accounts, wherever the folder is.
        if computer and not self._restrict(temporary):
            return "Windows did not make the cloud key private to this account"
        with open(temporary, "r+b") as file:
            file.write(sealed)
            file.flush()
            os.fsync(file.fileno())
        check = self._protector.unprotect(temporary.read_bytes())
        if (
            check is None
            or not hmac.compare_digest(check.secret, secret)
            or (check.description == COMPUTER) != computer
        ):
            return "the newly locked cloud key could not be opened again"
        if path.read_bytes() != stored:
            return "the cloud key changed meanwhile"
        for attempt in range(_REPLACE_ATTEMPTS):
            try:
                os.replace(temporary, path)
                break
            except PermissionError:
                if attempt == _REPLACE_ATTEMPTS - 1:
                    raise
                self._sleep(0.1)
        logger.info(
            "NeuroWatch Cloud's key is locked to %s", "this computer" if computer else "its user"
        )
        return None
