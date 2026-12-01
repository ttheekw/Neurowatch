"""A fake NeuroWatch Cloud for the core tests: enrollment over HTTP, then the node WebSocket.

It speaks the recorder-to-portal contract the way the portal's node socket does:

* ``POST v1/node-enrollments/<id>/{claim-parameters,claim,confirm}`` while linking;
* ``GET v1/nodes/<id>/ws`` upgraded to a WebSocket whose envelope is
  ``{"id", "method", "body", ...}`` from the node and
  ``{"id", "status", "body", "server_time"}`` back; first ``challenge``
  (``websocket_connect``) then ``authenticate``, whose reply lists the
  ``operations`` the portal accepts; then one ``challenge`` plus the operation
  itself per request, and ``heartbeat``;
* a request signed with times outside the window (issued more than 15 s ahead of
  the cloud's clock, or more than 120 s behind it, or already expired) is answered
  409 ``clock_skew`` on an authenticated socket, as the portal does.

Which answers are covered by the shared fixtures (the recorder/portal contract
files under ``crates/nw-backend/src/cloud/link/fixtures``) is stated by
``test_fakecloud_matches_the_fixtures``: the challenge reply and the claim
parameters are checked key for key against them. The other answers (inventory,
check-in, coverage, pulls) are built from the portal's source and are NOT covered
by a fixture; signatures are NOT verified here (the Rust tests and the
node-auth fixture cover signing).

Misbehaviour is programmed with :meth:`FakeCloud.rule` (per method), the
cloud's clock with :meth:`set_skew`, and the listener with :meth:`down` / :meth:`up`.
Everything runs on one asyncio loop in a background thread; stdlib only.
"""

from __future__ import annotations

import asyncio
import base64
import hashlib
import json
import secrets
import threading
import time
import uuid
from dataclasses import dataclass, field
from datetime import UTC, datetime, timedelta
from email.utils import format_datetime
from typing import Any
from urllib.parse import parse_qs, urlsplit

NODE_AUDIENCE = "neurowatch-cloud-node"
ENROLLMENT_AUDIENCE = "neurowatch-cloud-enrollment"
CONNECT_OPERATION = "websocket_connect"
_GUID = "258EAFA5-E914-47DA-95CA-C5AB0DC85B11"

# What this portal accepts: every operation a current recorder sends. A recorder
# uses an operation only when the portal's authenticate reply lists it.
ALLOWED_OPERATIONS = [
    "backup_ticket",
    "config_pull",
    "config_result",
    "departure",
    "diagnostics_report",
    "event_notice_demand",
    "event_notices",
    "export_pull",
    "export_report",
    "hosted_health",
    "inventory_snapshot",
    "metadata_check_in",
    "publish_directives",
    "recording_coverage",
    "service_tickets",
    "thumbnail_batch",
    "thumbnail_demand",
    "unlink",
]
# Pulls the portal holds open for up to `wait`; the fake holds them this long.
HOLD_SECONDS = 2.0


def iso(value: datetime) -> str:
    return value.astimezone(UTC).isoformat(timespec="milliseconds").replace("+00:00", "Z")


@dataclass
class Action:
    """What to do instead of the normal answer."""

    kind: str  # status | hang | silent | close | abort
    status: int = 200
    body: Any = None
    seconds: float = 0.0
    code: int | None = None


def status(code: int, body: Any = None) -> Action:
    return Action("status", status=code, body=body)


def hang(seconds: float) -> Action:
    """Read the request, answer nothing for `seconds` (longer than the node waits)."""
    return Action("hang", seconds=seconds)


def close(code: int | None = 1011) -> Action:
    """Send a WebSocket close with `code`, then end the connection."""
    return Action("close", code=code)


def abort() -> Action:
    """Drop the TCP connection without a close frame."""
    return Action("abort")


@dataclass
class Rule:
    method: str | None  # None: any operation
    action: Action
    times: int | None = 1  # None: until cleared
    fired: int = 0

    def applies(self, method: str) -> bool:
        return (self.method is None or self.method == method) and (
            self.times is None or self.fired < self.times
        )


