"""This user's TCP token: found where the backend writes it, and sent."""

from __future__ import annotations

import ast
import json
import os
import socket
import threading
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path

import pytest

from neurowatch.ipc import auth
from neurowatch.ipc.sync_client import IpcError, SyncIpcClient
from neurowatch.service import probe


@pytest.fixture
def data_home(tmp_path: Path, monkeypatch: pytest.MonkeyPatch) -> Path:
    monkeypatch.setenv("XDG_DATA_HOME", str(tmp_path))
    monkeypatch.setenv("LOCALAPPDATA", str(tmp_path))
    monkeypatch.setattr(auth, "known_local_app_data", lambda: None)
    return tmp_path


@pytest.fixture
def windows(tmp_path: Path, monkeypatch: pytest.MonkeyPatch) -> tuple[Path, Path]:
    """Windows, as the token lookup sees it: the known folder (where the
    backend writes) and a different ``%LOCALAPPDATA%``."""
    known = tmp_path / "known"
    variable = tmp_path / "variable"
    monkeypatch.setattr(auth, "is_windows", lambda: True)
    monkeypatch.setattr(auth, "known_local_app_data", lambda: known)
    monkeypatch.setenv("LOCALAPPDATA", str(variable))
    return known, variable


def _write_token(base: Path, endpoint: str, token: str) -> Path:
    label = endpoint.removeprefix("tcp:").replace(":", "-")
    path = base / "neurowatch" / f"ipc-token-{label}"
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(token)
    return path


def test_the_token_file_matches_the_backends_name(data_home: Path) -> None:
    # Same label as ipc/token.rs `file_label`.
    assert auth.token_path("tcp:127.0.0.1:7676") == (
        data_home / "neurowatch" / "ipc-token-127.0.0.1-7676"
    )
    assert auth.token_path("tcp:[::1]:7676").name == "ipc-token----1--7676"
    assert auth.token_path("unix:/run/user/1000/neurowatch/control.sock") is None


def test_the_token_is_added_only_for_tcp_and_only_when_written(data_home: Path) -> None:
    request = {"jsonrpc": "2.0", "id": 1, "method": "cloud.status", "params": {}}
    assert auth.with_auth(request, "tcp:127.0.0.1:7676") == request, "no file yet"
    path = auth.token_path("tcp:127.0.0.1:7676")
    assert path is not None
    path.parent.mkdir(parents=True)
    path.write_text("abc123\n")
    assert auth.with_auth(request, "tcp:127.0.0.1:7676")["auth"] == "abc123"
    assert "auth" not in auth.with_auth(request, "unix:/tmp/x.sock")
    assert "auth" not in request, "the caller's request is not changed"


def _one_request_server(
    replies: list[dict | None] | None = None, error: dict | None = None
) -> tuple[int, list[dict]]:
    """A TCP server that records one request per connection and answers it
    (``replies`` in turn, ``{"ok": True}`` twice by default, or ``error``)."""
    server = socket.create_server(("127.0.0.1", 0))
    received: list[dict] = []
    answers = replies if replies is not None else [{"ok": True}, {"ok": True}]

    def serve() -> None:
        for answer in answers:
            connection, _address = server.accept()
            with connection:
                request = json.loads(connection.makefile("rb").readline())
                received.append(request)
                reply: dict = {"jsonrpc": "2.0", "id": request["id"]}
                if error is not None:
                    reply["error"] = error
                else:
                    reply["result"] = answer
                connection.sendall(json.dumps(reply).encode() + b"\n")
        server.close()

    threading.Thread(target=serve, daemon=True).start()
    return server.getsockname()[1], received


def test_clients_send_the_token_to_a_tcp_backend(data_home: Path) -> None:
    port, received = _one_request_server()
    endpoint = f"tcp:127.0.0.1:{port}"
    path = auth.token_path(endpoint)
    assert path is not None
    path.parent.mkdir(parents=True)
    path.write_text("secret-token")

    assert SyncIpcClient(endpoint=endpoint).call("cloud.status") == {"ok": True}
    assert probe.request("cloud.status", endpoint=endpoint) == {"ok": True}
    assert [r.get("auth") for r in received] == ["secret-token", "secret-token"]
    assert [r["method"] for r in received] == ["cloud.status", "cloud.status"]


def test_on_windows_the_token_is_read_from_the_known_folder_the_backend_writes(
    windows: tuple[Path, Path],
) -> None:
    known, variable = windows
    endpoint = "tcp:127.0.0.1:7676"
    assert auth.token_path(endpoint) == known / "neurowatch" / "ipc-token-127.0.0.1-7676"
    # The release smoke check changes LOCALAPPDATA; the backend ignores it.
    _write_token(variable, endpoint, "stale")
    _write_token(known, endpoint, "current")
    assert auth.token_for(endpoint) == "current"


def test_on_windows_the_variable_is_the_fallback(
    windows: tuple[Path, Path], monkeypatch: pytest.MonkeyPatch
) -> None:
    known, variable = windows
    endpoint = "tcp:127.0.0.1:7676"
    _write_token(variable, endpoint, "from-variable")
    assert auth.token_for(endpoint) == "from-variable", "known folder has none"
    monkeypatch.setattr(auth, "known_local_app_data", lambda: None)
    assert auth.token_path(endpoint) == variable / "neurowatch" / "ipc-token-127.0.0.1-7676"
    assert auth.token_for(endpoint) == "from-variable"
    assert known not in auth.data_local_dirs()


