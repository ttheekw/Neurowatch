"""This user's token for a TCP endpoint (see ``ipc/token.rs`` in the backend).

Every TCP request (Windows always uses TCP) carries the user's local
connection token: the backend writes a random token to a file only this user
can read and serves a TCP request only when it carries the token (``"auth"``); such requests are
then served like those on the owner-only Unix socket. The backend writes a new
token each time it starts, so clients read the file for every request. No Qt:
the service manager and the tray's quiet probes use it too.
"""

from __future__ import annotations

import os
import re
from collections.abc import Callable
from pathlib import Path


def _known_local_app_data() -> Path | None:
    """Windows' Local AppData known folder (``FOLDERID_LocalAppData``): where
    the backend's ``dirs::data_local_dir()`` writes the token. It ignores the
    ``LOCALAPPDATA`` variable, which a caller may have changed. None elsewhere
    or when Windows does not answer."""
    if os.name != "nt":
        return None
    import ctypes
    import uuid
    from ctypes import wintypes

    # FOLDERID_LocalAppData, in the memory layout of a Windows GUID.
    folder = uuid.UUID("F1B32785-6FBA-4FCF-9D55-7B8E7F157091").bytes_le
    found = ctypes.c_void_p()
    try:
        # Libraries of this call's own: ``ctypes.windll`` is shared by every
        # thread, and two looking the folder up at once changed each other's
        # argument types.
        shell32 = ctypes.WinDLL("shell32")  # type: ignore[attr-defined]
        ole32 = ctypes.WinDLL("ole32")  # type: ignore[attr-defined]
        shell32.SHGetKnownFolderPath.argtypes = [
            ctypes.c_char_p,
            wintypes.DWORD,
            wintypes.HANDLE,
            ctypes.POINTER(ctypes.c_void_p),
        ]
        ole32.CoTaskMemFree.argtypes = [ctypes.c_void_p]
        ole32.CoTaskMemFree.restype = None
        result = shell32.SHGetKnownFolderPath(folder, 0, None, ctypes.byref(found))
        try:
            if result != 0 or not found.value:
                return None
            return Path(ctypes.wstring_at(found.value))
        finally:
            ole32.CoTaskMemFree(found)
    except (AttributeError, OSError, ValueError):
        return None


def is_windows() -> bool:
    """Whether the token lives in Windows' folders (a seam for tests)."""
    return os.name == "nt"


#: Seam for tests: Windows' known folder lookup.
known_local_app_data: Callable[[], Path | None] = _known_local_app_data


def data_local_dirs() -> list[Path]:
    """Where the backend's ``dirs::data_local_dir()`` may be, most likely
    first: on Windows the known folder, then ``%LOCALAPPDATA%``."""
    if is_windows():
        candidates: list[Path] = []
        known = known_local_app_data()
        if known is not None:
            candidates.append(known)
        candidates.append(Path(os.environ.get("LOCALAPPDATA") or Path.home() / "AppData" / "Local"))
        return list(dict.fromkeys(candidates))
    return [Path(os.environ.get("XDG_DATA_HOME") or Path.home() / ".local" / "share")]


def data_local_dir() -> Path:
    """The backend's ``dirs::data_local_dir()``."""
    return data_local_dirs()[0]


def _token_label(endpoint: str) -> str | None:
    if not endpoint.startswith("tcp:"):
        return None
    return re.sub(r"[^A-Za-z0-9.]", "-", endpoint.removeprefix("tcp:"))


def token_paths(endpoint: str) -> list[Path]:
    """Every place the token of a ``tcp:host:port`` endpoint may be, most
    likely first; empty for Unix sockets."""
    label = _token_label(endpoint)
    if label is None:
        return []
    return [base / "neurowatch" / f"ipc-token-{label}" for base in data_local_dirs()]


def token_path(endpoint: str) -> Path | None:
    """The token file of a ``tcp:host:port`` endpoint; None for Unix sockets."""
    paths = token_paths(endpoint)
    return paths[0] if paths else None


def token_for(endpoint: str) -> str | None:
    """The token to send to ``endpoint``, if it is TCP and the backend wrote
    one. Read afresh on every call: a restarted backend has a new one."""
    for path in token_paths(endpoint):
        try:
            token = path.read_text(encoding="ascii").strip()
        except (OSError, UnicodeDecodeError):
            continue
        if token:
            return token
    return None


#: This app's sign-in on a recorder that requires one (``auth.login``): the
#: session token every request carries, and who signed in.
_session: str | None = None
_user: dict | None = None


def set_session(token: str | None, user: dict | None = None) -> None:
    global _session, _user
    _session, _user = token, (user if token else None)


def current_session() -> str | None:
    return _session


def current_user() -> dict | None:
    """``{username, role, cameras, two_step, recovery_codes_left}`` of the
    signed-in user, or None (older recorders send the first three only)."""
    return _user


ROLE_ORDER = {"viewer": 0, "operator": 1, "admin": 2}


def may(role: str) -> bool:
    """Whether this app's user has at least ``role``; without sign-in, yes
    (the recorder then has no accounts, or refuses by itself)."""
    if _user is None:
        return True
    return ROLE_ORDER.get(str(_user.get("role")), -1) >= ROLE_ORDER.get(role, 99)


def with_auth(request: dict, endpoint: str) -> dict:
    """``request`` with this user's token added for a TCP endpoint, and the
    app's session when it signed in."""
    token = token_for(endpoint)
    if token:
        request = {**request, "auth": token}
    if _session:
        request = {**request, "session": _session}
    return request