@dataclass
class Seen:
    at: float
    kind: str  # connect | authenticated | request | answer | closed
    method: str = ""
    status: int = 0
    note: str = ""


@dataclass(eq=False)
class _Connection:
    writer: asyncio.StreamWriter
    node_id: str
    events: bool
    handshake_challenge: str | None = None
    authenticated: bool = False
    challenges: dict[str, str] = field(default_factory=dict)  # operation -> challenge
    closed: bool = False
    lock: asyncio.Lock = field(default_factory=asyncio.Lock)


class FakeCloud:
    def __init__(self, port: int = 0) -> None:
        self.port = port
        self.tenant_id = str(uuid.uuid4())
        self.enrollment_id = str(uuid.uuid4())
        self.proof = secrets.token_urlsafe(32)
        self.node_id: str | None = None
        self.public_key: str | None = None
        self.epoch = 1
        self.skew = 0.0  # seconds: the cloud's clock minus this computer's
        self.operations: list[str] | None = list(ALLOWED_OPERATIONS)
        self.rules: list[Rule] = []
        self.log: list[Seen] = []
        self.cameras_seen: list[str] = []
        self._loop = asyncio.new_event_loop()
        self._thread = threading.Thread(target=self._run, name="fake-cloud", daemon=True)
        self._server: asyncio.AbstractServer | None = None
        self._connections: set[_Connection] = set()
        self._lock = threading.Lock()
        self._ready = threading.Event()

    # ---- lifecycle -------------------------------------------------------

    @property
    def url(self) -> str:
        return f"http://127.0.0.1:{self.port}"

    @property
    def enrollment_code(self) -> str:
        return f"{self.tenant_id}.{self.enrollment_id}.{self.proof}"

    def start(self) -> FakeCloud:
        self._thread.start()
        self._ready.wait(10)
        self._call(self._listen())
        return self

    def stop(self) -> None:
        try:
            self._call(self._shutdown())
        finally:
            self._loop.call_soon_threadsafe(self._loop.stop)
            self._thread.join(5)

    def _run(self) -> None:
        asyncio.set_event_loop(self._loop)
        self._loop.call_soon(self._ready.set)
        self._loop.run_forever()

    def _call(self, coroutine: Any, timeout: float = 15.0) -> Any:
        return asyncio.run_coroutine_threadsafe(coroutine, self._loop).result(timeout)

    async def _listen(self) -> None:
        self._server = await asyncio.start_server(self._client, "127.0.0.1", self.port)
        self.port = self._server.sockets[0].getsockname()[1]

    async def _shutdown(self) -> None:
        await self._drop_all()
        if self._server is not None:
            self._server.close()
            self._server = None

    async def _drop_all(self) -> None:
        for connection in list(self._connections):
            connection.closed = True
            connection.writer.transport.abort()
        self._connections.clear()

    def down(self) -> None:
        """Stop answering: drop every connection and refuse new ones (the port stays ours)."""
        self._call(self._shutdown())

    def up(self) -> None:
        self._call(self._listen())

    def drop_connections(self) -> None:
        self._call(self._drop_all())

    # ---- programming misbehaviour ---------------------------------------

    def set_skew(self, seconds: float) -> None:
        """The cloud's clock reads this many seconds ahead of the computer's."""
        self.skew = seconds

    def rule(self, method: str | None, action: Action, times: int | None = 1) -> Rule:
        rule = Rule(method, action, times)
        with self._lock:
            self.rules.append(rule)
        return rule

    def clear(self) -> None:
        """The cloud behaves again."""
        with self._lock:
            self.rules.clear()
        self.skew = 0.0
        self.operations = list(ALLOWED_OPERATIONS)

    def now(self) -> datetime:
        return datetime.now(UTC) + timedelta(seconds=self.skew)

    # ---- what happened ---------------------------------------------------

    def note(self, kind: str, method: str = "", status: int = 0, text: str = "") -> None:
        with self._lock:
            self.log.append(Seen(time.monotonic(), kind, method, status, text))

    def seen(
        self, kind: str, method: str | None = None, status: int | None = None, since: float = 0.0
    ) -> list[Seen]:
        with self._lock:
            return [
                s
                for s in self.log
                if s.kind == kind
                and s.at >= since
                and (method is None or s.method == method)
                and (status is None or s.status == status)
            ]

    def last_ok(self, method: str) -> float | None:
        found = [s.at for s in self.seen("answer", method) if 200 <= s.status < 300]
        return found[-1] if found else None

    # ---- the HTTP and WebSocket server ----------------------------------

    async def _client(self, reader: asyncio.StreamReader, writer: asyncio.StreamWriter) -> None:
        try:
            head = await asyncio.wait_for(reader.readuntil(b"\r\n\r\n"), 15)
            request_line, *header_lines = head.decode("latin-1").split("\r\n")
            method, target, _ = request_line.split(" ", 2)
            headers = {}
            for line in header_lines:
                if ":" in line:
                    name, value = line.split(":", 1)
                    headers[name.strip().lower()] = value.strip()
            if headers.get("upgrade", "").lower() == "websocket":
                await self._websocket(reader, writer, target, headers)
            else:
                length = int(headers.get("content-length", "0") or 0)
                raw = await reader.readexactly(length) if length else b""
                await self._http(writer, method, target, raw)
        except (TimeoutError, asyncio.IncompleteReadError, ConnectionError, ValueError):
            pass
        finally:
            writer.close()

    def _date(self) -> str:
        return format_datetime(self.now(), usegmt=True)

    async def _http(
        self, writer: asyncio.StreamWriter, method: str, target: str, raw: bytes
    ) -> None:
        path = urlsplit(target).path.strip("/").split("/")
        body = json.loads(raw or b"{}")
        code, answer = 404, {"detail": "not found"}
        now = self.now()
        if method == "POST" and path[:2] == ["v1", "node-enrollments"] and len(path) == 4:
            enrollment, step = path[2], path[3]
            known = enrollment == self.enrollment_id
            if known and step == "claim-parameters" and body.get("transfer_proof") == self.proof:
                # The fixture's shape: protocol_version, audience, enrollment_id, tenant_id,
                # expires_at, challenge; plus the portal's server_time.
                code, answer = (
                    200,
                    {
                        "protocol_version": 1,
                        "audience": ENROLLMENT_AUDIENCE,
                        "enrollment_id": self.enrollment_id,
                        "tenant_id": self.tenant_id,
                        "expires_at": iso(now + timedelta(minutes=5)),
                        "challenge": secrets.token_hex(32),
                        "server_time": iso(now),
                    },
                )
            elif known and step == "claim":
                self.node_id = body.get("node_id")
                self.public_key = body.get("public_key")
                code, answer = 200, self._view("claimed", now) | {"claim_id": str(uuid.uuid4())}
            elif known and step == "confirm":
                code, answer = 200, self._view("confirmed", now)
        data = json.dumps(answer).encode()
        writer.write(
            f"HTTP/1.1 {code} X\r\nContent-Type: application/json\r\nDate: {self._date()}\r\n"
            f"Content-Length: {len(data)}\r\nConnection: close\r\n\r\n".encode()
            + data
        )
        await writer.drain()

    def _view(self, state: str, now: datetime) -> dict[str, Any]:
        return {
            "enrollment_id": self.enrollment_id,
            "status": state,
            "expires_at": iso(now + timedelta(minutes=5)),
            "node_id": self.node_id,
            "server_time": iso(now),
        }

    async def _websocket(
        self,
        reader: asyncio.StreamReader,
        writer: asyncio.StreamWriter,
        target: str,
        headers: dict[str, str],
    ) -> None:
        url = urlsplit(target)
        node = url.path.strip("/").split("/")[2] if url.path.count("/") >= 3 else ""
        if node != self.node_id:
            writer.write(b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\n\r\n")
            await writer.drain()
            return
        accept = base64.b64encode(
            hashlib.sha1((headers["sec-websocket-key"] + _GUID).encode()).digest()
        ).decode()
        writer.write(
            f"HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n"
            f"Sec-WebSocket-Accept: {accept}\r\nDate: {self._date()}\r\n\r\n".encode()
        )
        await writer.drain()
        connection = _Connection(writer, node, parse_qs(url.query).get("events") == ["1"])
        self._connections.add(connection)
        self.note("connect")
        tasks: set[asyncio.Task[None]] = set()
        try:
            while not connection.closed:
                opcode, payload = await self._frame(reader)
                if opcode == 0x8:
                    break
                if opcode == 0x9:
                    await self._send(connection, 0xA, payload)
                elif opcode == 0x1:
                    task = asyncio.create_task(self._message(connection, json.loads(payload)))
                    tasks.add(task)
                    task.add_done_callback(tasks.discard)
        except (asyncio.IncompleteReadError, ConnectionError, ValueError):
            pass
        finally:
            connection.closed = True
            self._connections.discard(connection)
            self.note("closed")
            for task in tasks:
                task.cancel()

    @staticmethod
    async def _frame(reader: asyncio.StreamReader) -> tuple[int, bytes]:
        first, second = await reader.readexactly(2)
        length = second & 0x7F
        if length == 126:
            length = int.from_bytes(await reader.readexactly(2), "big")
        elif length == 127:
            length = int.from_bytes(await reader.readexactly(8), "big")
        mask = await reader.readexactly(4) if second & 0x80 else b""
        data = await reader.readexactly(length)
        if mask:
            data = bytes(b ^ mask[i % 4] for i, b in enumerate(data))
        return first & 0x0F, data

    async def _send(self, connection: _Connection, opcode: int, payload: bytes) -> None:
        if connection.closed:
            return
        size = len(payload)
        head = bytes([0x80 | opcode])
        if size < 126:
            head += bytes([size])
        elif size < 65536:
            head += bytes([126]) + size.to_bytes(2, "big")
        else:
            head += bytes([127]) + size.to_bytes(8, "big")
        async with connection.lock:
            connection.writer.write(head + payload)
            await connection.writer.drain()

    async def _reply(
        self, connection: _Connection, message_id: Any, method: str, code: int, body: Any
    ) -> None:
        self.note("answer", method, code)
        text = json.dumps(
            {"id": message_id, "status": code, "body": body, "server_time": iso(self.now())},
            separators=(",", ":"),
        )
        await self._send(connection, 0x1, text.encode())

    async def _end(self, connection: _Connection, code: int | None) -> None:
        if code is None:
            connection.writer.transport.abort()
        else:
            await self._send(connection, 0x8, code.to_bytes(2, "big"))
            connection.writer.close()
        connection.closed = True

    def _pick(self, method: str) -> Action | None:
        with self._lock:
            for rule in self.rules:
                if rule.applies(method):
                    rule.fired += 1
                    return rule.action
        return None

    def _window_ok(self, body: dict[str, Any]) -> bool:
        """The portal's check of a signed request's times against its own clock."""
        try:
            issued = datetime.fromisoformat(body["issued_at"].replace("Z", "+00:00"))
            expires = datetime.fromisoformat(body["expires_at"].replace("Z", "+00:00"))
        except (KeyError, ValueError, AttributeError):
            return False
        now = self.now()
        return not (
            expires <= now
            or issued > now + timedelta(seconds=15)
            or issued < now - timedelta(seconds=120)
        )

    async def _message(self, connection: _Connection, message: dict[str, Any]) -> None:
        message_id, method = message.get("id"), message.get("method", "")
        body = message.get("body") or {}
        operation = body.get("operation", "") if method == "challenge" else method
        self.note("request", operation)
        if connection.authenticated or method not in ("challenge", "authenticate"):
            action = self._pick(operation) or self._pick("*")
        else:
            action = self._pick(f"handshake:{method}")
        if action is not None:
            if action.kind == "status":
                await self._reply(connection, message_id, operation, action.status, action.body)
            elif action.kind == "hang":
                await asyncio.sleep(action.seconds)
            elif action.kind == "close":
                await self._end(connection, action.code)
            elif action.kind == "abort":
                await self._end(connection, None)
            return
        code, answer = await self._dispatch(connection, method, body, message)
        if code is None:
            await self._end(connection, answer)
            return
        await self._reply(connection, message_id, operation, code, answer)

    async def _dispatch(
        self, connection: _Connection, method: str, body: dict[str, Any], message: dict[str, Any]
    ) -> tuple[int | None, Any]:
        """The portal's node socket: (status, body), or (None, close code)."""
        if method == "challenge":
            if not connection.authenticated:
                if body.get("operation") != CONNECT_OPERATION or not self._window_ok(body):
                    return None, 4401
                connection.handshake_challenge = secrets.token_urlsafe(24)
                return 201, self._challenge(CONNECT_OPERATION, connection.handshake_challenge)
            if not self._window_ok(body):
                return 409, {"code": "clock_skew"}
            allowed = self.operations if self.operations is not None else ALLOWED_OPERATIONS
            if body.get("operation") not in allowed:
                return 404, {"code": "unknown_operation"}
            connection.challenges[body["operation"]] = secrets.token_urlsafe(24)
            return 201, self._challenge(body["operation"], connection.challenges[body["operation"]])
        if method == "authenticate":
            if (
                connection.handshake_challenge is None
                or body.get("challenge") != connection.handshake_challenge
                or not self._window_ok(body)
            ):
                return None, 4401
            connection.authenticated = True
            self.note("authenticated")
            accepted: dict[str, Any] = {
                "protocol_version": 1,
                "node_id": self.node_id,
                "auth_epoch": self.epoch,
            }
            if self.operations is not None:
                accepted["operations"] = sorted(self.operations)
            if connection.events:
                accepted["events"] = True
            return 200, accepted
        if not connection.authenticated:
            return None, 4401
        if method == "heartbeat":
            return 200, {"alive": True}
        if not self._window_ok(body):
            return 409, {"code": "clock_skew"}
        wait = min(float(message.get("wait") or 0), HOLD_SECONDS)
        now = self.now()
        if method == "metadata_check_in":
            return 200, {
                "node_id": self.node_id,
                "auth_epoch": self.epoch,
                "checked_in_at": iso(now),
            }
        if method == "inventory_snapshot":
            cameras = [c.get("id") for c in body.get("cameras", []) if isinstance(c, dict)]
            self.cameras_seen = [c for c in cameras if c]
            return 200, {
                "node_id": self.node_id,
                "accepted": True,
                "camera_count": len(cameras),
                "served_camera_ids": self.cameras_seen,
            }
        if method == "recording_coverage":
            return 200, {
                "node_id": self.node_id,
                "accepted": True,
                "camera_count": len(body.get("cameras", [])),
            }
        if method == "thumbnail_demand":
            await asyncio.sleep(wait)
            return 200, {"camera_ids": []}
        if method == "config_pull":
            await asyncio.sleep(wait)
            return 200, {"requests": []}
        if method == "diagnostics_report":
            await asyncio.sleep(wait)
            return 200, {"wanted": False}
        if method == "export_pull":
            await asyncio.sleep(wait)
            return 200, {"exports": []}
        if method == "event_notice_demand":
            await asyncio.sleep(wait)
            return 200, {"generation": "core-test"}
        if method == "event_notices":
            return 200, {"accepted": len(body.get("notices", [])), "through_id": 0}
        if method == "publish_directives":
            return 200, {"protocol_version": 2, "directives": [], "active_session_ids": []}
        if method == "backup_ticket":
            return 200, {"backup": None}  # no camera has a backup plan
        if method == "service_tickets":
            return 200, {"services": []}
        if method == "hosted_health":
            return 200, {"accepted": True}
        if method in ("config_result", "departure", "unlink"):
            return 204, None
        if method == "thumbnail_batch":
            return 200, {"accepted": len(body.get("images", []))}
        return 404, {"code": "unknown_operation"}

    def _challenge(self, operation: str, challenge: str) -> dict[str, Any]:
        # The shared fixture's shape (node-auth-v1.json `challenge_response`).
        return {
            "protocol_version": 1,
            "audience": NODE_AUDIENCE,
            "operation": operation,
            "challenge": challenge,
            "expires_at": iso(self.now() + timedelta(seconds=60)),
        }