def test_the_record_from_boot_recorder_and_the_app_share_one_token_file(
    windows: tuple[Path, Path], monkeypatch: pytest.MonkeyPatch
) -> None:
    # The startup task runs the recorder as the same account (S4U), whose
    # backend writes into that account's known folder; its environment may
    # lack LOCALAPPDATA. The signed-in app and the task's own probes find it.
    known, _variable = windows
    port, received = _one_request_server()
    endpoint = f"tcp:127.0.0.1:{port}"
    _write_token(known, endpoint, "boot-token")
    monkeypatch.delenv("LOCALAPPDATA")
    assert probe.request("system.status", endpoint=endpoint) == {"ok": True}
    assert SyncIpcClient(endpoint=endpoint).call("system.status") == {"ok": True}
    assert [r.get("auth") for r in received] == ["boot-token", "boot-token"]


def test_unix_systems_read_the_xdg_data_folder_only(
    data_home: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    monkeypatch.setattr(auth, "known_local_app_data", lambda: Path("/never"))
    assert auth.data_local_dirs() == [data_home]
    assert auth.token_paths("unix:/run/user/1000/neurowatch/control.sock") == []


def test_a_restarted_backends_new_token_is_sent_on_the_next_request(data_home: Path) -> None:
    port, received = _one_request_server()
    endpoint = f"tcp:127.0.0.1:{port}"
    path = _write_token(data_home, endpoint, "first-run")
    client = SyncIpcClient(endpoint=endpoint)
    client.call("system.status")
    path.write_text("second-run\n")
    client.call("system.status")
    assert [r.get("auth") for r in received] == ["first-run", "second-run"]


def test_the_probe_reads_the_token_once_connected(
    data_home: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    # A backend that has just started writes its token as it starts
    # listening: the probe must not use one read before it connected.
    port, received = _one_request_server()
    endpoint = f"tcp:127.0.0.1:{port}"
    path = _write_token(data_home, endpoint, "old")
    real_connect = socket.socket.connect

    def connect(sock: socket.socket, address: object) -> None:
        real_connect(sock, address)
        path.write_text("new")

    monkeypatch.setattr(socket.socket, "connect", connect)
    assert probe.request("system.status", endpoint=endpoint) == {"ok": True}
    monkeypatch.undo()
    assert received[0]["auth"] == "new"


def test_tray_and_service_status_send_the_token(data_home: Path) -> None:
    # The tray (`tray.read_status`) and the service manager's status and stop
    # (`service status`, `service stop`) all go through `probe`.
    port, received = _one_request_server(replies=[{"status": "running"}, {"stopping": True}])
    endpoint = f"tcp:127.0.0.1:{port}"
    _write_token(data_home, endpoint, "tray-token")
    assert probe.backend_status(endpoint) == {"status": "running"}
    assert probe.request("system.shutdown", endpoint=endpoint) == {"stopping": True}
    assert [(r["method"], r.get("auth")) for r in received] == [
        ("system.status", "tray-token"),
        ("system.shutdown", "tray-token"),
    ]


def test_a_refused_request_is_not_mistaken_for_a_running_backend(data_home: Path) -> None:
    # Another account's recorder on the shared port refuses this user's token.
    port, _received = _one_request_server(
        replies=[None, None], error={"code": -32002, "message": "token"}
    )
    endpoint = f"tcp:127.0.0.1:{port}"
    assert probe.backend_status(endpoint) is None
    with pytest.raises(IpcError) as refused:
        SyncIpcClient(endpoint=endpoint).call("camera.list")
    assert refused.value.code == -32002


def test_the_trays_status_reads_send_the_token_with_every_request(data_home: Path) -> None:
    from neurowatch import tray

    server = socket.create_server(("127.0.0.1", 0))
    server.settimeout(5)
    received: list[dict] = []
    answers = {"system.status": {"status": "running", "cameras": 0}}

    def serve() -> None:
        try:
            while True:
                connection, _address = server.accept()
                with connection:
                    request = json.loads(connection.makefile("rb").readline())
                    received.append(request)
                    reply = {
                        "jsonrpc": "2.0",
                        "id": request["id"],
                        "result": answers.get(request["method"], {}),
                    }
                    connection.sendall(json.dumps(reply).encode() + b"\n")
        except OSError:
            return

    threading.Thread(target=serve, daemon=True).start()
    endpoint = f"tcp:127.0.0.1:{server.getsockname()[1]}"
    _write_token(data_home, endpoint, "tray-token")
    try:
        status = tray.read_status(endpoint=endpoint)
    finally:
        server.close()
    assert status.running
    methods = [r["method"] for r in received]
    assert methods[0] == "system.status"
    assert "camera.status_all" in methods and "cloud.status" in methods
    assert {r.get("auth") for r in received} == {"tray-token"}


def test_windows_libraries_are_not_shared_between_threads() -> None:
    """``ctypes.windll`` keeps one set of argument types for the whole app: two
    threads looking up the token's folder at once broke each other's call
    (2027-01-01). ``ctypes.WinDLL(...)`` gives each caller its own."""
    package = Path(auth.__file__).parents[1]
    shared = [
        f"{file.relative_to(package)}:{node.lineno}"
        for file in package.rglob("*.py")
        for node in ast.walk(ast.parse(file.read_text(encoding="utf-8")))
        if isinstance(node, ast.Attribute) and node.attr in ("windll", "oledll")
    ]
    assert shared == []


@pytest.mark.skipif(os.name != "nt", reason="asks Windows")
def test_many_threads_find_the_folder_at_once() -> None:
    with ThreadPoolExecutor(8) as pool:
        found = list(pool.map(lambda _n: auth._known_local_app_data(), range(2000)))
    assert found[0] is not None and set(found) == {found[0]}
