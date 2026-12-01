"""A minimal JSON-RPC 2.0 client for the recorder's control socket (stdlib only).

One request per connection, like the desktop app's ``SyncIpcClient``. The Unix
socket counts as a protected endpoint, so ``cloud.*`` is served.
"""

from __future__ import annotations

import itertools
import json
import socket
from pathlib import Path
from typing import Any

_ids = itertools.count(1)


class RpcError(Exception):
    def __init__(self, method: str, error: dict[str, Any]) -> None:
        super().__init__(f"{method}: {error.get('code')} {error.get('message')}")
        self.code = error.get("code")
        self.error = error


class Rpc:
    def __init__(self, sock: Path) -> None:
        self.sock = sock

    def __call__(
        self, method: str, params: dict[str, Any] | None = None, timeout: float = 20.0
    ) -> Any:
        request = {"jsonrpc": "2.0", "id": next(_ids), "method": method, "params": params or {}}
        with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as conn:
            conn.settimeout(timeout)
            conn.connect(str(self.sock))
            conn.sendall((json.dumps(request) + "\n").encode())
            buf = b""
            while b"\n" not in buf:
                chunk = conn.recv(65536)
                if not chunk:
                    raise ConnectionError(f"{method}: the recorder closed the connection")
                buf += chunk
        reply = json.loads(buf.split(b"\n", 1)[0])
        if reply.get("error"):
            raise RpcError(method, reply["error"])
        return reply.get("result")

    def answers(self) -> bool:
        try:
            self("system.status", timeout=5)
            return True
        except (OSError, ValueError, RpcError):
            return False
